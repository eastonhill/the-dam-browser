//! The standard library. Each submodule installs one family of built-ins.

pub mod array;
pub mod atomics;
pub mod base64;
pub mod bigint;
pub mod collections;
pub mod date;
pub mod dispose;
pub mod error;
pub mod function;
pub mod global;
pub mod iter;
pub mod iter_helpers;
pub mod json;
pub mod math;
pub mod number;
pub mod object;
pub mod promise;
pub mod proxy;
pub mod reflect;
pub mod regexp;
pub mod string;
pub mod symbol;
pub mod typed;

use crate::heap::*;
use crate::interner::atoms;
use crate::interp::Runtime;
use crate::value::{ObjId, PropKey, Symbol, Value};

pub(crate) type R = Result<Value, Value>;

/// Built-ins written in JavaScript (see prelude.js).
pub(crate) const PRELUDE: &str = include_str!("prelude.js");

thread_local! {
    /// Thread-local cache of immutable `JsStr`s for built-in function/getter/tag names so
    /// repeated `Runtime::new()` calls share them with a single `Rc` clone and zero heap allocs.
    static CACHED_BUILTIN_STRS: std::cell::RefCell<crate::fxhash::FxHashMap<Box<str>, crate::value::JsStr>> =
        std::cell::RefCell::new(crate::fxhash::FxHashMap::default());
    /// Thread-local cache mapping built-in property name `&str` -> `(PropKey, JsStr)` when
    /// `Interner` is seeded from `INIT_INTERNER` (avoids UTF-16 conversion, `parse_index`, and
    /// UTF-16 hash lookup on every `def_fn`/`def_val`/`def_getter` during `Runtime::new()`).
    static BUILTIN_KEY_CACHE: std::cell::RefCell<crate::fxhash::FxHashMap<Box<str>, (PropKey, crate::value::JsStr)>> =
        std::cell::RefCell::new(crate::fxhash::FxHashMap::default());
    /// Shared non-plain `[length, name]` shape for newly created native/JS functions across realms
    /// (`all_writable_data == false`, avoiding ~700 `non_plain()` calls per `Runtime::new()`).
    static FN_SHAPE: std::rc::Rc<Shape> = Shape::of(&[PropKey::Atom(atoms::LENGTH), PropKey::Atom(atoms::NAME)]).non_plain();
}

#[inline]
pub(crate) fn shared_fn_shape() -> std::rc::Rc<Shape> {
    FN_SHAPE.with(std::rc::Rc::clone)
}

#[inline]
pub(crate) fn cached_builtin_str(s: &str) -> Value {
    CACHED_BUILTIN_STRS.with(|cache| {
        let mut map = cache.borrow_mut();
        if let Some(js) = map.get(s) {
            return Value::String(js.clone());
        }
        let js = crate::value::JsStr::new(s);
        map.insert(Box::from(s), js.clone());
        Value::String(js)
    })
}

#[inline]
fn cached_prefixed_str(prefix: &str, name: &str) -> Value {
    let total = prefix.len() + name.len();
    if total <= 64 {
        let mut buf = [0u8; 64];
        buf[..prefix.len()].copy_from_slice(prefix.as_bytes());
        buf[prefix.len()..total].copy_from_slice(name.as_bytes());
        // SAFETY: `prefix` and `name` are both valid UTF-8 `&str`s.
        let s = unsafe { std::str::from_utf8_unchecked(&buf[..total]) };
        return cached_builtin_str(s);
    }
    cached_builtin_str(&format!("{prefix}{name}"))
}

