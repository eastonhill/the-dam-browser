//! Explicit resource management (ES2026): SuppressedError, and the runtime
//! side of `using` / `await using` (AddDisposableResource and
//! DisposeResources). DisposableStack and AsyncDisposableStack are written
//! in JavaScript in prelude.js.
//!
//! The compiler wraps a statement list holding `using` declarations in a
//! hidden try/catch/finally around a DisposeCapability object (see the
//! `Dispose*` ops): the catch records the body's exception, the finally runs
//! the disposal and rethrows whatever error is left.

use super::R;
use crate::heap::*;
use crate::interner::{atoms, sym};
use crate::interp::Runtime;
use crate::ops::arg;
use crate::value::{ObjId, PropKey, Value};

pub(crate) fn init(rt: &mut Runtime) {
    let ep = rt.intr.error_protos[0];
    let proto = rt.heap.alloc(Object::new(Some(ep), Kind::Ordinary));
    rt.intr.suppressed_error_proto = proto;
    let c = rt.make_ctor("SuppressedError", 3, suppressed_ctor, proto);
    let ec = rt.intr.error_ctor;
    rt.heap.set_proto(c, Some(ec));
    rt.def_val(proto, "name", Value::str("SuppressedError"), WC);
    rt.def_val(proto, "message", Value::str(""), WC);
    rt.def_global("SuppressedError", Value::Object(c));
}

/// SuppressedError(error, suppressed, message).
fn suppressed_ctor(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let proto = rt.proto_for_new(rt.intr.suppressed_error_proto)?;
    let o = rt.alloc(Object::new(Some(proto), Kind::Error(None)));
    let msg = arg(args, 2);
    let mut header = "SuppressedError".to_string();
    if !msg.is_undefined() {
        let m = rt.to_js_string(&msg)?;
        header = format!("{}: {}", header, m);
        rt.raw_set(o, PropKey::Atom(atoms::MESSAGE), Value::String(m), WC);
    }
    rt.def_val(o, "error", arg(args, 0), WC);
    rt.def_val(o, "suppressed", arg(args, 1), WC);
    rt.attach_stack(o, &header);
    Ok(Value::Object(o))
}

fn cap_id(cap: &Value) -> Option<ObjId> {
    match cap {
        Value::Object(o) => Some(*o),
        _ => None,
    }
}

impl Runtime {
    fn new_suppressed_error(&mut self, error: Value, suppressed: Value) -> Value {
        let proto = self.intr.suppressed_error_proto;
        let o = self.alloc(Object::new(Some(proto), Kind::Error(None)));
        self.def_val(o, "error", error, WC);
        self.def_val(o, "suppressed", suppressed, WC);
        self.attach_stack(o, "SuppressedError: An error was suppressed during disposal");
        Value::Object(o)
    }

    fn cap_mut(&mut self, cap: ObjId) -> Option<&mut DisposeData> {
        match &mut self.heap.get_mut(cap).kind {
            Kind::DisposeCapability(d) => Some(d),
            _ => None,
        }
    }

    pub(crate) fn new_dispose_capability(&mut self) -> Value {
        Value::Object(self.alloc(Object::new(None, Kind::DisposeCapability(Box::default()))))
    }

    /// AddDisposableResource (with CreateDisposableResource / GetDisposeMethod).
    pub(crate) fn add_disposable(&mut self, cap: &Value, v: Value, is_async: bool) -> Result<(), Value> {
        let cap = match cap_id(cap) {
            Some(c) => c,
            None => return Ok(()),
        };
        let res = if v.is_nullish() {
            if !is_async {
                return Ok(());
            }
            DisposeResource { value: Value::Undefined, method: None, is_async, sync_fallback: false }
        } else {
            if !v.is_object() {
                return Err(self.type_error("using declarations need an object, null or undefined"));
            }
            let mut method = None;
            let mut is_async_method = false;
            if is_async {
                method = self.get_method(&v, PropKey::Sym(sym::ASYNC_DISPOSE))?;
                is_async_method = method.is_some();
            }
            if method.is_none() {
                method = self.get_method(&v, PropKey::Sym(sym::DISPOSE))?;
            }
            let method = match method {
                Some(m) => m,
                None => {
                    let what = if is_async { "Symbol.asyncDispose or Symbol.dispose" } else { "Symbol.dispose" };
                    return Err(self.type_error(&format!("The value of a using declaration has no {} method", what)));
                }
            };
            DisposeResource { value: v, method: Some(method), is_async, sync_fallback: is_async && !is_async_method }
        };
        if let Some(d) = self.cap_mut(cap) {
            d.resources.push(res);
        }
        Ok(())
    }

    /// Records a throw completion: the first stays as is, later ones become
    /// `SuppressedError(new, previous)`.
    pub(crate) fn dispose_record_error(&mut self, cap: &Value, e: Value) {
        let cap = match cap_id(cap) {
            Some(c) => c,
            None => return,
        };
        let prev = self.cap_mut(cap).and_then(|d| d.error.take());
        let err = match prev {
            None => e,
            Some(p) => self.new_suppressed_error(e, p),
        };
        if let Some(d) = self.cap_mut(cap) {
            d.error = Some(err);
        }
    }

    pub(crate) fn dispose_finish(&mut self, cap: &Value) -> Result<(), Value> {
        let err = cap_id(cap).and_then(|c| self.cap_mut(c)).and_then(|d| d.error.take());
        match err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// DisposeResources for a list without `await using`.
    pub(crate) fn dispose_all(&mut self, cap: &Value) -> Result<(), Value> {
        loop {
            let (v, more) = self.dispose_step(cap);
            if !more {
                break;
            }
            // Only an async resource asks for an await; none exist here.
            let _ = v;
        }
        self.dispose_finish(cap)
    }

    /// One step of DisposeResources: calls dispose methods, innermost
    /// resource first, until a value must be awaited (returned with `true`)
    /// or every resource is done (`false`). Errors are recorded, not thrown.
    pub(crate) fn dispose_step(&mut self, cap: &Value) -> (Value, bool) {
        let c = match cap_id(cap) {
            Some(c) => c,
            None => return (Value::Undefined, false),
        };
        loop {
            let d = match self.cap_mut(c) {
                Some(d) => d,
                None => return (Value::Undefined, false),
            };
            let r = match d.resources.pop() {
                Some(r) => r,
                None => {
                    if d.needs_await && !d.has_awaited {
                        d.needs_await = false;
                        return (Value::Undefined, true);
                    }
                    return (Value::Undefined, false);
                }
            };
            if !r.is_async && d.needs_await && !d.has_awaited {
                d.resources.push(r);
                d.needs_await = false;
                return (Value::Undefined, true);
            }
            let m = match &r.method {
                Some(m) => m.clone(),
                None => {
                    d.needs_await = true;
                    continue;
                }
            };
            self.keep(&r.value);
            self.keep(&m);
            match self.call_value(&m, &r.value, &[]) {
                Ok(res) => {
                    if r.is_async {
                        if let Some(d) = self.cap_mut(c) {
                            d.has_awaited = true;
                        }
                        return (if r.sync_fallback { Value::Undefined } else { res }, true);
                    }
                }
                Err(e) => {
                    if self.terminated {
                        return (Value::Undefined, false);
                    }
                    self.dispose_record_error(cap, e);
                }
            }
        }
    }
}
