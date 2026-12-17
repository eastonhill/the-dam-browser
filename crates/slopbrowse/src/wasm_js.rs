//! `__wasm`: the native half of the `WebAssembly` namespace (WebAssembly
//! JavaScript Interface; the other half is in `prelude.js`). The engine is
//! `slop_wasm`; this file moves values between it and the script engine.
//!
//! One store per script host holds everything the page's modules make.
//! While WebAssembly code runs, the store is taken out of its cell and
//! the bytes of every memory are in the store; whenever script can run
//! (before and after a call, and around each imported function) the store
//! is back in the cell and the bytes of a memory that has shown its
//! `buffer` are in that ArrayBuffer, so views on it see them in place.
//!
//! A shared memory (the threads proposal) is different: its bytes are a
//! `slop_shmem` block that never moves and that other agents (workers)
//! hold too, so they stay where they are; its `buffer` is a frozen
//! SharedArrayBuffer over the block (fixed-length by default, a new one
//! after each grow, or growable after `toResizableBuffer()`).

use super::State;
use slop_js::bigint::BigInt;
use slop_js::value::JsStr;
use slop_js::{RootId, Runtime, Value};
use slop_wasm::{
    CompositeType, ExecResult, Extern, FieldType, FuncType, GC_ARRAY_TAG, GC_I31_TAG, GC_STRUCT_TAG, GC_TAG_MASK, GlobalType, HeapType, Host, ImportDesc, InstantiateError, Limits, MAX_PAGES, Module,
    PAGE, StorageType, Store, Suspended, TableType, Trap, ValType,
};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// Most pages one memory may have here: 1 GiB, the largest ArrayBuffer.
const PAGE_LIMIT: u32 = 16384;

/// What a script object stands for in the store (its host data): exported
/// functions, and the `Memory`, `Table`, `Global` and `Tag` objects of the
/// prelude.
struct Brand(Extern);

/// The host data of a `WebAssembly.Exception`: the exception's address.
struct ExnBrand(u32);

/// Host data attached to every ArrayBuffer / SharedArrayBuffer created for a
/// `WebAssembly.Memory`, so `resize`/`grow`/`transfer` enforce Wasm rules.
struct WasmBufferBrand {
    memory: u32,
    resizable: bool,
    shared: bool,
}

/// Host data of an opaque JS object representing a GC array in the store.
struct GcArrayBrand(u32);

/// Host data of an opaque JS object representing a GC struct in the store.
struct GcStructBrand(u32);

/// Host data of a `WebAssembly.Suspending` wrapper: the wrapped JS callable.
struct SuspendingBrand(RootId);

/// Builtin functions from `wasm:js-string` (JS String Builtins proposal).
#[derive(Clone, Copy, Debug)]
enum JsStringBuiltin {
    Test,
    Cast,
    FromCharCodeArray,
    IntoCharCodeArray,
    FromCharCode,
    FromCodePoint,
    CharCodeAt,
    CodePointAt,
    Length,
    Concat,
    Substring,
    Equals,
    Compare,
}

/// What a host function id in `Store` stands for.
enum HostFunc {
    Js(RootId),
    Suspending(RootId),
    JsString(JsStringBuiltin),
}

/// How each import of a compiled module is satisfied.
#[derive(Clone)]
enum ImportBinding {
    External,
    JsString(JsStringBuiltin),
    StringConstant(String),
}

#[derive(Default, Clone)]
struct CompileOptions {
    js_string: bool,
    imported_string_constants: Option<String>,
    /// True when compiling a WebAssembly module via ESM integration / Source Phase
    /// Imports: unknown `wasm:js-string` imports remain `External` so callers can
    /// polyfill them at instantiation time.
    esm_mode: bool,
}

struct CompiledModule {
    module: Rc<Module>,
    bindings: Vec<ImportBinding>,
}

struct PendingSuspend {
    promise: RootId,
    ty: Rc<FuncType>,
}

/// The ArrayBuffer (or SharedArrayBuffer) of a memory.
struct Buffer {
    root: RootId,
    len: usize,
    resizable: bool,
}

/// Script values that externrefs stand for: slot `n` is `list[n - 1]`,
/// and `ids` (a Map) finds the slot of a value seen before.
#[derive(Clone, Copy)]
struct Refs {
    list: RootId,
    ids: RootId,
    get: RootId,
    set: RootId,
}

#[derive(Default)]
pub(super) struct Wasm {
    store: RefCell<Store>,
    modules: RefCell<Vec<CompiledModule>>,
    /// The script / suspending / builtin functions behind host functions.
    host_funcs: RefCell<Vec<HostFunc>>,
    /// The function objects made for functions of the store, by address.
    func_objects: RefCell<HashMap<u32, RootId>>,
    /// Opaque JS objects made for GC arrays in the store, by address.
    array_objects: RefCell<HashMap<u32, RootId>>,
    /// Opaque JS objects made for GC structs in the store, by address.
    struct_objects: RefCell<HashMap<u32, RootId>>,
    buffers: RefCell<HashMap<u32, Buffer>>,
    /// The current `buffer` SharedArrayBuffer of each shared memory.
    shared_buffers: RefCell<HashMap<u32, Buffer>>,
    /// The bytes each module was compiled from, by module id: a module
    /// posted to a worker is compiled again there from them.
    sources: RefCell<Vec<Rc<[u8]>>>,
    /// The CompileError, LinkError and RuntimeError constructors.
    errors: Cell<Option<[RootId; 3]>>,
    /// The SuspendError constructor (JSPI).
    suspend_error: Cell<Option<RootId>>,
    refs: Cell<Option<Refs>>,
    /// What an imported function threw, on its way out through the store,
    /// when WebAssembly may not catch it (the script was terminated).
    pending: RefCell<Option<Value>>,
    /// Whether the currently active Wasm execution was entered via `WebAssembly.promising`
    /// with no intervening JS frames (JSPI).
    suspendable: Cell<bool>,
    /// Set by a `Suspending` import when returning `Trap::Suspend`.
    pending_suspend: RefCell<Option<PendingSuspend>>,
    /// Temporary `compileOptions` JS value passed to `new WebAssembly.Module(bytes, opts)`.
    next_compile_options: RefCell<Option<RootId>>,
    /// The tag of exceptions that are script values (`WebAssembly.JSTag`).
    js_tag: Cell<u32>,
    /// The `WebAssembly.Exception` object of each exception that has one.
    exn_objects: RefCell<HashMap<u32, RootId>>,
    /// The prelude's function that makes the object of an exception.
    make_exception: Cell<Option<RootId>>,
    /// Saved intrinsics captured before any page script runs.
    orig_ab_ctor: Cell<Option<RootId>>,
    orig_ab_resize: Cell<Option<RootId>>,
    orig_ab_transfer: Cell<Option<RootId>>,
    orig_ab_transfer_fixed: Cell<Option<RootId>>,
    orig_sab_grow: Cell<Option<RootId>>,
    promise_ctor: Cell<Option<RootId>>,
    promise_resolve: Cell<Option<RootId>>,
    promise_reject: Cell<Option<RootId>>,
    /// The `__wasm` bridge object, kept for the post-prelude bootstrap microtask.
    bridge: Cell<Option<RootId>>,
    /// Captured Proxy factory for WebAssembly GC exotic objects (structs & arrays).
    gc_make_exotic: Cell<Option<RootId>>,
    /// `WebAssembly.Function.prototype` (Type Reflection proposal).
    wasm_func_proto: Cell<Option<RootId>>,
    /// Saved `WebAssembly.Module` constructor for ESM source phase compilation.
    wasm_module_ctor: Cell<Option<RootId>>,
    /// When true, the next `__wasm.compile` call uses ESM compile options.
    next_compile_esm: Cell<bool>,
    /// Cached `WebAssembly.Module` objects by resolved URL (ESM & Source Phase identity).
    esm_modules: RefCell<HashMap<String, RootId>>,
    /// Cached `WebAssembly.Instance` objects by resolved URL (`WebAssembly.namespaceInstance` & Wasm-to-Wasm sharing).
    esm_instances: RefCell<HashMap<String, RootId>>,
}

const COMPILE_ERROR: usize = 0;
const LINK_ERROR: usize = 1;
const RUNTIME_ERROR: usize = 2;

fn error(rt: &mut Runtime, st: &State, which: usize, message: &str) -> Value {
    match st.wasm.errors.get() {
        Some(roots) => {
            let ctor = rt.rooted(roots[which]);
            rt.construct_value(&ctor, &[Value::str(message)], None).unwrap_or_else(|e| e)
        }
        None => rt.throw_error(message),
    }
}

fn suspend_error(rt: &mut Runtime, st: &State, message: &str) -> Value {
    match st.wasm.suspend_error.get() {
        Some(root) => {
            let ctor = rt.rooted(root);
            rt.construct_value(&ctor, &[Value::str(message)], None).unwrap_or_else(|e| e)
        }
        None => error(rt, st, RUNTIME_ERROR, message),
    }
}

fn arg(args: &[Value], i: usize) -> Value {
    args.get(i).cloned().unwrap_or(Value::Undefined)
}

/// An address argument, as the prelude passes them.
fn addr(args: &[Value], i: usize) -> u32 {
    args.get(i).and_then(Value::as_number).map_or(u32::MAX, |n| n as u32)
}

fn val_type(name: &str) -> Option<ValType> {
    Some(match name {
        "i32" => ValType::I32,
        "i64" => ValType::I64,
        "f32" => ValType::F32,
        "f64" => ValType::F64,
        "anyfunc" | "funcref" => ValType::FuncRef,
        "externref" => ValType::ExternRef,
        "anyref" => ValType::GcRef(0x6e),
        "eqref" => ValType::GcRef(0x6d),
        "i31ref" => ValType::GcRef(0x6c),
        "structref" => ValType::GcRef(0x6b),
        "arrayref" => ValType::GcRef(0x6a),
        "nullref" => ValType::GcRef(0x71),
        "nullexternref" => ValType::GcRef(0x72),
        "nullfuncref" => ValType::GcRef(0x73),
        "nullexnref" => ValType::GcRef(0x74),
        "v128" => ValType::V128,
        "exnref" => ValType::ExnRef,
        _ => return None,
    })
}

/// Types that have no value in script: a signature with one of them
/// cannot be called across (WebAssembly JavaScript Interface, 4.4).
fn unrepresentable(types: &[ValType]) -> bool {
    types
        .iter()
        .any(|t| matches!(t, ValType::V128 | ValType::ExnRef | ValType::GcRef(0x74) | ValType::Ref { heap: HeapType::Exn | HeapType::NoExn, .. }))
}

// ----- Values -------------------------------------------------------------------------------

/// The slot of a script value used as an externref.
fn extern_slot(rt: &mut Runtime, st: &State, v: &Value) -> Result<u64, Value> {
    if v.is_null() {
        return Ok(0);
    }
    let Some(refs) = st.wasm.refs.get() else { return Ok(0) };
    let (list, ids) = (rt.rooted(refs.list), rt.rooted(refs.ids));
    let get = rt.rooted(refs.get);
    if let Some(n) = rt.call_value(&get, &ids, &[v.clone()])?.as_number() {
        return Ok(n as u64);
    }
    rt.array_push(&list, v.clone()).map_err(|e| e.value)?;
    let slot = rt.array_length(&list) as u64;
    let set = rt.rooted(refs.set);
    rt.call_value(&set, &ids, &[v.clone(), Value::Number(slot as f64)])?;
    Ok(slot)
}

/// Retrieve the JS value for a non-zero externref slot.
fn extern_value(rt: &mut Runtime, st: &State, slot: u64) -> Value {
    if slot == 0 {
        return Value::Null;
    }
    match st.wasm.refs.get() {
        Some(refs) => {
            let list = rt.rooted(refs.list);
            rt.get_index(&list, (slot - 1) as u32).unwrap_or(Value::Undefined)
        }
        None => Value::Undefined,
    }
}

/// Creates a WebAssembly GC exotic object (Wasm GC JS-API §4):
/// null prototype, non-extensible, and `set`/`deleteProperty`/`defineProperty`/
/// `preventExtensions`/`setPrototypeOf` unconditionally throw `TypeError`.
fn make_gc_exotic(rt: &mut Runtime, st: &State) -> Value {
    if let Some(root) = st.wasm.gc_make_exotic.get() {
        let factory = rt.rooted(root);
        if let Ok(obj) = rt.call_value(&factory, &Value::Undefined, &[]) {
            return obj;
        }
    }
    rt.eval("Object.freeze(Object.create(null))", "slopbrowse:wasm").unwrap_or_else(|_| rt.new_object())
}

/// The opaque JS object representing a GC array in the store (same identity every time).
fn array_object(rt: &mut Runtime, st: &State, addr: u32) -> Value {
    if let Some(&root) = st.wasm.array_objects.borrow().get(&addr) {
        return rt.rooted(root);
    }
    let obj = make_gc_exotic(rt, st);
    rt.set_host_data(&obj, Rc::new(GcArrayBrand(addr)));
    let root = rt.root(obj.clone());
    st.wasm.array_objects.borrow_mut().insert(addr, root);
    obj
}

/// The opaque JS object representing a GC struct in the store (same identity every time).
fn struct_object(rt: &mut Runtime, st: &State, addr: u32) -> Value {
    if let Some(&root) = st.wasm.struct_objects.borrow().get(&addr) {
        return rt.rooted(root);
    }
    let obj = make_gc_exotic(rt, st);
    rt.set_host_data(&obj, Rc::new(GcStructBrand(addr)));
    let root = rt.root(obj.clone());
    st.wasm.struct_objects.borrow_mut().insert(addr, root);
    obj
}

/// If `v` is a JS number representing a signed 31-bit integer, encode it as an `i31ref` slot.
fn try_js_to_i31(v: &Value) -> Option<u64> {
    let n = v.as_number()?;
    if n.is_finite() && n.fract() == 0.0 && (-1_073_741_824.0..=1_073_741_823.0).contains(&n) && !(n == 0.0 && n.is_sign_negative()) {
        Some(GC_I31_TAG | ((n as i32 as u32 & 0x7fff_ffff) as u64))
    } else {
        None
    }
}