impl Runtime {
    #[inline]
    fn builtin_key_and_str(&mut self, name: &str) -> (PropKey, Value) {
        if self.interner.uses_init_snapshot() {
            if let Some((k, js)) = BUILTIN_KEY_CACHE.with(|c| c.borrow().get(name).map(|(k, s)| (*k, s.clone()))) {
                return (k, Value::String(js));
            }
            let k = self.key(name);
            let js = match k {
                PropKey::Atom(a) => self.interner.get(a).clone(),
                _ => crate::value::JsStr::new(name),
            };
            if self.interner.is_base_key(k) {
                BUILTIN_KEY_CACHE.with(|c| {
                    c.borrow_mut().insert(Box::from(name), (k, js.clone()));
                });
            }
            return (k, Value::String(js));
        }
        let k = self.key(name);
        let name_val = match k {
            PropKey::Atom(a) => Value::String(self.interner.get(a).clone()),
            _ => Value::str(name),
        };
        (k, name_val)
    }
    #[inline]
    fn builtin_key(&mut self, name: &str) -> PropKey {
        if self.interner.uses_init_snapshot() {
            if let Some(k) = BUILTIN_KEY_CACHE.with(|c| c.borrow().get(name).map(|(k, _)| *k)) {
                return k;
            }
            let k = self.key(name);
            if self.interner.is_base_key(k) {
                let js = match k {
                    PropKey::Atom(a) => self.interner.get(a).clone(),
                    _ => crate::value::JsStr::new(name),
                };
                BUILTIN_KEY_CACHE.with(|c| {
                    c.borrow_mut().insert(Box::from(name), (k, js));
                });
            }
            return k;
        }
        self.key(name)
    }
    pub(crate) fn new_native_full_val(&mut self, name: Value, arity: u32, f: NativeFn, ctor: Ctor, slots: Vec<Value>) -> ObjId {
        let p = self.intr.function_proto;
        let shape = self.fn_shape.get_or_insert_with(shared_fn_shape).clone();
        let o = self.heap.alloc_native_shaped2(
            p,
            Native { f, ctor, slots, special: 0, realm: self.realm },
            shape,
            Prop::data(Value::Number(arity as f64), C),
            Prop::data(name, C),
        );
        if self.gc_enabled {
            self.temp_roots.push(o);
        }
        o
    }
    pub(crate) fn new_native_full(&mut self, name: &str, arity: u32, f: NativeFn, ctor: Ctor, slots: Vec<Value>) -> ObjId {
        self.new_native_full_val(cached_builtin_str(name), arity, f, ctor, slots)
    }
    pub(crate) fn new_native(&mut self, name: &str, arity: u32, f: NativeFnPtr) -> ObjId {
        self.new_native_full_val(cached_builtin_str(name), arity, NativeFn::Ptr(f), Ctor::None, Vec::new())
    }
    /// Native function with captured values (see `native_slot`).
    pub(crate) fn new_native_with(&mut self, name: &str, arity: u32, f: NativeFnPtr, slots: Vec<Value>) -> ObjId {
        self.new_native_full(name, arity, NativeFn::Ptr(f), Ctor::None, slots)
    }
    /// V8's error for a `this` of the wrong type in a `Class.prototype`
    /// method: "Number.prototype.toString requires that 'this' be a Number".
    pub(crate) fn this_type_error(&mut self, class: &str) -> Value {
        let name = match self.heap.get(self.cur_native).props.get(PropKey::Atom(crate::interner::atoms::NAME)) {
            Some(crate::heap::Prop { slot: crate::heap::Slot::Data(Value::String(s)), .. }) => s.to_rust_string(),
            _ => String::new(),
        };
        let method = if name.is_empty() { format!("{class}.prototype method") } else { format!("{class}.prototype.{name}") };
        self.type_error(&format!("{method} requires that 'this' be a {class}"))
    }
    /// Captured value `i` of the native function currently executing.
    pub(crate) fn native_slot(&self, i: usize) -> Value {
        match &self.heap.get(self.cur_native).kind {
            Kind::Native(n) => n.slots.get(i).cloned().unwrap_or(Value::Undefined),
            _ => Value::Undefined,
        }
    }
    pub(crate) fn set_native_slot(&mut self, i: usize, v: Value) {
        let f = self.cur_native;
        if let Kind::Native(n) = &mut self.heap.get_mut(f).kind {
            if let Some(s) = n.slots.get_mut(i) {
                *s = v;
            }
        }
    }
    pub(crate) fn def_fn(&mut self, obj: ObjId, name: &str, arity: u32, f: NativeFnPtr) -> ObjId {
        let (k, name_val) = self.builtin_key_and_str(name);
        let fo = self.new_native_full_val(name_val, arity, NativeFn::Ptr(f), Ctor::None, Vec::new());
        self.raw_set(obj, k, Value::Object(fo), WC);
        fo
    }
    pub(crate) fn def_fn_sym(&mut self, obj: ObjId, s: Symbol, name: &str, arity: u32, f: NativeFnPtr) -> ObjId {
        let fo = self.new_native(name, arity, f);
        self.raw_set(obj, PropKey::Sym(s), Value::Object(fo), WC);
        fo
    }
    pub(crate) fn def_getter(&mut self, obj: ObjId, name: &str, f: NativeFnPtr) {
        let fo = self.new_native_full_val(cached_prefixed_str("get ", name), 0, NativeFn::Ptr(f), Ctor::None, Vec::new());
        let k = self.builtin_key(name);
        self.heap.get_mut(obj).props.insert(k, Prop { slot: Slot::Accessor { get: Some(fo), set: None }, flags: C });
        self.heap.maybe_bump_proto_epoch(obj);
    }
    pub(crate) fn def_getter_sym(&mut self, obj: ObjId, s: Symbol, name: &str, f: NativeFnPtr) {
        let fo = self.new_native_full_val(cached_prefixed_str("get ", name), 0, NativeFn::Ptr(f), Ctor::None, Vec::new());
        self.heap.get_mut(obj).props.insert(PropKey::Sym(s), Prop { slot: Slot::Accessor { get: Some(fo), set: None }, flags: C });
        self.heap.maybe_bump_proto_epoch(obj);
    }
    pub(crate) fn def_accessor(&mut self, obj: ObjId, name: &str, g: NativeFnPtr, s: NativeFnPtr) {
        let go = self.new_native_full_val(cached_prefixed_str("get ", name), 0, NativeFn::Ptr(g), Ctor::None, Vec::new());
        let so = self.new_native_full_val(cached_prefixed_str("set ", name), 1, NativeFn::Ptr(s), Ctor::None, Vec::new());
        let k = self.builtin_key(name);
        self.heap.get_mut(obj).props.insert(k, Prop { slot: Slot::Accessor { get: Some(go), set: Some(so) }, flags: C });
        self.heap.maybe_bump_proto_epoch(obj);
    }
    pub(crate) fn def_val(&mut self, obj: ObjId, name: &str, v: Value, flags: u8) {
        let k = self.builtin_key(name);
        self.raw_set(obj, k, v, flags);
    }
    /// Built-in constructor wired to `proto` (`prototype`/`constructor` links).
    pub(crate) fn make_ctor(&mut self, name: &str, arity: u32, f: NativeFnPtr, proto: ObjId) -> ObjId {
        let c = self.new_native_full(name, arity, NativeFn::Ptr(f), Ctor::Builtin, Vec::new());
        self.raw_set(c, PropKey::Atom(atoms::PROTOTYPE), Value::Object(proto), 0);
        self.raw_set(proto, PropKey::Atom(atoms::CONSTRUCTOR), Value::Object(c), WC);
        c
    }
    pub(crate) fn def_global(&mut self, name: &str, v: Value) {
        let g = self.global;
        self.def_val(g, name, v, WC);
    }
    pub(crate) fn def_tag(&mut self, obj: ObjId, tag: &str) {
        self.raw_set(obj, PropKey::Sym(crate::interner::sym::TO_STRING_TAG), cached_builtin_str(tag), C);
    }
}

