//! Error and the NativeError constructors (ECMA-262 §20.5).

use super::R;
use crate::heap::*;
use crate::interner::atoms;
use crate::interp::{ErrKind, Runtime};
use crate::ops::arg;
use crate::value::{JsStr, PropKey, Value};

const KINDS: [ErrKind; 8] = [ErrKind::Error, ErrKind::Type, ErrKind::Range, ErrKind::Syntax, ErrKind::Reference, ErrKind::Eval, ErrKind::Uri, ErrKind::Aggregate];

pub(crate) fn init(rt: &mut Runtime) {
    let op = rt.intr.object_proto;
    let base_proto = rt.heap.alloc(Object::new(Some(op), Kind::Ordinary));
    let mut base_ctor = None;
    for kind in KINDS {
        let name = Runtime::err_name(kind);
        let proto = if kind == ErrKind::Error { base_proto } else { rt.heap.alloc(Object::new(Some(base_proto), Kind::Ordinary)) };
        rt.intr.error_protos[kind as usize] = proto;
        let arity = if kind == ErrKind::Aggregate { 2 } else { 1 };
        let ctor = rt.make_ctor(name, arity, error_ctor, proto);
        if let Kind::Native(n) = &mut rt.heap.get_mut(ctor).kind {
            n.slots.push(Value::Number(kind as u32 as f64));
        }
        match base_ctor {
            None => {
                base_ctor = Some(ctor);
                rt.intr.error_ctor = ctor;
            }
            Some(b) => rt.heap.set_proto(ctor, Some(b)),
        }
        rt.def_val(proto, "name", Value::str(name), WC);
        rt.def_val(proto, "message", Value::str(""), WC);
        rt.def_global(name, Value::Object(ctor));
    }
    rt.def_fn(base_proto, "toString", 0, to_string);
    rt.def_accessor(base_proto, "stack", get_stack, set_stack);
    if let Some(b) = base_ctor {
        rt.def_fn(b, "captureStackTrace", 1, capture_stack_trace);
        rt.def_fn(b, "isError", 1, is_error);
        rt.def_val(b, "stackTraceLimit", Value::Number(10.0), WEC);
    }
}

fn error_ctor(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let kind_idx = match rt.native_slot(0) {
        Value::Number(n) => n as usize,
        _ => 0,
    };
    let kind = KINDS[kind_idx.min(7)];
    let default = rt.intr.error_protos[kind as usize];
    let proto = rt.proto_for_new(default)?;
    let o = rt.alloc(Object::new(Some(proto), Kind::Error(None)));
    let (msg, opts) = if kind == ErrKind::Aggregate { (arg(args, 1), arg(args, 2)) } else { (arg(args, 0), arg(args, 1)) };
    let mut header = Runtime::err_name(kind).to_string();
    if !msg.is_undefined() {
        let m = rt.to_js_string(&msg)?;
        header = format!("{}: {}", header, m);
        rt.raw_set(o, PropKey::Atom(atoms::MESSAGE), Value::String(m), WC);
    }
    if let Value::Object(oo) = &opts {
        if rt.has_property(*oo, PropKey::Atom(atoms::CAUSE))? {
            let c = rt.get_o(*oo, PropKey::Atom(atoms::CAUSE))?;
            rt.raw_set(o, PropKey::Atom(atoms::CAUSE), c, WC);
        }
    }
    if kind == ErrKind::Aggregate {
        let errs = rt.iterate_to_vec(&arg(args, 0))?;
        let a = rt.new_array_from(errs);
        rt.raw_set(o, PropKey::Atom(atoms::ERRORS), Value::Object(a), WC);
    }
    rt.attach_stack(o, &header);
    Ok(Value::Object(o))
}

fn to_string(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let o = match this {
        Value::Object(o) => *o,
        _ => return Err(rt.type_error("Error.prototype.toString requires that 'this' be an Object")),
    };
    let name = rt.get_o(o, PropKey::Atom(atoms::NAME))?;
    let name = if name.is_undefined() { JsStr::new("Error") } else { rt.to_js_string(&name)? };
    let msg = rt.get_o(o, PropKey::Atom(atoms::MESSAGE))?;
    let msg = if msg.is_undefined() { JsStr::empty() } else { rt.to_js_string(&msg)? };
    if name.is_empty() {
        return Ok(Value::String(msg));
    }
    if msg.is_empty() {
        return Ok(Value::String(name));
    }
    Ok(Value::str(&format!("{}: {}", name, msg)))
}

/// get Error.prototype.stack (error stack accessor proposal): the trace
/// recorded in [[ErrorData]], or undefined for objects without that slot.
fn get_stack(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let o = match this {
        Value::Object(o) => *o,
        _ => return Err(rt.type_error("Error.prototype.stack getter called on a non-object")),
    };
    match &rt.heap.get(o).kind {
        Kind::Error(s) => Ok(Value::String(s.clone().unwrap_or_else(JsStr::empty))),
        _ => Ok(Value::Undefined),
    }
}

/// set Error.prototype.stack: SetterThatIgnoresPrototypeProperties with
/// %Error.prototype% as home, for String values only.
fn set_stack(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let o = match this {
        Value::Object(o) => *o,
        _ => return Err(rt.type_error("Error.prototype.stack setter called on a non-object")),
    };
    let v = arg(args, 0);
    if !v.is_string() {
        return Err(rt.type_error("Error.prototype.stack must be set to a string"));
    }
    if o == rt.intr.error_protos[ErrKind::Error as usize] {
        return Err(rt.type_error("Cannot assign to Error.prototype.stack"));
    }
    let key = PropKey::Atom(atoms::STACK);
    if rt.get_own_property(o, key.clone())?.is_none() {
        rt.create_data_property_or_throw(o, key, v)?;
    } else {
        if !rt.set_prop(o, key, v, this)? {
            return Err(rt.type_error("Cannot assign to read only property"));
        }
    }
    Ok(Value::Undefined)
}

/// Error.isError (ES2026): has an [[ErrorData]] slot.
fn is_error(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    Ok(Value::Bool(matches!(arg(args, 0), Value::Object(o) if matches!(rt.heap.get(o).kind, Kind::Error(_)))))
}

/// Error.captureStackTrace(object, constructorOpt) (V8 extension): gives
/// `object` a `stack` of its Error.prototype.toString header plus the current
/// frames below the innermost call of `constructorOpt`.
fn capture_stack_trace(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let o = match arg(args, 0) {
        Value::Object(o) => o,
        _ => return Err(rt.type_error("Error.captureStackTrace: invalid argument")),
    };
    let skip = match arg(args, 1) {
        Value::Object(f) if rt.heap.get(f).is_callable() => Some(f),
        _ => None,
    };
    // Frames are taken before the header, whose getters could run code.
    let trace = rt.stack_trace_from(skip);
    let header = match to_string(rt, &Value::Object(o), &[])? {
        Value::String(s) => s.to_rust_string(),
        _ => "Error".to_string(),
    };
    let stack = if trace.is_empty() { header } else { format!("{}\n{}", header, trace) };
    let d = crate::ops::PropDesc::data(Value::str(&stack), WC);
    if !rt.define_own_property(o, PropKey::Atom(atoms::STACK), &d)? {
        return Err(rt.type_error("Cannot define property stack, object is not extensible"));
    }
    Ok(Value::Undefined)
}