/// ToWebAssemblyValue: a script value as a slot of type `ty`.
fn to_slot(rt: &mut Runtime, st: &State, v: &Value, ty: ValType) -> Result<u64, Value> {
    Ok(match ty {
        ValType::I32 => rt.to_int32(v)? as u32 as u64,
        ValType::I64 => rt.to_bigint(v)?.to_u64_wrapping(),
        ValType::F32 => u64::from((rt.to_num(v)? as f32).to_bits()),
        ValType::F64 => rt.to_num(v)?.to_bits(),
        ValType::FuncRef => match (v, rt.host_data::<Brand>(v).map(|b| b.0)) {
            (Value::Null, _) => 0,
            (_, Some(Extern::Func(f))) => u64::from(f) + 1,
            _ => return Err(rt.throw_type_error("WebAssembly: a funcref must be null or an exported WebAssembly function")),
        },
        ValType::ExternRef => extern_slot(rt, st, v)?,
        // Null reference types only accept null.
        ValType::GcRef(0x71..=0x74) if v.is_null() => 0,
        ValType::GcRef(0x71..=0x74) => return Err(rt.throw_type_error("WebAssembly: only null is a value of a null reference type")),
        // arrayref: null or a GC array.
        ValType::GcRef(0x6a) if v.is_null() => 0,
        ValType::GcRef(0x6a) => match rt.host_data::<GcArrayBrand>(v) {
            Some(b) => GC_ARRAY_TAG | u64::from(b.0),
            None => return Err(rt.throw_type_error("WebAssembly: an arrayref must be null or a WebAssembly array")),
        },
        // structref: null or a GC struct.
        ValType::GcRef(0x6b) if v.is_null() => 0,
        ValType::GcRef(0x6b) => match rt.host_data::<GcStructBrand>(v) {
            Some(b) => GC_STRUCT_TAG | u64::from(b.0),
            None => return Err(rt.throw_type_error("WebAssembly: a structref must be null or a WebAssembly struct")),
        },
        // i31ref: null or a 31-bit signed integer.
        ValType::GcRef(0x6c) if v.is_null() => 0,
        ValType::GcRef(0x6c) => match try_js_to_i31(v) {
            Some(slot) => slot,
            None => return Err(rt.throw_type_error("WebAssembly: an i31ref must be null or a 31-bit signed integer")),
        },
        // eqref: null, GC array, GC struct, or i31.
        ValType::GcRef(0x6d) if v.is_null() => 0,
        ValType::GcRef(0x6d) => {
            if let Some(b) = rt.host_data::<GcArrayBrand>(v) {
                GC_ARRAY_TAG | u64::from(b.0)
            } else if let Some(b) = rt.host_data::<GcStructBrand>(v) {
                GC_STRUCT_TAG | u64::from(b.0)
            } else if let Some(slot) = try_js_to_i31(v) {
                slot
            } else {
                return Err(rt.throw_type_error("WebAssembly: an eqref must be null, i31, struct, or array"));
            }
        }
        // anyref: null, GC array, GC struct, i31, or internalized externref.
        ValType::GcRef(_) if v.is_null() => 0,
        ValType::GcRef(_) => {
            if let Some(b) = rt.host_data::<GcArrayBrand>(v) {
                GC_ARRAY_TAG | u64::from(b.0)
            } else if let Some(b) = rt.host_data::<GcStructBrand>(v) {
                GC_STRUCT_TAG | u64::from(b.0)
            } else if let Some(slot) = try_js_to_i31(v) {
                slot
            } else {
                extern_slot(rt, st, v)?
            }
        }
        ValType::Ref { nullable, heap } => {
            if v.is_null() {
                if !nullable {
                    return Err(rt.throw_type_error("WebAssembly: null is not allowed for a non-nullable reference"));
                }
                return Ok(0);
            }
            match heap {
                HeapType::Extern => extern_slot(rt, st, v)?,
                HeapType::Func => match rt.host_data::<Brand>(v).map(|b| b.0) {
                    Some(Extern::Func(f)) => u64::from(f) + 1,
                    _ => return Err(rt.throw_type_error("WebAssembly: a funcref must be an exported WebAssembly function")),
                },
                HeapType::Exn => return Err(rt.throw_type_error("WebAssembly: an exnref has no JavaScript value")),
                HeapType::None | HeapType::NoExtern | HeapType::NoFunc | HeapType::NoExn => {
                    return Err(rt.throw_type_error("WebAssembly: only null is a value of a null reference type"));
                }
                HeapType::Array => match rt.host_data::<GcArrayBrand>(v) {
                    Some(b) => GC_ARRAY_TAG | u64::from(b.0),
                    None => return Err(rt.throw_type_error("WebAssembly: expected a WebAssembly array")),
                },
                HeapType::Struct => match rt.host_data::<GcStructBrand>(v) {
                    Some(b) => GC_STRUCT_TAG | u64::from(b.0),
                    None => return Err(rt.throw_type_error("WebAssembly: expected a WebAssembly struct")),
                },
                HeapType::I31 => match try_js_to_i31(v) {
                    Some(slot) => slot,
                    None => return Err(rt.throw_type_error("WebAssembly: expected a 31-bit signed integer for i31ref")),
                },
                HeapType::Eq => {
                    if let Some(b) = rt.host_data::<GcArrayBrand>(v) {
                        GC_ARRAY_TAG | u64::from(b.0)
                    } else if let Some(b) = rt.host_data::<GcStructBrand>(v) {
                        GC_STRUCT_TAG | u64::from(b.0)
                    } else if let Some(slot) = try_js_to_i31(v) {
                        slot
                    } else {
                        return Err(rt.throw_type_error("WebAssembly: expected an eqref value"));
                    }
                }
                HeapType::Any => {
                    if let Some(b) = rt.host_data::<GcArrayBrand>(v) {
                        GC_ARRAY_TAG | u64::from(b.0)
                    } else if let Some(b) = rt.host_data::<GcStructBrand>(v) {
                        GC_STRUCT_TAG | u64::from(b.0)
                    } else if let Some(slot) = try_js_to_i31(v) {
                        slot
                    } else {
                        extern_slot(rt, st, v)?
                    }
                }
                HeapType::Concrete(type_id) => {
                    enum Kind {
                        Array,
                        Struct,
                        Func,
                    }
                    let kind = match st.wasm.store.borrow().composite_type(type_id) {
                        CompositeType::Array(_) => Kind::Array,
                        CompositeType::Struct(_) => Kind::Struct,
                        CompositeType::Func(_) => Kind::Func,
                    };
                    match kind {
                        Kind::Array => {
                            let Some(b) = rt.host_data::<GcArrayBrand>(v) else {
                                return Err(rt.throw_type_error("WebAssembly: expected a WebAssembly array of matching type"));
                            };
                            let ok = {
                                let store = st.wasm.store.borrow();
                                store.array(b.0).is_some_and(|a| store.is_type_subtype(a.type_id, type_id))
                            };
                            if !ok {
                                return Err(rt.throw_type_error("WebAssembly: array type mismatch"));
                            }
                            GC_ARRAY_TAG | u64::from(b.0)
                        }
                        Kind::Struct => {
                            let Some(b) = rt.host_data::<GcStructBrand>(v) else {
                                return Err(rt.throw_type_error("WebAssembly: expected a WebAssembly struct of matching type"));
                            };
                            let ok = {
                                let store = st.wasm.store.borrow();
                                store.struct_inst(b.0).is_some_and(|s| store.is_type_subtype(s.type_id, type_id))
                            };
                            if !ok {
                                return Err(rt.throw_type_error("WebAssembly: struct type mismatch"));
                            }
                            GC_STRUCT_TAG | u64::from(b.0)
                        }
                        Kind::Func => match rt.host_data::<Brand>(v).map(|b| b.0) {
                            Some(Extern::Func(f)) => {
                                let ok = {
                                    let store = st.wasm.store.borrow();
                                    store.func_type_id(f).is_some_and(|fid| store.is_type_subtype(fid, type_id))
                                };
                                if !ok {
                                    return Err(rt.throw_type_error("WebAssembly: function type mismatch"));
                                }
                                u64::from(f) + 1
                            }
                            _ => return Err(rt.throw_type_error("WebAssembly: expected a matching WebAssembly function")),
                        },
                    }
                }
            }
        }
        ValType::V128 | ValType::ExnRef => return Err(rt.throw_type_error(&format!("WebAssembly: a {} has no JavaScript value", ty.name()))),
    })
}

/// ToJSValue: a slot of type `ty` as a script value.
fn from_slot(rt: &mut Runtime, st: &Rc<State>, slot: u64, ty: ValType) -> Value {
    match ty {
        ValType::I32 => Value::Number(f64::from(slot as i32)),
        ValType::I64 => Value::BigInt(Rc::new(BigInt::from_i64(slot as i64))),
        ValType::F32 => Value::Number(f64::from(f32::from_bits(slot as u32))),
        ValType::F64 => Value::Number(f64::from_bits(slot)),
        ValType::V128 | ValType::ExnRef => Value::Undefined,
        ValType::FuncRef if slot == 0 => Value::Null,
        ValType::FuncRef => func_object(rt, st, (slot - 1) as u32),
        ValType::ExternRef | ValType::GcRef(_) | ValType::Ref { .. } if slot == 0 => Value::Null,
        ValType::Ref { heap: HeapType::Func, .. } => func_object(rt, st, (slot - 1) as u32),
        ValType::Ref { heap: HeapType::Concrete(tid), .. } if matches!(st.wasm.store.borrow().composite_type(tid), CompositeType::Func(_)) => func_object(rt, st, (slot - 1) as u32),
        ValType::ExternRef | ValType::GcRef(_) | ValType::Ref { .. } => match slot & GC_TAG_MASK {
            GC_ARRAY_TAG => array_object(rt, st, (slot & !GC_TAG_MASK) as u32),
            GC_STRUCT_TAG => struct_object(rt, st, (slot & !GC_TAG_MASK) as u32),
            GC_I31_TAG => Value::Number(f64::from((((slot as u32) << 1) as i32) >> 1)),
            _ => extern_value(rt, st, slot),
        },
    }
}

fn results_to_js(rt: &mut Runtime, st: &Rc<State>, results: &[u64], types: &[ValType]) -> Value {
    match results.len() {
        0 => Value::Undefined,
        1 => from_slot(rt, st, results[0], types[0]),
        _ => {
            let items = results.iter().zip(types).map(|(&s, &t)| from_slot(rt, st, s, t)).collect();
            rt.new_array(items)
        }
    }
}

fn js_to_results(rt: &mut Runtime, st: &State, r: &Value, types: &[ValType]) -> Result<Vec<u64>, Value> {
    let mut out = vec![0u64; types.len()];
    match types.len() {
        0 => {}
        1 => out[0] = to_slot(rt, st, r, types[0])?,
        n => {
            let items = rt.iterate(r).map_err(|e| e.value)?;
            if items.len() != n {
                return Err(rt.throw_type_error(&format!("WebAssembly: an imported function must return {n} values")));
            }
            for (i, v) in items.iter().enumerate() {
                out[i] = to_slot(rt, st, v, types[i])?;
            }
        }
    }
    Ok(out)
}

/// The function object for the store's function `addr` (an Exported
/// Function): the same object every time.
fn func_object(rt: &mut Runtime, st: &Rc<State>, addr: u32) -> Value {
    if let Some(&root) = st.wasm.func_objects.borrow().get(&addr) {
        return rt.rooted(root);
    }
    let (params, index) = {
        let store = st.wasm.store.borrow();
        (store.func_type(addr).params.len() as u32, store.func_index(addr).unwrap_or(addr))
    };
    let state = st.clone();
    let f = rt.new_function(&index.to_string(), params, move |rt, _this, args| call_export(rt, &state, addr, args));
    if let Some(proto_root) = st.wasm.wasm_func_proto.get() {
        let proto = rt.rooted(proto_root);
        rt.set_prototype(&f, &proto);
    }
    rt.set_host_data(&f, Rc::new(Brand(Extern::Func(addr))));
    let root = rt.root(f.clone());
    st.wasm.func_objects.borrow_mut().insert(addr, root);
    f
}

fn call_export(rt: &mut Runtime, st: &Rc<State>, addr: u32, args: &[Value]) -> Result<Value, Value> {
    let ty = st.wasm.store.borrow().func_type(addr);
    if unrepresentable(&ty.params) || unrepresentable(&ty.results) {
        return Err(rt.throw_type_error("WebAssembly: a function whose signature has v128 or exnref cannot be called from JavaScript"));
    }
    let mut slots = Vec::with_capacity(ty.params.len());
    for (i, &t) in ty.params.iter().enumerate() {
        slots.push(to_slot(rt, st, &arg(args, i), t)?);
    }
    // Unwrapped Wasm exports cannot suspend.
    let prev = st.wasm.suspendable.replace(false);
    let results = run(rt, st, |store, host| store.call(addr, &slots, host));
    st.wasm.suspendable.set(prev);
    let results = results.map_err(|t| trap_value(rt, st, t))?;
    Ok(results_to_js(rt, st, &results, &ty.results))
}

/// The reference a `Table` method was given at `args[i]`; when it was left
/// out (`args[i + 1]` is false), the type's default: null for a funcref,
/// `undefined` for an externref.
fn ref_arg(rt: &mut Runtime, st: &State, args: &[Value], i: usize, ty: ValType) -> Result<u64, Value> {
    let given = args.get(i + 1).is_some_and(|v| rt.to_bool(v));
    match (given, ty) {
        (false, ValType::ExternRef | ValType::Ref { nullable: true, heap: HeapType::Extern }) => to_slot(rt, st, &Value::Undefined, ty),
        (false, ValType::Ref { nullable: false, .. }) => Err(rt.throw_type_error("WebAssembly: a non-nullable reference requires an initial value")),
        (false, _) => Ok(0),
        (true, _) => to_slot(rt, st, &arg(args, i), ty),
    }
}

// ----- JS String Builtins -------------------------------------------------------------------

fn parse_compile_options(rt: &mut Runtime, val: &Value) -> Result<CompileOptions, Value> {
    let mut opts = CompileOptions::default();
    if val.is_undefined() || val.is_null() {
        return Ok(opts);
    }
    if !val.is_object() {
        return Err(rt.throw_type_error("WebAssembly: compileOptions must be an object"));
    }
    let builtins = rt.get(val, "builtins").map_err(|e| e.value)?;
    if !builtins.is_undefined() {
        let items = rt.iterate(&builtins).map_err(|e| e.value)?;
        for item in &items {
            if rt.to_string(item) == "js-string" {
                opts.js_string = true;
            }
        }
    }
    let consts = rt.get(val, "importedStringConstants").map_err(|e| e.value)?;
    if !consts.is_undefined() && !consts.is_null() {
        opts.imported_string_constants = Some(rt.to_string(&consts));
    }
    Ok(opts)
}