pub(crate) fn init(rt: &mut Runtime) {
    // The two roots of everything first.
    rt.intr.object_proto = rt.heap.alloc(Object::new(None, Kind::Ordinary));
    let op = rt.intr.object_proto;
    rt.intr.function_proto = rt.heap.alloc(Object::new(
        Some(op),
        Kind::Native(Box::new(Native { f: NativeFn::Ptr(function::proto_call), ctor: Ctor::None, slots: Vec::new(), special: 0, realm: rt.realm })),
    ));
    let fp = rt.intr.function_proto;
    rt.raw_set(fp, PropKey::Atom(atoms::LENGTH), Value::Number(0.0), C);
    rt.raw_set(fp, PropKey::Atom(atoms::NAME), cached_builtin_str(""), C);
    rt.global = rt.heap.alloc(Object::new(Some(op), Kind::Ordinary));
    let g = rt.global;
    rt.heap.get_mut(g).props.init_dict(80);
    rt.def_val(g, "globalThis", Value::Object(g), WC);

    object::init(rt);
    function::init(rt);
    error::init(rt);
    dispose::init(rt);
    symbol::init(rt);
    iter::init(rt);
    iter_helpers::init(rt);
    array::init(rt);
    string::init(rt);
    number::init(rt);
    bigint::init(rt);
    math::init(rt);
    json::init(rt);
    promise::init(rt);
    regexp::init(rt);
    date::init(rt);
    collections::init(rt);
    reflect::init(rt);
    proxy::init(rt);
    typed::init(rt);
    atomics::init(rt);
    global::init(rt);
}