fn is_mut_i16_array_ref(module: &Module, vt: ValType) -> bool {
    match vt {
        ValType::Ref { nullable: true, heap: HeapType::Concrete(idx) } => module.array_type_at(idx) == Some(FieldType { storage: StorageType::I16, mutable: true }),
        _ => false,
    }
}

fn match_js_string_builtin(module: &Module, name: &str, ty: &FuncType) -> Option<JsStringBuiltin> {
    use ValType::{ExternRef, I32};
    const REF_EXTERN: ValType = ValType::Ref { nullable: false, heap: HeapType::Extern };
    let p = ty.params.as_slice();
    let r = ty.results.as_slice();
    Some(match name {
        "test" if p == [ExternRef] && r == [I32] => JsStringBuiltin::Test,
        "cast" if p == [ExternRef] && r == [REF_EXTERN] => JsStringBuiltin::Cast,
        "fromCharCodeArray" if p.len() == 3 && is_mut_i16_array_ref(module, p[0]) && p[1] == I32 && p[2] == I32 && r == [REF_EXTERN] => JsStringBuiltin::FromCharCodeArray,
        "intoCharCodeArray" if p.len() == 3 && p[0] == ExternRef && is_mut_i16_array_ref(module, p[1]) && p[2] == I32 && r == [I32] => JsStringBuiltin::IntoCharCodeArray,
        "fromCharCode" if p == [I32] && r == [REF_EXTERN] => JsStringBuiltin::FromCharCode,
        "fromCodePoint" if p == [I32] && r == [REF_EXTERN] => JsStringBuiltin::FromCodePoint,
        "charCodeAt" if p == [ExternRef, I32] && r == [I32] => JsStringBuiltin::CharCodeAt,
        "codePointAt" if p == [ExternRef, I32] && r == [I32] => JsStringBuiltin::CodePointAt,
        "length" if p == [ExternRef] && r == [I32] => JsStringBuiltin::Length,
        "concat" if p == [ExternRef, ExternRef] && r == [REF_EXTERN] => JsStringBuiltin::Concat,
        "substring" if p == [ExternRef, I32, I32] && r == [REF_EXTERN] => JsStringBuiltin::Substring,
        "equals" if p == [ExternRef, ExternRef] && r == [I32] => JsStringBuiltin::Equals,
        "compare" if p == [ExternRef, ExternRef] && r == [I32] => JsStringBuiltin::Compare,
        _ => return None,
    })
}

fn bind_module_imports(module: &Module, opts: &CompileOptions) -> Result<Vec<ImportBinding>, String> {
    const REF_EXTERN: ValType = ValType::Ref { nullable: false, heap: HeapType::Extern };
    let mut bindings = Vec::with_capacity(module.imports.len());
    for imp in &module.imports {
        if opts.imported_string_constants.as_deref() == Some(imp.module.as_str()) {
            match &imp.desc {
                ImportDesc::Global(g) if !g.mutable && (g.ty == ValType::ExternRef || g.ty == REF_EXTERN) => {
                    bindings.push(ImportBinding::StringConstant(imp.name.clone()));
                    continue;
                }
                _ => {
                    return Err(format!("imported string constant \"{}\" \"{}\" must be an immutable externref or (ref extern) global", imp.module, imp.name));
                }
            }
        }
        if opts.js_string && imp.module == "wasm:js-string" {
            let ImportDesc::Func(ti) = imp.desc else {
                if opts.esm_mode {
                    bindings.push(ImportBinding::External);
                    continue;
                }
                return Err(format!("wasm:js-string import \"{}\" must be a function", imp.name));
            };
            let ty = module.func_type_at(ti).expect("validated func type");
            match match_js_string_builtin(module, &imp.name, ty) {
                Some(b) => {
                    bindings.push(ImportBinding::JsString(b));
                    continue;
                }
                None if opts.esm_mode => {
                    bindings.push(ImportBinding::External);
                    continue;
                }
                None => return Err(format!("unknown or mismatched wasm:js-string builtin \"{}\"", imp.name)),
            }
        }
        bindings.push(ImportBinding::External);
    }
    Ok(bindings)
}

fn call_js_string_builtin(rt: &mut Runtime, st: &State, store: &mut Store, builtin: JsStringBuiltin, args: &[u64], results: &mut [u64]) -> Result<(), Trap> {
    let get_str = |rt: &mut Runtime, slot: u64| -> Result<JsStr, Trap> {
        if slot == 0 || (slot & GC_TAG_MASK) != 0 {
            return Err(Trap::NullReference);
        }
        match extern_value(rt, st, slot) {
            Value::String(s) => Ok(s),
            _ => Err(Trap::InvalidConversion),
        }
    };
    let put_str = |rt: &mut Runtime, s: JsStr| -> Result<u64, Trap> {
        extern_slot(rt, st, &Value::String(s)).map_err(|e| {
            *st.wasm.pending.borrow_mut() = Some(e);
            Trap::Host
        })
    };
    match builtin {
        JsStringBuiltin::Test => {
            let is_str = args[0] != 0 && (args[0] & GC_TAG_MASK) == 0 && extern_value(rt, st, args[0]).is_string();
            results[0] = u64::from(is_str);
        }
        JsStringBuiltin::Cast => {
            let _ = get_str(rt, args[0])?;
            results[0] = args[0];
        }
        JsStringBuiltin::FromCharCodeArray => {
            let arr_slot = args[0];
            if (arr_slot & GC_TAG_MASK) != GC_ARRAY_TAG {
                return Err(Trap::NullReference);
            }
            let addr = (arr_slot & !GC_TAG_MASK) as u32;
            let start = args[1] as u32 as u64;
            let count = args[2] as u32 as u64;
            let Some(arr) = store.array(addr) else { return Err(Trap::NullReference) };
            let end = start.checked_add(count).ok_or(Trap::ArrayOutOfBounds)?;
            if end > arr.len() as u64 {
                return Err(Trap::ArrayOutOfBounds);
            }
            let units: Vec<u16> = arr.elems[start as usize..end as usize].iter().map(|&v| v as u16).collect();
            results[0] = put_str(rt, JsStr::from_units(units))?;
        }
        JsStringBuiltin::IntoCharCodeArray => {
            let s = get_str(rt, args[0])?;
            let arr_slot = args[1];
            if (arr_slot & GC_TAG_MASK) != GC_ARRAY_TAG {
                return Err(Trap::NullReference);
            }
            let addr = (arr_slot & !GC_TAG_MASK) as u32;
            let start = args[2] as u32 as u64;
            let units = s.as_slice();
            let Some(arr) = store.array_mut(addr) else { return Err(Trap::NullReference) };
            let end = start.checked_add(units.len() as u64).ok_or(Trap::ArrayOutOfBounds)?;
            if end > arr.len() as u64 {
                return Err(Trap::ArrayOutOfBounds);
            }
            for (i, &u) in units.iter().enumerate() {
                arr.elems[start as usize + i] = u64::from(u);
            }
            results[0] = units.len() as u32 as u64;
        }
        JsStringBuiltin::FromCharCode => {
            let u = args[0] as u16;
            results[0] = put_str(rt, JsStr::from_slice(&[u]))?;
        }
        JsStringBuiltin::FromCodePoint => {
            let cp = args[0] as u32;
            if cp > 0x10_FFFF {
                return Err(Trap::InvalidConversion);
            }
            let s = if cp <= 0xFFFF {
                JsStr::from_slice(&[cp as u16])
            } else {
                let v = cp - 0x10000;
                JsStr::from_slice(&[(0xD800 + (v >> 10)) as u16, (0xDC00 + (v & 0x3FF)) as u16])
            };
            results[0] = put_str(rt, s)?;
        }
        JsStringBuiltin::CharCodeAt => {
            let s = get_str(rt, args[0])?;
            let idx = args[1] as u32 as usize;
            let units = s.as_slice();
            if idx >= units.len() {
                return Err(Trap::ArrayOutOfBounds);
            }
            results[0] = u64::from(units[idx]);
        }
        JsStringBuiltin::CodePointAt => {
            let s = get_str(rt, args[0])?;
            let idx = args[1] as u32 as usize;
            let units = s.as_slice();
            if idx >= units.len() {
                return Err(Trap::ArrayOutOfBounds);
            }
            let first = units[idx];
            let cp = if (0xD800..=0xDBFF).contains(&first)
                && idx + 1 < units.len()
                && (0xDC00..=0xDFFF).contains(&units[idx + 1])
            {
                0x10000 + ((u32::from(first) - 0xD800) << 10) + (u32::from(units[idx + 1]) - 0xDC00)
            } else {
                u32::from(first)
            };
            results[0] = u64::from(cp);
        }
        JsStringBuiltin::Length => {
            let s = get_str(rt, args[0])?;
            results[0] = s.len() as u32 as u64;
        }
        JsStringBuiltin::Concat => {
            let a = get_str(rt, args[0])?;
            let b = get_str(rt, args[1])?;
            results[0] = put_str(rt, JsStr::concat(&a, &b))?;
        }
        JsStringBuiltin::Substring => {
            let s = get_str(rt, args[0])?;
            let start = args[1] as u32 as usize;
            let end = args[2] as u32 as usize;
            let len = s.len();
            let sub = if start >= len || end <= start {
                JsStr::empty()
            } else {
                s.substring(start, end.min(len))
            };
            results[0] = put_str(rt, sub)?;
        }
        JsStringBuiltin::Equals => {
            let a = if args[0] == 0 { None } else { Some(get_str(rt, args[0])?) };
            let b = if args[1] == 0 { None } else { Some(get_str(rt, args[1])?) };
            let eq = match (a, b) {
                (None, None) => true,
                (Some(x), Some(y)) => x.as_slice() == y.as_slice(),
                _ => false,
            };
            results[0] = u64::from(eq);
        }
        JsStringBuiltin::Compare => {
            let a = get_str(rt, args[0])?;
            let b = get_str(rt, args[1])?;
            let ord = match a.as_slice().cmp(b.as_slice()) {
                std::cmp::Ordering::Less => (-1i32) as u32 as u64,
                std::cmp::Ordering::Equal => 0,
                std::cmp::Ordering::Greater => 1,
            };
            results[0] = ord;
        }
    }
    Ok(())
}

// ----- Running ------------------------------------------------------------------------------

/// Before code runs: the bytes of the memories go from their ArrayBuffers
/// into the store.
fn enter(rt: &mut Runtime, st: &State, store: &mut Store) {
    for (&memory, buffer) in st.wasm.buffers.borrow().iter() {
        let mut bytes = Vec::new();
        rt.swap_array_buffer_bytes(&rt.rooted(buffer.root), &mut bytes);
        bytes.resize(buffer.len, 0);
        *store.memory_mut(memory) = bytes;
    }
}

/// When script may run again: the bytes go back. A fixed-length memory that
/// grew gets a new ArrayBuffer and the old one is detached; a resizable one
/// grows in place.
fn leave(rt: &mut Runtime, st: &State, store: &mut Store) {
    for (&memory, buffer) in st.wasm.buffers.borrow_mut().iter_mut() {
        let mut bytes = std::mem::take(store.memory_mut(memory));
        let object = rt.rooted(buffer.root);
        if bytes.len() == buffer.len || buffer.resizable {
            buffer.len = bytes.len();
            rt.swap_array_buffer_bytes(&object, &mut bytes);
        } else {
            rt.detach_array_buffer(&object);
            rt.unroot(buffer.root);
            buffer.len = bytes.len();
            let fresh = rt.new_host_array_buffer(bytes);
            rt.set_host_data(&fresh, Rc::new(WasmBufferBrand { memory, resizable: false, shared: false }));
            buffer.root = rt.root(fresh);
        }
    }
}

/// Bring the bytes of a memory back into the store for good; its
/// ArrayBuffer, if it has shown one, is detached.
fn reclaim(rt: &mut Runtime, st: &State, memory: u32) {
    let Some(buffer) = st.wasm.buffers.borrow_mut().remove(&memory) else { return };
    let object = rt.unroot(buffer.root);
    let mut bytes = Vec::new();
    rt.swap_array_buffer_bytes(&object, &mut bytes);
    bytes.resize(buffer.len, 0);
    rt.detach_array_buffer(&object);
    *st.wasm.store.borrow_mut().memory_mut(memory) = bytes;
}

/// The size of a memory in bytes, wherever its bytes are.
fn memory_len(st: &State, memory: u32) -> usize {
    if let Some(block) = st.wasm.store.borrow().memory_shared(memory) {
        return block.len();
    }
    match st.wasm.buffers.borrow().get(&memory) {
        Some(b) => b.len,
        None => st.wasm.store.borrow().memory(memory).len(),
    }
}

fn js_thrown_to_trap(rt: &mut Runtime, st: &State, thrown: Value) -> Trap {
    if rt.is_terminated() {
        *st.wasm.pending.borrow_mut() = Some(thrown);
        return Trap::Host;
    }
    if let Some(b) = rt.host_data::<ExnBrand>(&thrown) {
        return Trap::Exception(b.0);
    }
    match extern_slot(rt, st, &thrown) {
        Ok(slot) => Trap::Exception(st.wasm.store.borrow_mut().new_exn(st.wasm.js_tag.get(), vec![slot])),
        Err(e) => {
            *st.wasm.pending.borrow_mut() = Some(e);
            Trap::Host
        }
    }
}

struct JsHost<'a> {
    rt: &'a mut Runtime,
    st: &'a Rc<State>,
    interrupt: Arc<AtomicBool>,
}

impl Host for JsHost<'_> {
    fn call(&mut self, store: &mut Store, id: u32, ty: &FuncType, args: &[u64], results: &mut [u64]) -> Result<(), Trap> {
        let (rt, st) = (&mut *self.rt, self.st);
        let kind = match st.wasm.host_funcs.borrow().get(id as usize) {
            Some(HostFunc::JsString(b)) => return call_js_string_builtin(rt, st, store, *b, args, results),
            Some(HostFunc::Js(r)) => (false, *r),
            Some(HostFunc::Suspending(r)) => (true, *r),
            None => return Err(Trap::Host),
        };
        leave(rt, st, store);
        st.wasm.store.replace(std::mem::take(store));
        let r = if kind.0 {
            call_suspending_import(rt, st, kind.1, ty, args)
        } else {
            call_js_import(rt, st, kind.1, ty, args, results).map_err(|thrown| js_thrown_to_trap(rt, st, thrown))
        };
        *store = st.wasm.store.take();
        enter(rt, st, store);
        r
    }
    /// The script's time limit holds for WebAssembly code too.
    fn interrupted(&mut self) -> bool {
        self.interrupt.load(Ordering::Relaxed) || self.rt.deadline().is_some_and(|d| Instant::now() >= d)
    }
    fn can_block(&self) -> bool {
        self.rt.can_block()
    }
    fn wait_interrupt(&self) -> Option<Arc<AtomicBool>> {
        Some(self.interrupt.clone())
    }
}

/// Call a regular JS function behind host function `root`.
fn call_js_import(rt: &mut Runtime, st: &Rc<State>, root: RootId, ty: &FuncType, args: &[u64], results: &mut [u64]) -> Result<(), Value> {
    if unrepresentable(&ty.params) || unrepresentable(&ty.results) {
        return Err(rt.throw_type_error("WebAssembly: an imported function whose signature has v128 or exnref cannot be called"));
    }
    let f = rt.rooted(root);
    let values: Vec<Value> = args.iter().zip(&ty.params).map(|(&s, &t)| from_slot(rt, st, s, t)).collect();
    // A regular JS frame on the stack prevents inner Wasm calls from suspending.
    let prev = st.wasm.suspendable.replace(false);
    let r = rt.call_value(&f, &Value::Undefined, &values);
    st.wasm.suspendable.set(prev);
    let r = r?;
    let slots = js_to_results(rt, st, &r, &ty.results)?;
    results.copy_from_slice(&slots);
    Ok(())
}

/// Call a `WebAssembly.Suspending` import: validates suspendability, invokes
/// the JS callable, wraps its return value with `Promise.resolve`, and signals
/// `Trap::Suspend`.
fn call_suspending_import(rt: &mut Runtime, st: &Rc<State>, root: RootId, ty: &FuncType, args: &[u64]) -> Result<(), Trap> {
    if unrepresentable(&ty.params) || unrepresentable(&ty.results) {
        let e = rt.throw_type_error("WebAssembly: an imported function whose signature has v128 or exnref cannot be called");
        return Err(js_thrown_to_trap(rt, st, e));
    }
    if !st.wasm.suspendable.get() {
        let e = suspend_error(rt, st, "WebAssembly: trying to suspend without WebAssembly.promising or across JS frames");
        return Err(js_thrown_to_trap(rt, st, e));
    }
    let f = rt.rooted(root);
    let values: Vec<Value> = args.iter().zip(&ty.params).map(|(&s, &t)| from_slot(rt, st, s, t)).collect();
    // While the suspending JS callable itself runs, inner unwrapped Wasm cannot suspend this stack.
    let prev = st.wasm.suspendable.replace(false);
    let ret = rt.call_value(&f, &Value::Undefined, &values);
    st.wasm.suspendable.set(prev);
    let val = match ret {
        Ok(v) => v,
        Err(thrown) => return Err(js_thrown_to_trap(rt, st, thrown)),
    };
    let promise = match promise_resolve(rt, st, val) {
        Ok(p) => p,
        Err(thrown) => return Err(js_thrown_to_trap(rt, st, thrown)),
    };
    *st.wasm.pending_suspend.borrow_mut() = Some(PendingSuspend { promise: rt.root(promise), ty: Rc::new(ty.clone()) });
    Err(Trap::Suspend)
}

fn promise_resolve(rt: &mut Runtime, st: &State, val: Value) -> Result<Value, Value> {
    let ctor = rt.rooted(st.wasm.promise_ctor.get().expect("Promise"));
    let res = rt.rooted(st.wasm.promise_resolve.get().expect("Promise.resolve"));
    rt.call_value(&res, &ctor, &[val])
}

fn promise_reject(rt: &mut Runtime, st: &State, err: Value) -> Result<Value, Value> {
    let ctor = rt.rooted(st.wasm.promise_ctor.get().expect("Promise"));
    let rej = rt.rooted(st.wasm.promise_reject.get().expect("Promise.reject"));
    rt.call_value(&rej, &ctor, &[err])
}

fn make_deferred(rt: &mut Runtime, st: &State) -> Result<(Value, RootId, RootId), Value> {
    let ctor = rt.rooted(st.wasm.promise_ctor.get().expect("Promise"));
    let captured: Rc<RefCell<Option<(RootId, RootId)>>> = Rc::new(RefCell::new(None));
    let cap = captured.clone();
    let executor = rt.new_function("", 2, move |rt, _this, args| {
        let r = rt.root(arg(args, 0));
        let j = rt.root(arg(args, 1));
        *cap.borrow_mut() = Some((r, j));
        Ok(Value::Undefined)
    });
    let promise = rt.construct_value(&ctor, &[executor], None)?;
    let (res, rej) = captured.borrow_mut().take().expect("Promise executor ran synchronously");
    Ok((promise, res, rej))
}

fn call_promising(rt: &mut Runtime, st: &Rc<State>, addr: u32, args: &[Value]) -> Result<Value, Value> {
    let ty = st.wasm.store.borrow().func_type(addr);
    if unrepresentable(&ty.params) || unrepresentable(&ty.results) {
        let e = rt.throw_type_error("WebAssembly: a function whose signature has v128 or exnref cannot be called from JavaScript");
        return promise_reject(rt, st, e);
    }
    let mut slots = Vec::with_capacity(ty.params.len());
    for (i, &t) in ty.params.iter().enumerate() {
        match to_slot(rt, st, &arg(args, i), t) {
            Ok(s) => slots.push(s),
            Err(e) => return promise_reject(rt, st, e),
        }
    }
    let prev = st.wasm.suspendable.replace(true);
    let res = run(rt, st, |store, host| store.call_resumable(addr, &slots, host));
    st.wasm.suspendable.set(prev);
    match res {
        Ok(ExecResult::Done(results)) => {
            let js_val = results_to_js(rt, st, &results, &ty.results);
            promise_resolve(rt, st, js_val)
        }
        Err(trap) => {
            let err = trap_value(rt, st, trap);
            promise_reject(rt, st, err)
        }
        Ok(ExecResult::Suspended(suspended)) => {
            let pending = st.wasm.pending_suspend.borrow_mut().take().expect("pending suspend");
            let (outer_promise, res_root, rej_root) = make_deferred(rt, st)?;
            attach_resume(rt, st, suspended, pending, ty.results.clone(), res_root, rej_root)?;
            Ok(outer_promise)
        }
    }
}

fn attach_resume(
    rt: &mut Runtime,
    st: &Rc<State>,
    suspended: Suspended,
    pending: PendingSuspend,
    outer_results: Vec<ValType>,
    res_root: RootId,
    rej_root: RootId,
) -> Result<(), Value> {
    let promise = rt.unroot(pending.promise);
    let import_results = pending.ty.results.clone();
    let shared_susp = Rc::new(RefCell::new(Some(suspended)));
    let shared_roots = Rc::new(Cell::new(Some((res_root, rej_root))));

    let s1 = shared_susp.clone();
    let r1 = shared_roots.clone();
    let st1 = st.clone();
    let or1 = outer_results.clone();
    let on_fulfilled = rt.new_function("", 1, move |rt, _this, args| {
        let Some(susp) = s1.borrow_mut().take() else { return Ok(Value::Undefined) };
        let Some((res_r, rej_r)) = r1.take() else { return Ok(Value::Undefined) };
        let outcome = match js_to_results(rt, &st1, &arg(args, 0), &import_results) {
            Ok(slots) => Ok(slots),
            Err(e) => Err(js_thrown_to_trap(rt, &st1, e)),
        };
        drive_resume(rt, &st1, susp, outcome, &or1, res_r, rej_r);
        Ok(Value::Undefined)
    });

    let s2 = shared_susp;
    let r2 = shared_roots;
    let st2 = st.clone();
    let or2 = outer_results;
    let on_rejected = rt.new_function("", 1, move |rt, _this, args| {
        let Some(susp) = s2.borrow_mut().take() else { return Ok(Value::Undefined) };
        let Some((res_r, rej_r)) = r2.take() else { return Ok(Value::Undefined) };
        let trap = js_thrown_to_trap(rt, &st2, arg(args, 0));
        drive_resume(rt, &st2, susp, Err(trap), &or2, res_r, rej_r);
        Ok(Value::Undefined)
    });

    let then_fn = rt.get(&promise, "then").map_err(|e| e.value)?;
    let _ = rt.call_value(&then_fn, &promise, &[on_fulfilled, on_rejected])?;
    Ok(())
}

fn drive_resume(
    rt: &mut Runtime,
    st: &Rc<State>,
    suspended: Suspended,
    outcome: Result<Vec<u64>, Trap>,
    outer_results: &[ValType],
    res_root: RootId,
    rej_root: RootId,
) {
    let prev = st.wasm.suspendable.replace(true);
    let res = run(rt, st, |store, host| store.resume(suspended, outcome, host));
    st.wasm.suspendable.set(prev);
    match res {
        Ok(ExecResult::Done(results)) => {
            let resolve = rt.unroot(res_root);
            rt.unroot(rej_root);
            let js_val = results_to_js(rt, st, &results, outer_results);
            let _ = rt.call_value(&resolve, &Value::Undefined, &[js_val]);
        }
        Err(trap) => {
            rt.unroot(res_root);
            let reject = rt.unroot(rej_root);
            let err = trap_value(rt, st, trap);
            let _ = rt.call_value(&reject, &Value::Undefined, &[err]);
        }
        Ok(ExecResult::Suspended(next_suspended)) => {
            let next_pending = st.wasm.pending_suspend.borrow_mut().take().expect("pending suspend");
            if let Err(e) = attach_resume(rt, st, next_suspended, next_pending, outer_results.to_vec(), res_root, rej_root) {
                rt.unroot(res_root);
                let reject = rt.unroot(rej_root);
                let _ = rt.call_value(&reject, &Value::Undefined, &[e]);
            }
        }
    }
}

/// Run code of the store: `f` gets the store and the host to run it with.
fn run<T, E>(rt: &mut Runtime, st: &Rc<State>, f: impl FnOnce(&mut Store, &mut JsHost) -> Result<T, E>) -> Result<T, E> {
    let mut store = st.wasm.store.take();
    enter(rt, st, &mut store);
    let interrupt = rt.interrupt_handle();
    let r = f(&mut store, &mut JsHost { rt, st, interrupt });
    leave(rt, st, &mut store);
    st.wasm.store.replace(store);
    r
}

/// What a trap is to script: a RuntimeError, or what an import threw.
fn trap_value(rt: &mut Runtime, st: &Rc<State>, trap: Trap) -> Value {
    match trap {
        Trap::Host => st.wasm.pending.borrow_mut().take().unwrap_or(Value::Undefined),
        Trap::Exception(e) => exception_value(rt, st, e),
        Trap::Interrupted => rt.terminate_execution(),
        Trap::StackExhausted => rt.throw_range_error("Maximum call stack size exceeded"),
        t => error(rt, st, RUNTIME_ERROR, t.message()),
    }
}

/// What an exception that leaves WebAssembly is to script: the value a
/// script threw (for the JS tag), else its `WebAssembly.Exception`.
fn exception_value(rt: &mut Runtime, st: &Rc<State>, e: u32) -> Value {
    let (tag, first) = {
        let store = st.wasm.store.borrow();
        (store.exn_tag(e), store.exn_values(e).first().copied())
    };
    if tag == st.wasm.js_tag.get() {
        return from_slot(rt, st, first.unwrap_or(0), ValType::ExternRef);
    }
    if let Some(&root) = st.wasm.exn_objects.borrow().get(&e) {
        return rt.rooted(root);
    }
    let Some(make) = st.wasm.make_exception.get() else { return Value::Undefined };
    let make = rt.rooted(make);
    let object = rt.call_value(&make, &Value::Undefined, &[Value::Number(f64::from(e)), Value::Number(f64::from(tag))]).unwrap_or_else(|e| e);
    brand_exception(rt, st, &object, e);
    object
}

fn brand_exception(rt: &mut Runtime, st: &State, object: &Value, e: u32) {
    rt.set_host_data(object, Rc::new(ExnBrand(e)));
    let root = rt.root(object.clone());
    st.wasm.exn_objects.borrow_mut().insert(e, root);
}

/// The exception a `WebAssembly.Exception` stands for.
fn exn_arg(rt: &mut Runtime, args: &[Value], i: usize) -> Result<u32, Value> {
    match rt.host_data::<ExnBrand>(&arg(args, i)) {
        Some(b) => Ok(b.0),
        None => Err(rt.throw_type_error("not a WebAssembly.Exception")),
    }
}

fn limits_items(l: Limits) -> Vec<Value> {
    vec![Value::Number(f64::from(l.min)), Value::Number(l.max.map_or(-1.0, f64::from)), Value::Bool(l.idx64)]
}

/// A list of value type names, as a script array of strings.
fn type_names(rt: &mut Runtime, types: &[ValType]) -> Value {
    let items = types.iter().map(|t| Value::str(t.name())).collect();
    rt.new_array(items)
}

// ----- Resizable / Fixed-Length Memory Buffers ----------------------------------------------

fn memory_addr_from_this(rt: &mut Runtime, this: &Value) -> Result<u32, Value> {
    match rt.host_data::<Brand>(this).map(|b| b.0) {
        Some(Extern::Memory(m)) => Ok(m),
        _ => Err(rt.throw_type_error("not a WebAssembly.Memory")),
    }
}

fn freeze_object(rt: &mut Runtime, obj: &Value) {
    if let Ok(freeze) = rt.eval("Object.freeze", "slopbrowse:wasm") {
        let _ = rt.call_value(&freeze, &Value::Undefined, &[obj.clone()]);
    }
}

fn make_resizable_array_buffer(rt: &mut Runtime, st: &State, memory: u32, mut bytes: Vec<u8>, max_bytes: usize) -> Result<Value, Value> {
    let ab_ctor = rt.rooted(st.wasm.orig_ab_ctor.get().expect("ArrayBuffer"));
    let opts = rt.new_object();
    let _ = rt.set(&opts, "maxByteLength", Value::Number(max_bytes as f64));
    let ab = rt.construct_value(&ab_ctor, &[Value::Number(0.0), opts], None)?;
    rt.swap_array_buffer_bytes(&ab, &mut bytes);
    rt.set_host_data(&ab, Rc::new(WasmBufferBrand { memory, resizable: true, shared: false }));
    Ok(ab)
}

fn memory_to_fixed_length_buffer(rt: &mut Runtime, st: &State, memory: u32) -> Result<Value, Value> {
    let shared = st.wasm.store.borrow().memory_shared(memory);
    if let Some(block) = shared {
        let len = block.len();
        if let Some(b) = st.wasm.shared_buffers.borrow().get(&memory).filter(|b| !b.resizable && b.len == len) {
            return Ok(rt.rooted(b.root));
        }
        let object = rt.new_shared_array_buffer(block, Some(len));
        rt.set_host_data(&object, Rc::new(WasmBufferBrand { memory, resizable: false, shared: true }));
        freeze_object(rt, &object);
        let fresh = Buffer { root: rt.root(object.clone()), len, resizable: false };
        if let Some(old) = st.wasm.shared_buffers.borrow_mut().insert(memory, fresh) {
            rt.unroot(old.root);
        }
        return Ok(object);
    }
    if let Some(b) = st.wasm.buffers.borrow().get(&memory) {
        if !b.resizable {
            return Ok(rt.rooted(b.root));
        }
    }
    reclaim(rt, st, memory);
    let bytes = std::mem::take(st.wasm.store.borrow_mut().memory_mut(memory));
    let len = bytes.len();
    let object = rt.new_host_array_buffer(bytes);
    rt.set_host_data(&object, Rc::new(WasmBufferBrand { memory, resizable: false, shared: false }));
    st.wasm.buffers.borrow_mut().insert(memory, Buffer { root: rt.root(object.clone()), len, resizable: false });
    Ok(object)
}

fn memory_to_resizable_buffer(rt: &mut Runtime, st: &State, memory: u32) -> Result<Value, Value> {
    let shared = st.wasm.store.borrow().memory_shared(memory);
    if let Some(block) = shared {
        if let Some(b) = st.wasm.shared_buffers.borrow().get(&memory).filter(|b| b.resizable) {
            return Ok(rt.rooted(b.root));
        }
        let len = block.len();
        let object = rt.new_shared_array_buffer(block, None);
        rt.set_host_data(&object, Rc::new(WasmBufferBrand { memory, resizable: true, shared: true }));
        freeze_object(rt, &object);
        let fresh = Buffer { root: rt.root(object.clone()), len, resizable: true };
        if let Some(old) = st.wasm.shared_buffers.borrow_mut().insert(memory, fresh) {
            rt.unroot(old.root);
        }
        return Ok(object);
    }
    if let Some(b) = st.wasm.buffers.borrow().get(&memory) {
        if b.resizable {
            return Ok(rt.rooted(b.root));
        }
    }
    let limits = st.wasm.store.borrow().memory_type(memory);
    let max_pages = limits.max.unwrap_or(MAX_PAGES).min(PAGE_LIMIT);
    let max_bytes = max_pages as usize * PAGE;
    reclaim(rt, st, memory);
    let bytes = std::mem::take(st.wasm.store.borrow_mut().memory_mut(memory));
    let len = bytes.len();
    let object = make_resizable_array_buffer(rt, st, memory, bytes, max_bytes)?;
    st.wasm.buffers.borrow_mut().insert(memory, Buffer { root: rt.root(object.clone()), len, resizable: true });
    Ok(object)
}

fn to_index(rt: &mut Runtime, v: &Value) -> Result<usize, Value> {
    if v.is_undefined() {
        return Ok(0);
    }
    let n = rt.to_num(v)?;
    if n.is_nan() || n == 0.0 {
        return Ok(0);
    }
    let t = n.trunc();
    if t < 0.0 || t > 9007199254740991.0 || t.is_infinite() {
        return Err(rt.throw_range_error("Invalid index"));
    }
    Ok(t as usize)
}

// ----- Natives ------------------------------------------------------------------------------

/// The import object's value for each import of `compiled`, as externs.
fn resolve_imports(rt: &mut Runtime, st: &Rc<State>, compiled: &CompiledModule, imports: &Value) -> Result<Vec<Extern>, Value> {
    let module = &compiled.module;
    let has_external = compiled.bindings.iter().any(|b| matches!(b, ImportBinding::External));
    if has_external && !imports.is_object() {
        return Err(rt.throw_type_error("WebAssembly.Instance(): the module has imports, so an imports object is needed"));
    }
    let mut externs = Vec::with_capacity(module.imports.len());
    for (import, binding) in module.imports.iter().zip(&compiled.bindings) {
        match binding {
            ImportBinding::JsString(builtin) => {
                let ImportDesc::Func(t) = import.desc else { unreachable!("validated builtin") };
                let id = {
                    let mut funcs = st.wasm.host_funcs.borrow_mut();
                    funcs.push(HostFunc::JsString(*builtin));
                    funcs.len() as u32 - 1
                };
                let canon_ty = st.wasm.store.borrow_mut().canonicalize_func_type(module, t);
                externs.push(Extern::Func(st.wasm.store.borrow_mut().new_host_func(canon_ty, id)));
                continue;
            }
            ImportBinding::StringConstant(s) => {
                let ImportDesc::Global(g) = import.desc else { unreachable!("validated string constant") };
                let slot = extern_slot(rt, st, &Value::str(s))?;
                externs.push(Extern::Global(st.wasm.store.borrow_mut().new_global(GlobalType { ty: g.ty, mutable: false }, slot)));
                continue;
            }
            ImportBinding::External => {}
        }
        let what = format!("WebAssembly.Instance(): import \"{}\" \"{}\"", import.module, import.name);
        let namespace = rt.get_key(imports, &Value::str(&import.module)).map_err(|e| e.value)?;
        if !namespace.is_object() {
            return Err(rt.throw_type_error(&format!("{what}: the module is not an object")));
        }
        let v = rt.get_key(&namespace, &Value::str(&import.name)).map_err(|e| e.value)?;
        let brand = rt.host_data::<Brand>(&v).map(|b| b.0);
        let ext = match (&import.desc, brand) {
            (ImportDesc::Func(_), Some(Extern::Func(f))) => Extern::Func(f),
            (ImportDesc::Func(t), _) if rt.host_data::<SuspendingBrand>(&v).is_some() => {
                let fn_root = rt.host_data::<SuspendingBrand>(&v).expect("checked").0;
                let fn_val = rt.rooted(fn_root);
                let id = {
                    let mut funcs = st.wasm.host_funcs.borrow_mut();
                    funcs.push(HostFunc::Suspending(rt.root(fn_val)));
                    funcs.len() as u32 - 1
                };
                let canon_ty = st.wasm.store.borrow_mut().canonicalize_func_type(module, *t);
                Extern::Func(st.wasm.store.borrow_mut().new_host_func(canon_ty, id))
            }
            (ImportDesc::Func(t), _) if rt.is_function(&v) => {
                let id = {
                    let mut funcs = st.wasm.host_funcs.borrow_mut();
                    funcs.push(HostFunc::Js(rt.root(v.clone())));
                    funcs.len() as u32 - 1
                };
                let canon_ty = st.wasm.store.borrow_mut().canonicalize_func_type(module, *t);
                Extern::Func(st.wasm.store.borrow_mut().new_host_func(canon_ty, id))
            }
            (ImportDesc::Func(_), _) => return Err(error(rt, st, LINK_ERROR, &format!("{what}: a function is needed"))),
            (ImportDesc::Global(_), Some(Extern::Global(g))) => Extern::Global(g),
            // A JS value stands for an immutable global holding it (Wasm JS API §5.1).
            (ImportDesc::Global(g), _) if !g.mutable => {
                let slot = match g.ty {
                    ValType::I32 | ValType::F32 | ValType::F64 => {
                        if !matches!(v, Value::Number(_)) {
                            return Err(error(rt, st, LINK_ERROR, &format!("{what}: a WebAssembly.Global or a number is needed")));
                        }
                        to_slot(rt, st, &v, g.ty)?
                    }
                    ValType::I64 => {
                        if !matches!(v, Value::BigInt(_)) {
                            return Err(error(rt, st, LINK_ERROR, &format!("{what}: a WebAssembly.Global or a BigInt is needed")));
                        }
                        to_slot(rt, st, &v, g.ty)?
                    }
                    ValType::V128 | ValType::ExnRef => {
                        return Err(error(rt, st, LINK_ERROR, &format!("{what}: a WebAssembly.Global is needed")));
                    }
                    _ => to_slot(rt, st, &v, g.ty)
                        .map_err(|_| error(rt, st, LINK_ERROR, &format!("{what}: the value does not fit the global's type")))?,
                };
                Extern::Global(st.wasm.store.borrow_mut().new_global(GlobalType { ty: g.ty, mutable: false }, slot))
            }
            (ImportDesc::Global(_), _) => return Err(error(rt, st, LINK_ERROR, &format!("{what}: a WebAssembly.Global or a number is needed"))),
            (ImportDesc::Memory(_), Some(Extern::Memory(m))) => Extern::Memory(m),
            (ImportDesc::Memory(_), _) => return Err(error(rt, st, LINK_ERROR, &format!("{what}: a WebAssembly.Memory is needed"))),
            (ImportDesc::Table(_), Some(Extern::Table(t))) => Extern::Table(t),
            (ImportDesc::Table(_), _) => return Err(error(rt, st, LINK_ERROR, &format!("{what}: a WebAssembly.Table is needed"))),
            (ImportDesc::Tag(_), Some(Extern::Tag(t))) => Extern::Tag(t),
            (ImportDesc::Tag(_), _) => return Err(error(rt, st, LINK_ERROR, &format!("{what}: a WebAssembly.Tag is needed"))),
        };
        externs.push(ext);
    }
    Ok(externs)
}

/// JS bootstrap run in a microtask immediately after `prelude.js` finishes
/// (during `ScriptHost::new`'s `run_cached("prelude.js") -> run_jobs()`), before
/// any page or worker script runs.
const WASM_PATCH_JS: &str = r#"(function(global, wasm) {
  const WA = global.WebAssembly;
  if (!WA) return;

  // 1. WebAssembly.Memory Resizable Buffers
  const MemProto = WA.Memory.prototype;
  function toFixedLengthBuffer() { return wasm.memoryToFixedLengthBuffer(this); }
  function toResizableBuffer() { return wasm.memoryToResizableBuffer(this); }
  Object.defineProperty(MemProto, 'toFixedLengthBuffer', { value: toFixedLengthBuffer, writable: true, enumerable: true, configurable: true });
  Object.defineProperty(MemProto, 'toResizableBuffer', { value: toResizableBuffer, writable: true, enumerable: true, configurable: true });

  const ABProto = global.ArrayBuffer && global.ArrayBuffer.prototype;
  if (ABProto) {
    function resize(newByteLength) { return wasm.abResize(this, newByteLength); }
    Object.defineProperty(ABProto, 'resize', { value: resize, writable: true, enumerable: false, configurable: true });
    function transfer() { return wasm.abTransfer(this, arguments.length > 0 ? arguments[0] : undefined, arguments.length > 0); }
    Object.defineProperty(ABProto, 'transfer', { value: transfer, writable: true, enumerable: false, configurable: true });
    function transferToFixedLength() { return wasm.abTransferFixed(this, arguments.length > 0 ? arguments[0] : undefined, arguments.length > 0); }
    Object.defineProperty(ABProto, 'transferToFixedLength', { value: transferToFixedLength, writable: true, enumerable: false, configurable: true });
  }
  const SABProto = global.SharedArrayBuffer && global.SharedArrayBuffer.prototype;
  if (SABProto && typeof SABProto.grow === 'function') {
    function grow(newByteLength) { return wasm.sabGrow(this, newByteLength); }
    Object.defineProperty(SABProto, 'grow', { value: grow, writable: true, enumerable: false, configurable: true });
  }

  // 2. WebAssembly JSPI (SuspendError, Suspending, promising)
  const SuspendError = class extends Error {};
  Object.defineProperty(SuspendError, 'name', { value: 'SuspendError', configurable: true });
  Object.defineProperty(SuspendError.prototype, 'name', { value: 'SuspendError', writable: true, configurable: true });
  wasm.setSuspendError(SuspendError);
  Object.defineProperty(WA, 'SuspendError', { value: SuspendError, writable: true, enumerable: false, configurable: true });

  class Suspending {
    constructor(fn) {
      if (typeof fn !== 'function') throw new TypeError('WebAssembly.Suspending(): argument 0 must be a function');
      wasm.brandSuspending(this, fn);
    }
  }
  Object.defineProperty(Suspending.prototype, Symbol.toStringTag, { value: 'WebAssembly.Suspending', configurable: true });
  Object.defineProperty(WA, 'Suspending', { value: Suspending, writable: true, enumerable: false, configurable: true });

  function promising(fn) { return wasm.promising(fn); }
  Object.defineProperty(WA, 'promising', { value: promising, writable: true, enumerable: true, configurable: true });

  // 3. WebAssembly CompileOptions (JS String Builtins)
  const OrigModule = WA.Module;
  const OrigInstance = WA.Instance;
  const WrappedModule = new Proxy(OrigModule, {
    construct(target, args, newTarget) {
      if (args.length < 1) return Reflect.construct(target, args, newTarget);
      wasm.setNextCompileOptions(args[1]);
      try {
        return Reflect.construct(target, [args[0]], newTarget);
      } finally {
        wasm.clearNextCompileOptions();
      }
    }
  });
  Object.defineProperty(OrigModule.prototype, 'constructor', { value: WrappedModule, writable: true, enumerable: false, configurable: true });
  Object.defineProperty(WA, 'Module', { value: WrappedModule, writable: true, enumerable: false, configurable: true });

  function validate(bytes) { return wasm.validateWithOptions(bytes, arguments[1]); }
  Object.defineProperty(WA, 'validate', { value: validate, writable: true, enumerable: true, configurable: true });

  function compile(bytes) {
    const options = arguments[1];
    return new Promise(resolve => resolve(new WrappedModule(bytes, options)));
  }
  Object.defineProperty(WA, 'compile', { value: compile, writable: true, enumerable: true, configurable: true });

  function instantiate(source) {
    const imports = arguments[1];
    const options = arguments[2];
    if (source instanceof WrappedModule) return new Promise(resolve => resolve(new OrigInstance(source, imports)));
    return new Promise(resolve => resolve(new WrappedModule(source, options))).then(module => ({ module, instance: new OrigInstance(module, imports) }));
  }
  Object.defineProperty(WA, 'instantiate', { value: instantiate, writable: true, enumerable: true, configurable: true });

  const responseBytes = source => Promise.resolve(source).then(response => {
    if (!(response instanceof Response)) throw new TypeError('WebAssembly: a Response (or a promise of one) is needed');
    const header = response.headers.get('content-type');
    const type = header === null ? '' : header.replace(/^[\t ]+|[\t ]+$/g, '').toLowerCase();
    if (type !== 'application/wasm') throw new TypeError(`WebAssembly: the response has the MIME type '${type}', not 'application/wasm'`);
    if (!response.ok) throw new TypeError(`WebAssembly: the response has status ${response.status}`);
    return response.arrayBuffer();
  });
  function compileStreaming(source) {
    const options = arguments[1];
    return responseBytes(source).then(bytes => new WrappedModule(bytes, options));
  }
  Object.defineProperty(WA, 'compileStreaming', { value: compileStreaming, writable: true, enumerable: true, configurable: true });

  function instantiateStreaming(source) {
    const imports = arguments[1];
    const options = arguments[2];
    return responseBytes(source).then(bytes => {
      const module = new WrappedModule(bytes, options);
      return { module, instance: new OrigInstance(module, imports) };
    });
  }
  Object.defineProperty(WA, 'instantiateStreaming', { value: instantiateStreaming, writable: true, enumerable: true, configurable: true });

  // 4. AbstractModuleSource is already the superclass of OrigModule (from prelude.js).
  wasm.setModuleCtor(OrigModule);

  // 5. WebAssembly.Function (Type Reflection)
  function WasmFunction(descriptor, func) {
    if (!new.target) throw new TypeError("WebAssembly.Function must be invoked with 'new'");
    if (arguments.length < 2) throw new TypeError('WebAssembly.Function requires 2 arguments');
    return wasm.functionNew(descriptor, func);
  }
  Object.defineProperty(WasmFunction, 'name', { value: 'Function', configurable: true });
  Object.defineProperty(WasmFunction, 'length', { value: 2, configurable: true });
  Object.setPrototypeOf(WasmFunction.prototype, Function.prototype);
  function wasmFunctionType() { return wasm.functionType(this); }
  Object.defineProperty(wasmFunctionType, 'name', { value: 'type', configurable: true });
  Object.defineProperty(WasmFunction.prototype, 'type', { value: wasmFunctionType, writable: true, enumerable: true, configurable: true });
  function staticFunctionType(fn) { return wasm.functionType(fn); }
  Object.defineProperty(staticFunctionType, 'name', { value: 'type', configurable: true });
  Object.defineProperty(WasmFunction, 'type', { value: staticFunctionType, writable: true, enumerable: true, configurable: true });
  wasm.setFunctionProto(WasmFunction.prototype);
  Object.defineProperty(WA, 'Function', { value: WasmFunction, writable: true, enumerable: false, configurable: true });

  // 6. WebAssembly.namespaceInstance & internal ESM helpers
  function namespaceInstance(ns) { return wasm.namespaceInstance(ns); }
  Object.defineProperty(WA, 'namespaceInstance', { value: namespaceInstance, writable: true, enumerable: true, configurable: true });
  Object.defineProperty(WA, Symbol.for('slop.wasm.esm'), {
    value: Object.freeze({
      m: (url, b64) => wasm.esmModule(url, b64),
      r: (url, inst) => wasm.esmRegisterInstance(url, inst),
      v: (ns, name, read) => wasm.esmImportValue(ns, name, read),
      g: (url, name, glob) => wasm.esmBindGlobal(url, name, glob),
    }),
    writable: false,
    enumerable: false,
    configurable: false,
  });
})"#;

fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    let mut buf = 0u32;
    let mut bits = 0u32;
    for &b in bytes {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            b' ' | b'\t' | b'\r' | b'\n' => continue,
            _ => return None,
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Some(out)
}

fn esm_compile_or_cached(rt: &mut Runtime, st: &Rc<State>, url: &str, b64: &str) -> Result<Value, Value> {
    if let Some(&root) = st.wasm.esm_modules.borrow().get(url) {
        return Ok(rt.rooted(root));
    }
    let bytes = decode_base64(b64).ok_or_else(|| error(rt, st, COMPILE_ERROR, "WebAssembly.Module(): invalid base64 payload"))?;
    let Some(ctor_root) = st.wasm.wasm_module_ctor.get() else {
        return Err(error(rt, st, COMPILE_ERROR, "WebAssembly.Module is not initialized"));
    };
    let ctor = rt.rooted(ctor_root);
    let view = rt.new_uint8_array(bytes)?;
    st.wasm.next_compile_esm.set(true);
    let res = rt.construct_value(&ctor, &[view], None);
    st.wasm.next_compile_esm.set(false);
    let mod_val = res?;
    st.wasm.esm_modules.borrow_mut().insert(url.to_string(), rt.root(mod_val.clone()));
    Ok(mod_val)
}

pub(super) fn install_wasm(rt: &mut Runtime, o: &Value, state: &Rc<State>) {
    state.wasm.store.borrow_mut().set_page_limit(PAGE_LIMIT);
    let js_tag = state.wasm.store.borrow_mut().new_tag(FuncType { params: vec![ValType::ExternRef], results: Vec::new() });
    state.wasm.js_tag.set(js_tag);
    state.wasm.bridge.set(Some(rt.root(o.clone())));
    // Capture clean intrinsics before any page script can mutate them.
    if let Ok(ids) = rt.eval("new Map()", "slopbrowse:wasm") {
        let get = rt.get(&ids, "get").unwrap_or(Value::Undefined);
        let set = rt.get(&ids, "set").unwrap_or(Value::Undefined);
        let list = rt.new_array(Vec::new());
        state.wasm.refs.set(Some(Refs { list: rt.root(list), ids: rt.root(ids), get: rt.root(get), set: rt.root(set) }));
    }
    if let Ok(ab) = rt.eval("ArrayBuffer", "slopbrowse:wasm") {
        state.wasm.orig_ab_ctor.set(Some(rt.root(ab.clone())));
        if let Ok(proto) = rt.get(&ab, "prototype") {
            if let Ok(v) = rt.get(&proto, "resize") {
                state.wasm.orig_ab_resize.set(Some(rt.root(v)));
            }
            if let Ok(v) = rt.get(&proto, "transfer") {
                state.wasm.orig_ab_transfer.set(Some(rt.root(v)));
            }
            if let Ok(v) = rt.get(&proto, "transferToFixedLength") {
                state.wasm.orig_ab_transfer_fixed.set(Some(rt.root(v)));
            }
        }
    }
    if let Ok(sab_grow) = rt.eval("typeof SharedArrayBuffer !== 'undefined' ? SharedArrayBuffer.prototype.grow : undefined", "slopbrowse:wasm") {
        if rt.is_function(&sab_grow) {
            state.wasm.orig_sab_grow.set(Some(rt.root(sab_grow)));
        }
    }
    if let Ok(p) = rt.eval("Promise", "slopbrowse:wasm") {
        state.wasm.promise_ctor.set(Some(rt.root(p.clone())));
        if let Ok(v) = rt.get(&p, "resolve") {
            state.wasm.promise_resolve.set(Some(rt.root(v)));
        }
        if let Ok(v) = rt.get(&p, "reject") {
            state.wasm.promise_reject.set(Some(rt.root(v)));
        }
    }
    if let Ok(f) = rt.eval(
        "(function(P,O,T){const h={set(){throw new T('Cannot set property on WebAssembly GC object')},deleteProperty(){throw new T('Cannot delete property on WebAssembly GC object')},defineProperty(){throw new T('Cannot define property on WebAssembly GC object')},preventExtensions(){throw new T('Cannot preventExtensions on WebAssembly GC object')},setPrototypeOf(){throw new T('Cannot setPrototypeOf on WebAssembly GC object')}};return function(){return new P(O.freeze(O.create(null)),h)}})(Proxy,Object,TypeError)",
        "slopbrowse:wasm",
    ) {
        state.wasm.gc_make_exotic.set(Some(rt.root(f)));
    }
    let sc_state = state.clone();
    rt.set_module_source_compiler(Rc::new(move |rt, url, tag| {
        let Some(rest) = tag.strip_prefix("/*__SLOP_WASM_SOURCE__:") else {
            return Ok(None);
        };
        let Some(b64) = rest.strip_suffix("*/") else {
            return Ok(None);
        };
        esm_compile_or_cached(rt, &sc_state, url, b64).map(Some)
    }));

    macro_rules! native {
        ($name:literal, $arity:literal, |$rt:ident, $st:ident, $args:ident| $body:expr) => {{
            let $st = state.clone();
            rt.define_method(o, $name, $arity, move |$rt, _this, $args| $body);
        }};
    }
    macro_rules! module {
        ($rt:ident, $st:ident, $args:ident) => {
            match $st.wasm.modules.borrow().get(addr($args, 0) as usize) {
                Some(c) => (c.module.clone(), c.bindings.clone()),
                None => return Err($rt.throw_type_error("not a WebAssembly.Module")),
            }
        };
    }
    native!("setErrors", 3, |rt, st, args| {
        st.wasm.errors.set(Some([rt.root(arg(args, 0)), rt.root(arg(args, 1)), rt.root(arg(args, 2))]));
        Ok(Value::Undefined)
    });
    native!("setSuspendError", 1, |rt, st, args| {
        st.wasm.suspend_error.set(Some(rt.root(arg(args, 0))));
        Ok(Value::Undefined)
    });
    native!("setModuleCtor", 1, |rt, st, args| {
        st.wasm.wasm_module_ctor.set(Some(rt.root(arg(args, 0))));
        Ok(Value::Undefined)
    });
    native!("setFunctionProto", 1, |rt, st, args| {
        st.wasm.wasm_func_proto.set(Some(rt.root(arg(args, 0))));
        Ok(Value::Undefined)
    });
    native!("functionNew", 2, |rt, st, args| {
        let desc = arg(args, 0);
        let func = arg(args, 1);
        if !desc.is_object() {
            return Err(rt.throw_type_error("WebAssembly.Function(): descriptor must be an object"));
        }
        let params_val = rt.get(&desc, "parameters").map_err(|e| e.value)?;
        if params_val.is_undefined() {
            return Err(rt.throw_type_error("WebAssembly.Function(): descriptor.parameters is required"));
        }
        let param_items = rt.iterate(&params_val).map_err(|e| e.value)?;
        let mut params = Vec::with_capacity(param_items.len());
        for item in &param_items {
            let name = rt.to_string(item);
            match val_type(&name) {
                Some(t) => params.push(t),
                None => return Err(rt.throw_type_error(&format!("WebAssembly.Function(): '{name}' is not a valid value type"))),
            }
        }
        let results_val = rt.get(&desc, "results").map_err(|e| e.value)?;
        if results_val.is_undefined() {
            return Err(rt.throw_type_error("WebAssembly.Function(): descriptor.results is required"));
        }
        let result_items = rt.iterate(&results_val).map_err(|e| e.value)?;
        let mut results = Vec::with_capacity(result_items.len());
        for item in &result_items {
            let name = rt.to_string(item);
            match val_type(&name) {
                Some(t) => results.push(t),
                None => return Err(rt.throw_type_error(&format!("WebAssembly.Function(): '{name}' is not a valid value type"))),
            }
        }
        if !rt.is_function(&func) {
            return Err(rt.throw_type_error("WebAssembly.Function(): argument 1 must be a function"));
        }
        let id = {
            let mut funcs = st.wasm.host_funcs.borrow_mut();
            funcs.push(HostFunc::Js(rt.root(func)));
            funcs.len() as u32 - 1
        };
        let addr = st.wasm.store.borrow_mut().new_host_func(FuncType { params, results }, id);
        Ok(func_object(rt, &st, addr))
    });
    native!("functionType", 1, |rt, st, args| {
        let Some(Extern::Func(a)) = rt.host_data::<Brand>(&arg(args, 0)).map(|b| b.0) else {
            return Err(rt.throw_type_error("WebAssembly.Function.type(): argument must be a WebAssembly function"));
        };
        let ty = st.wasm.store.borrow().func_type(a);
        let obj = rt.new_object();
        let params = type_names(rt, &ty.params);
        let results = type_names(rt, &ty.results);
        rt.set(&obj, "parameters", params).map_err(|e| e.value)?;
        rt.set(&obj, "results", results).map_err(|e| e.value)?;
        Ok(obj)
    });
    native!("esmModule", 2, |rt, st, args| {
        let url = super::text(rt, args, 0);
        let b64 = super::text(rt, args, 1);
        esm_compile_or_cached(rt, &st, &url, &b64)
    });
    native!("esmRegisterInstance", 2, |rt, st, args| {
        let url = super::text(rt, args, 0);
        let inst = arg(args, 1);
        st.wasm.esm_instances.borrow_mut().insert(url, rt.root(inst));
        Ok(Value::Undefined)
    });
    native!("esmImportValue", 3, |rt, st, args| {
        let ns = arg(args, 0);
        let name = super::text(rt, args, 1);
        let read_binding = arg(args, 2);
        if let Some(url) = rt.module_namespace_url(&ns) {
            if let Some(inst_root) = st.wasm.esm_instances.borrow().get(&url).copied() {
                let inst = rt.rooted(inst_root);
                let exports = rt.get(&inst, "exports").map_err(|e| e.value)?;
                return rt.get_key(&exports, &Value::str(&name)).map_err(|e| e.value);
            }
        }
        match rt.call_value(&read_binding, &Value::Undefined, &[]) {
            Ok(v) => Ok(v),
            Err(e) => {
                let is_ref_err = rt.get(&e, "name").ok().and_then(|v| v.as_string()).as_deref() == Some("ReferenceError");
                if is_ref_err {
                    Err(error(rt, &st, LINK_ERROR, &format!("WebAssembly ESM import \"{name}\" accessed before initialization")))
                } else {
                    Err(e)
                }
            }
        }
    });
    native!("esmBindGlobal", 3, |rt, st, args| {
        let url = super::text(rt, args, 0);
        let name = super::text(rt, args, 1);
        let global_obj = arg(args, 2);
        let Some(Extern::Global(g_addr)) = rt.host_data::<Brand>(&global_obj).map(|b| b.0) else {
            return Ok(Value::Undefined);
        };
        let state = st.clone();
        let getter = rt.new_function("", 0, move |rt, _this, _args| {
            let (ty, slot) = {
                let store = state.wasm.store.borrow();
                (store.global_type(g_addr).ty, store.global_get(g_addr))
            };
            Ok(from_slot(rt, &state, slot, ty))
        });
        rt.set_module_export_getter(&url, &name, getter);
        Ok(Value::Undefined)
    });
    native!("namespaceInstance", 1, |rt, st, args| {
        let ns = arg(args, 0);
        let Some(url) = rt.module_namespace_url(&ns) else {
            return Err(rt.throw_type_error("WebAssembly.namespaceInstance(): argument must be a WebAssembly module namespace"));
        };
        match st.wasm.esm_instances.borrow().get(&url).copied() {
            Some(root) => Ok(rt.rooted(root)),
            None => Err(rt.throw_type_error("WebAssembly.namespaceInstance(): argument is not a WebAssembly module namespace")),
        }
    });
    native!("brandSuspending", 2, |rt, _st, args| {
        let obj = arg(args, 0);
        let fn_val = arg(args, 1);
        let fn_root = rt.root(fn_val);
        rt.set_host_data(&obj, Rc::new(SuspendingBrand(fn_root)));
        Ok(Value::Undefined)
    });
    native!("promising", 1, |rt, st, args| {
        let f = arg(args, 0);
        let Some(Extern::Func(a)) = rt.host_data::<Brand>(&f).map(|b| b.0) else {
            return Err(rt.throw_type_error("WebAssembly.promising(): argument 0 must be a WebAssembly exported function"));
        };
        let params = st.wasm.store.borrow().func_type(a).params.len() as u32;
        let state = st.clone();
        Ok(rt.new_function("promising", params, move |rt, _this, call_args| call_promising(rt, &state, a, call_args)))
    });
    native!("setNextCompileOptions", 1, |rt, st, args| {
        let v = arg(args, 0);
        if let Some(old) = st.wasm.next_compile_options.borrow_mut().take() {
            rt.unroot(old);
        }
        if !v.is_undefined() {
            *st.wasm.next_compile_options.borrow_mut() = Some(rt.root(v));
        }
        Ok(Value::Undefined)
    });
    native!("clearNextCompileOptions", 0, |rt, st, _args| {
        if let Some(old) = st.wasm.next_compile_options.borrow_mut().take() {
            rt.unroot(old);
        }
        Ok(Value::Undefined)
    });
    // Mark a script object as standing for something in the store.
    native!("brand", 3, |rt, _st, args| {
        let a = addr(args, 2);
        let ext = match addr(args, 1) {
            1 => Extern::Table(a),
            2 => Extern::Memory(a),
            4 => Extern::Tag(a),
            _ => Extern::Global(a),
        };
        rt.set_host_data(&arg(args, 0), Rc::new(Brand(ext)));
        Ok(Value::Undefined)
    });
    native!("validate", 1, |rt, _st, args| {
        let Some(bytes) = rt.buffer_source_bytes(&arg(args, 0)) else {
            return Err(rt.throw_type_error("WebAssembly.validate(): the argument must be a buffer source"));
        };
        Ok(Value::Bool(Module::new(&bytes).is_ok()))
    });
    native!("validateWithOptions", 2, |rt, _st, args| {
        let Some(bytes) = rt.buffer_source_bytes(&arg(args, 0)) else {
            return Err(rt.throw_type_error("WebAssembly.validate(): the argument must be a buffer source"));
        };
        let opts = parse_compile_options(rt, &arg(args, 1))?;
        let ok = Module::new(&bytes).ok().is_some_and(|m| bind_module_imports(&m, &opts).is_ok());
        Ok(Value::Bool(ok))
    });
    // The number of a new module made from bytes.
    native!("compile", 1, |rt, st, args| {
        let Some(bytes) = rt.buffer_source_bytes(&arg(args, 0)) else {
            return Err(rt.throw_type_error("WebAssembly.Module(): the argument must be a buffer source"));
        };
        let opts = if st.wasm.next_compile_esm.replace(false) {
            CompileOptions {
                js_string: true,
                imported_string_constants: Some("wasm:js/string-constants".into()),
                esm_mode: true,
            }
        } else {
            let opts_val = st.wasm.next_compile_options.borrow_mut().take().map(|r| rt.unroot(r)).unwrap_or(Value::Undefined);
            parse_compile_options(rt, &opts_val)?
        };
        if !opts.esm_mode {
            let doc_url = st.url.borrow().clone();
            let (allowed, violations) = st.csp.borrow().check_wasm_eval(&doc_url);
            if !violations.is_empty() {
                st.record_csp_violations(None, violations);
            }
            if !allowed {
                return Err(error(
                    rt,
                    &st,
                    COMPILE_ERROR,
                    "WebAssembly.Module(): Refused to compile or instantiate WebAssembly module because neither 'wasm-unsafe-eval' nor 'unsafe-eval' is an allowed source of script in the Content Security Policy.",
                ));
            }
        }
        match Module::new(&bytes) {
            Ok(m) => {
                let bindings = match bind_module_imports(&m, &opts) {
                    Ok(b) => b,
                    Err(why) => return Err(error(rt, &st, COMPILE_ERROR, &format!("WebAssembly.Module(): {why}"))),
                };
                let mut modules = st.wasm.modules.borrow_mut();
                modules.push(CompiledModule { module: Rc::new(m), bindings });
                st.wasm.sources.borrow_mut().push(Rc::from(bytes));
                Ok(Value::Number((modules.len() - 1) as f64))
            }
            Err(e) => Err(error(rt, &st, COMPILE_ERROR, &format!("WebAssembly.Module(): {e}"))),
        }
    });
    native!("moduleImports", 1, |rt, st, args| {
        let (m, bindings) = module!(rt, st, args);
        let items = m
            .imports
            .iter()
            .zip(&bindings)
            .filter(|(_, b)| matches!(b, ImportBinding::External))
            .map(|(i, _)| {
                let kind = match i.desc {
                    ImportDesc::Func(_) => "function",
                    ImportDesc::Table(_) => "table",
                    ImportDesc::Memory(_) => "memory",
                    ImportDesc::Global(_) => "global",
                    ImportDesc::Tag(_) => "tag",
                };
                rt.new_array(vec![Value::str(&i.module), Value::str(&i.name), Value::str(kind)])
            })
            .collect();
        Ok(rt.new_array(items))
    });
    native!("moduleExports", 1, |rt, st, args| {
        let (m, _) = module!(rt, st, args);
        let items = m.exports.iter().map(|e| rt.new_array(vec![Value::str(&e.name), Value::str(e.kind.name())])).collect();
        Ok(rt.new_array(items))
    });
    native!("moduleCustomSections", 2, |rt, st, args| {
        let (m, _) = module!(rt, st, args);
        let name = super::text(rt, args, 1);
        let mut items = Vec::new();
        for (_, bytes) in m.custom.iter().filter(|c| c.0 == name) {
            let view = rt.new_uint8_array(bytes.clone())?;
            items.push(rt.get(&view, "buffer").map_err(|e| e.value)?);
        }
        Ok(rt.new_array(items))
    });
    // Instantiate module (number, imports object): its exports as
    // [name, kind, address] each, kind as in the binary format.
    native!("instantiate", 2, |rt, st, args| {
        let (m, bindings) = module!(rt, st, args);
        let compiled = CompiledModule { module: m.clone(), bindings };
        let externs = resolve_imports(rt, &st, &compiled, &arg(args, 1))?;
        let prev = st.wasm.suspendable.replace(false);
        let inst_res = run(rt, &st, |store, host| store.instantiate(&m, &externs, host));
        st.wasm.suspendable.set(prev);
        let instance = match inst_res {
            Ok(i) => i,
            Err(InstantiateError::Link(why)) => return Err(error(rt, &st, LINK_ERROR, &format!("WebAssembly.Instance(): {why}"))),
            Err(InstantiateError::Trap(t)) => return Err(trap_value(rt, &st, t)),
        };
        let exports: Vec<(String, Extern)> = st.wasm.store.borrow().exports(instance).to_vec();
        let items = exports
            .iter()
            .map(|(name, ext)| {
                let (kind, a) = match *ext {
                    Extern::Func(a) => (0, a),
                    Extern::Table(a) => (1, a),
                    Extern::Memory(a) => (2, a),
                    Extern::Global(a) => (3, a),
                    Extern::Tag(a) => (4, a),
                };
                rt.new_array(vec![Value::str(name), Value::Number(f64::from(kind)), Value::Number(f64::from(a))])
            })
            .collect();
        Ok(rt.new_array(items))
    });
    native!("func", 1, |rt, st, args| {
        let a = addr(args, 0);
        if a >= st.wasm.store.borrow().func_count() {
            return Err(rt.throw_type_error("not a WebAssembly function"));
        }
        Ok(func_object(rt, &st, a))
    });

    // Memories: (initial, maximum or -1) in pages.
    native!("memoryNew", 4, |rt, st, args| {
        let max = args.get(1).and_then(Value::as_number).filter(|n| *n >= 0.0).map(|n| n as u32);
        let mut limits = Limits::new(addr(args, 0), max);
        limits.idx64 = rt.to_bool(&arg(args, 2));
        limits.shared = rt.to_bool(&arg(args, 3));
        let made = st.wasm.store.borrow_mut().new_memory(limits);
        match made {
            Ok(m) => Ok(Value::Number(f64::from(m))),
            Err(why) => Err(rt.throw_range_error(&format!("WebAssembly.Memory(): {why}"))),
        }
    });
    native!("memoryBuffer", 1, |rt, st, args| {
        let memory = addr(args, 0);
        let shared = st.wasm.store.borrow().memory_shared(memory);
        if let Some(block) = shared {
            let len = block.len();
            if let Some(b) = st.wasm.shared_buffers.borrow().get(&memory) {
                if b.resizable || b.len == len {
                    return Ok(rt.rooted(b.root));
                }
            }
            let object = rt.new_shared_array_buffer(block, Some(len));
            rt.set_host_data(&object, Rc::new(WasmBufferBrand { memory, resizable: false, shared: true }));
            let fresh = Buffer { root: rt.root(object.clone()), len, resizable: false };
            if let Some(old) = st.wasm.shared_buffers.borrow_mut().insert(memory, fresh) {
                rt.unroot(old.root);
            }
            return Ok(object);
        }
        if let Some(b) = st.wasm.buffers.borrow().get(&memory) {
            return Ok(rt.rooted(b.root));
        }
        let bytes = std::mem::take(st.wasm.store.borrow_mut().memory_mut(memory));
        let len = bytes.len();
        let object = rt.new_host_array_buffer(bytes);
        rt.set_host_data(&object, Rc::new(WasmBufferBrand { memory, resizable: false, shared: false }));
        st.wasm.buffers.borrow_mut().insert(memory, Buffer { root: rt.root(object.clone()), len, resizable: false });
        Ok(object)
    });
    native!("memoryToFixedLengthBuffer", 1, |rt, st, args| {
        let memory = memory_addr_from_this(rt, &arg(args, 0))?;
        memory_to_fixed_length_buffer(rt, &st, memory)
    });
    native!("memoryToResizableBuffer", 1, |rt, st, args| {
        let memory = memory_addr_from_this(rt, &arg(args, 0))?;
        memory_to_resizable_buffer(rt, &st, memory)
    });
    native!("abResize", 2, |rt, st, args| {
        let this = arg(args, 0);
        let new_len_val = arg(args, 1);
        let orig = rt.rooted(st.wasm.orig_ab_resize.get().expect("ArrayBuffer.prototype.resize"));
        let Some(brand) = rt.host_data::<WasmBufferBrand>(&this) else {
            return rt.call_value(&orig, &this, &[new_len_val]);
        };
        if brand.shared || !brand.resizable {
            return rt.call_value(&orig, &this, &[new_len_val]);
        }
        let new_len = to_index(rt, &new_len_val)?;
        if rt.get(&this, "detached").map_err(|e| e.value).is_ok_and(|v| rt.to_bool(&v)) {
            return Err(rt.throw_type_error("Cannot perform resize on a detached ArrayBuffer"));
        }
        let cur_len = rt.get(&this, "byteLength").map_err(|e| e.value)?.as_number().unwrap_or(0.0) as usize;
        let max_len = rt.get(&this, "maxByteLength").map_err(|e| e.value)?.as_number().unwrap_or(0.0) as usize;
        if new_len < cur_len {
            return Err(rt.throw_range_error("WebAssembly.Memory buffer cannot shrink"));
        }
        if new_len > max_len {
            return Err(rt.throw_range_error("new length exceeds maxByteLength"));
        }
        if new_len % PAGE != 0 {
            return Err(rt.throw_range_error("WebAssembly.Memory buffer can only grow by multiples of 65536 bytes"));
        }
        let r = rt.call_value(&orig, &this, &[Value::Number(new_len as f64)])?;
        if let Some(buf) = st.wasm.buffers.borrow_mut().get_mut(&brand.memory) {
            buf.len = new_len;
        }
        Ok(r)
    });
    native!("abTransfer", 3, |rt, st, args| {
        let this = arg(args, 0);
        if rt.host_data::<WasmBufferBrand>(&this).is_some() {
            return Err(rt.throw_type_error("Cannot transfer a WebAssembly.Memory ArrayBuffer"));
        }
        let orig = rt.rooted(st.wasm.orig_ab_transfer.get().expect("ArrayBuffer.prototype.transfer"));
        if rt.to_bool(&arg(args, 2)) {
            rt.call_value(&orig, &this, &[arg(args, 1)])
        } else {
            rt.call_value(&orig, &this, &[])
        }
    });
    native!("abTransferFixed", 3, |rt, st, args| {
        let this = arg(args, 0);
        if rt.host_data::<WasmBufferBrand>(&this).is_some() {
            return Err(rt.throw_type_error("Cannot transfer a WebAssembly.Memory ArrayBuffer"));
        }
        let orig = rt.rooted(st.wasm.orig_ab_transfer_fixed.get().expect("ArrayBuffer.prototype.transferToFixedLength"));
        if rt.to_bool(&arg(args, 2)) {
            rt.call_value(&orig, &this, &[arg(args, 1)])
        } else {
            rt.call_value(&orig, &this, &[])
        }
    });
    native!("sabGrow", 2, |rt, st, args| {
        let this = arg(args, 0);
        let new_len_val = arg(args, 1);
        let orig = rt.rooted(st.wasm.orig_sab_grow.get().expect("SharedArrayBuffer.prototype.grow"));
        let Some(brand) = rt.host_data::<WasmBufferBrand>(&this) else {
            return rt.call_value(&orig, &this, &[new_len_val]);
        };
        if !brand.shared || !brand.resizable {
            return rt.call_value(&orig, &this, &[new_len_val]);
        }
        let new_len = to_index(rt, &new_len_val)?;
        let cur_len = rt.get(&this, "byteLength").map_err(|e| e.value)?.as_number().unwrap_or(0.0) as usize;
        let max_len = rt.get(&this, "maxByteLength").map_err(|e| e.value)?.as_number().unwrap_or(0.0) as usize;
        if new_len < cur_len {
            return Err(rt.throw_range_error("SharedArrayBuffer.prototype.grow: cannot shrink"));
        }
        if new_len > max_len {
            return Err(rt.throw_range_error("SharedArrayBuffer.prototype.grow: new length exceeds maxByteLength"));
        }
        if new_len % PAGE != 0 {
            return Err(rt.throw_range_error("WebAssembly.Memory buffer can only grow by multiples of 65536 bytes"));
        }
        rt.call_value(&orig, &this, &[Value::Number(new_len as f64)])
    });
    native!("memoryGrow", 2, |rt, st, args| {
        let memory = addr(args, 0);
        let delta = args.get(1).and_then(Value::as_number).map_or(u64::MAX, |n| n as u64);
        if st.wasm.store.borrow().memory_shared(memory).is_some() {
            // In place; a fixed-length buffer gets a new SharedArrayBuffer on next `.buffer`,
            // while a growable buffer tracks the new length in place.
            let old = st.wasm.store.borrow_mut().memory_grow(memory, delta);
            return match old {
                Some(old) => Ok(Value::Number(f64::from(old))),
                None => Err(rt.throw_range_error("WebAssembly.Memory.grow(): the memory cannot grow that much")),
            };
        }
        let pages = (memory_len(&st, memory) / PAGE) as u64;
        if !st.wasm.store.borrow().memory_may_grow(memory, pages, delta) {
            return Err(rt.throw_range_error("WebAssembly.Memory.grow(): the memory cannot grow that much"));
        }
        let is_resizable = st.wasm.buffers.borrow().get(&memory).is_some_and(|b| b.resizable);
        if is_resizable {
            // Grow resizable buffer in place without detaching.
            let root = st.wasm.buffers.borrow().get(&memory).expect("checked").root;
            let obj = rt.rooted(root);
            let mut bytes = Vec::new();
            rt.swap_array_buffer_bytes(&obj, &mut bytes);
            *st.wasm.store.borrow_mut().memory_mut(memory) = bytes;
            let old = st.wasm.store.borrow_mut().memory_grow(memory, delta);
            let mut grown = std::mem::take(st.wasm.store.borrow_mut().memory_mut(memory));
            let new_len = grown.len();
            rt.swap_array_buffer_bytes(&obj, &mut grown);
            if let Some(b) = st.wasm.buffers.borrow_mut().get_mut(&memory) {
                b.len = new_len;
            }
            return match old {
                Some(old) => Ok(Value::Number(f64::from(old))),
                None => Err(rt.throw_range_error("WebAssembly.Memory.grow(): the memory cannot grow that much")),
            };
        }
        reclaim(rt, &st, memory);
        let old = st.wasm.store.borrow_mut().memory_grow(memory, delta);
        match old {
            Some(old) => Ok(Value::Number(f64::from(old))),
            None => Err(rt.throw_range_error("WebAssembly.Memory.grow(): the memory cannot grow that much")),
        }
    });
    // [minimum, maximum or -1, 64-bit?] of a memory, and of a table with
    // its element type name; [value type name, mutable] of a global.
    native!("memoryType", 1, |rt, st, args| {
        let l = st.wasm.store.borrow().memory_type(addr(args, 0));
        let mut items = limits_items(l);
        items.push(Value::Bool(l.shared));
        Ok(rt.new_array(items))
    });
    // memoryFromShared(sab, maximum or -1, 64-bit?): the address of a
    // memory over the block of a shared memory another agent posted (the
    // `buffer` it sent along); -1 when `sab` is no SharedArrayBuffer.
    native!("memoryFromShared", 3, |rt, st, args| {
        let Some((block, _)) = rt.shared_array_buffer_memory(&arg(args, 0)) else { return Ok(Value::Number(-1.0)) };
        let max = args.get(1).and_then(Value::as_number).filter(|n| *n >= 0.0).map(|n| n as u32);
        let mut limits = Limits::new(0, max);
        limits.idx64 = rt.to_bool(&arg(args, 2));
        let m = st.wasm.store.borrow_mut().adopt_shared_memory(block, limits);
        Ok(Value::Number(f64::from(m)))
    });
    // moduleSource(id): a copy of the bytes a module was compiled from.
    native!("moduleSource", 1, |rt, st, args| {
        let id = addr(args, 0) as usize;
        let bytes = st.wasm.sources.borrow().get(id).map(|b| b.to_vec());
        match bytes {
            Some(b) => rt.new_uint8_array(b),
            None => Ok(Value::Undefined),
        }
    });
    native!("tableType", 1, |rt, st, args| {
        let (t, len) = {
            let store = st.wasm.store.borrow();
            (store.table_type(addr(args, 0)), store.table_len(addr(args, 0)))
        };
        let mut items = limits_items(Limits { min: len, ..t.limits });
        items.push(Value::str(t.elem.name()));
        Ok(rt.new_array(items))
    });
    native!("globalType", 1, |rt, st, args| {
        let t = st.wasm.store.borrow().global_type(addr(args, 0));
        Ok(rt.new_array(vec![Value::str(t.ty.name()), Value::Bool(t.mutable)]))
    });
    native!("memoryPages", 1, |_rt, st, args| Ok(Value::Number((memory_len(&st, addr(args, 0)) / PAGE) as f64)));

    // Tables: (element type name, initial, maximum or -1, value, was a
    // value given?).
    native!("tableNew", 6, |rt, st, args| {
        let Some(elem) = val_type(&super::text(rt, args, 0)).filter(|t| t.is_ref()) else {
            return Err(rt.throw_type_error("WebAssembly.Table(): the element type must be 'anyfunc' or 'externref'"));
        };
        let max = args.get(2).and_then(Value::as_number).filter(|n| *n >= 0.0).map(|n| n as u32);
        let init = ref_arg(rt, &st, args, 3, elem)?;
        let mut limits = Limits::new(addr(args, 1), max);
        limits.idx64 = rt.to_bool(&arg(args, 5));
        let made = st.wasm.store.borrow_mut().new_table(TableType { elem, limits }, init);
        match made {
            Ok(t) => Ok(Value::Number(f64::from(t))),
            Err(why) => Err(rt.throw_range_error(&format!("WebAssembly.Table(): {why}"))),
        }
    });
    native!("tableLength", 1, |_rt, st, args| Ok(Value::Number(f64::from(st.wasm.store.borrow().table_len(addr(args, 0))))));
    native!("tableGet", 2, |rt, st, args| {
        let table = addr(args, 0);
        let (ty, slot) = {
            let store = st.wasm.store.borrow();
            (store.table_type(table).elem, store.table_get(table, addr(args, 1)))
        };
        match slot {
            Some(slot) => Ok(from_slot(rt, &st, slot, ty)),
            None => Err(rt.throw_range_error("WebAssembly.Table.get(): the index is out of bounds")),
        }
    });
    native!("tableSet", 4, |rt, st, args| {
        let table = addr(args, 0);
        let ty = st.wasm.store.borrow().table_type(table).elem;
        let slot = ref_arg(rt, &st, args, 2, ty)?;
        if !st.wasm.store.borrow_mut().table_set(table, addr(args, 1), slot) {
            return Err(rt.throw_range_error("WebAssembly.Table.set(): the index is out of bounds"));
        }
        Ok(Value::Undefined)
    });
    native!("tableGrow", 4, |rt, st, args| {
        let table = addr(args, 0);
        let ty = st.wasm.store.borrow().table_type(table).elem;
        let slot = ref_arg(rt, &st, args, 2, ty)?;
        let delta = args.get(1).and_then(Value::as_number).map_or(u64::MAX, |n| n as u64);
        let old = st.wasm.store.borrow_mut().table_grow(table, delta, slot);
        match old {
            Some(old) => Ok(Value::Number(f64::from(old))),
            None => Err(rt.throw_range_error("WebAssembly.Table.grow(): the table cannot grow that much")),
        }
    });

    // Globals: (type name, mutable, value).
    native!("globalNew", 3, |rt, st, args| {
        let Some(ty) = val_type(&super::text(rt, args, 0)) else {
            return Err(rt.throw_type_error("WebAssembly.Global(): the value type must be 'i32', 'i64', 'f32', 'f64', 'anyfunc' or 'externref'"));
        };
        let mutable = rt.to_bool(&arg(args, 1));
        let slot = to_slot(rt, &st, &arg(args, 2), ty)?;
        Ok(Value::Number(f64::from(st.wasm.store.borrow_mut().new_global(GlobalType { ty, mutable }, slot))))
    });
    native!("globalGet", 1, |rt, st, args| {
        let (ty, slot) = {
            let store = st.wasm.store.borrow();
            (store.global_type(addr(args, 0)).ty, store.global_get(addr(args, 0)))
        };
        Ok(from_slot(rt, &st, slot, ty))
    });
    native!("globalSet", 2, |rt, st, args| {
        let ty = st.wasm.store.borrow().global_type(addr(args, 0));
        if !ty.mutable {
            return Err(rt.throw_type_error("WebAssembly.Global: the global is immutable"));
        }
        let slot = to_slot(rt, &st, &arg(args, 1), ty.ty)?;
        st.wasm.store.borrow_mut().global_set(addr(args, 0), slot);
        Ok(Value::Undefined)
    });

    // Tags and exceptions.
    native!("jsTag", 0, |_rt, st, _args| Ok(Value::Number(f64::from(st.wasm.js_tag.get()))));
    native!("setExceptionMaker", 1, |rt, st, args| {
        st.wasm.make_exception.set(Some(rt.root(arg(args, 0))));
        // Queue a microtask that runs right after `prelude.js` finishes (during
        // `run_cached("prelude.js") -> run_jobs()`), installing Resizable Buffers,
        // JS String Builtins, and JSPI onto `globalThis.WebAssembly`.
        if let Some(bridge_root) = st.wasm.bridge.take() {
            let bridge = rt.unroot(bridge_root);
            if let Ok(patch_fn) = rt.eval(WASM_PATCH_JS, "slopbrowse:wasm") {
                if let Ok(resolved) = promise_resolve(rt, &st, Value::Undefined) {
                    if let Ok(then_fn) = rt.get(&resolved, "then") {
                        let global = rt.global();
                        let b_root = rt.root(bridge);
                        let p_root = rt.root(patch_fn);
                        let g_root = rt.root(global);
                        let cb = rt.new_function("", 0, move |rt, _this, _args| {
                            let pf = rt.unroot(p_root);
                            let g = rt.unroot(g_root);
                            let b = rt.unroot(b_root);
                            let _ = rt.call_value(&pf, &Value::Undefined, &[g, b]);
                            Ok(Value::Undefined)
                        });
                        let _ = rt.call_value(&then_fn, &resolved, &[cb]);
                    }
                }
            }
        }
        Ok(Value::Undefined)
    });
    // A tag of these parameter type names.
    native!("tagNew", 1, |rt, st, args| {
        let names = rt.iterate(&arg(args, 0)).map_err(|e| e.value)?;
        let mut params = Vec::with_capacity(names.len());
        for n in &names {
            let name = rt.to_string(n);
            match val_type(&name) {
                Some(t) => params.push(t),
                None => return Err(rt.throw_type_error(&format!("WebAssembly.Tag(): '{name}' is not a value type"))),
            }
        }
        Ok(Value::Number(f64::from(st.wasm.store.borrow_mut().new_tag(FuncType { params, results: Vec::new() }))))
    });
    native!("tagType", 1, |rt, st, args| {
        let a = addr(args, 0);
        if a >= st.wasm.store.borrow().tag_count() {
            return Err(rt.throw_type_error("not a WebAssembly.Tag"));
        }
        let ty = st.wasm.store.borrow().tag_type(a);
        Ok(type_names(rt, &ty.params))
    });
    // A new exception (object, tag, payload array): brands the object.
    native!("exnNew", 3, |rt, st, args| {
        let tag = addr(args, 1);
        if tag >= st.wasm.store.borrow().tag_count() {
            return Err(rt.throw_type_error("not a WebAssembly.Tag"));
        }
        if tag == st.wasm.js_tag.get() {
            return Err(rt.throw_type_error("WebAssembly.Exception(): the JS tag cannot be used to make an exception"));
        }
        let ty = st.wasm.store.borrow().tag_type(tag);
        let values = rt.iterate(&arg(args, 2)).map_err(|e| e.value)?;
        if values.len() != ty.params.len() {
            return Err(rt.throw_type_error(&format!("WebAssembly.Exception(): the tag takes {} values, {} given", ty.params.len(), values.len())));
        }
        let mut slots = Vec::new();
        for (v, &t) in values.iter().zip(&ty.params) {
            slots.push(to_slot(rt, &st, v, t)?);
        }
        let e = st.wasm.store.borrow_mut().new_exn(tag, slots);
        brand_exception(rt, &st, &arg(args, 0), e);
        Ok(Value::Undefined)
    });
    native!("exnTag", 1, |rt, st, args| {
        let e = exn_arg(rt, args, 0)?;
        Ok(Value::Number(f64::from(st.wasm.store.borrow().exn_tag(e))))
    });
    native!("exnArg", 2, |rt, st, args| {
        let e = exn_arg(rt, args, 0)?;
        let i = addr(args, 1) as usize;
        let (ty, slot) = {
            let store = st.wasm.store.borrow();
            let ty = store.tag_type(store.exn_tag(e));
            let at: u32 = ty.params.iter().take(i).map(|t| t.slots()).sum();
            (ty.params.get(i).copied(), store.exn_values(e).get(at as usize).copied())
        };
        match (ty, slot) {
            (Some(ValType::V128 | ValType::ExnRef | ValType::GcRef(0x74) | ValType::Ref { heap: HeapType::Exn | HeapType::NoExn, .. }), _) => {
                Err(rt.throw_type_error("WebAssembly.Exception.getArg(): the value has no JavaScript value"))
            }
            (Some(t), Some(slot)) => Ok(from_slot(rt, &st, slot, t)),
            _ => Err(rt.throw_range_error("WebAssembly.Exception.getArg(): the index is out of bounds")),
        }
    });
}
