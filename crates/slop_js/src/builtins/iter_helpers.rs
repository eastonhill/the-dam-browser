//! The `Iterator` global and iterator helpers (ECMA-262 2025 §27.1.2-27.1.4):
//! `Iterator.from`, the lazy `map`/`filter`/`take`/`drop`/`flatMap` and the
//! eager `reduce`/`toArray`/`forEach`/`some`/`every`/`find`, plus the
//! stage 3 `chunks`/`windows` (iterator chunking), `includes`, `join` and
//! `[Symbol.dispose]`.

use super::R;
use crate::heap::*;
use crate::interner::{atoms, sym};
use crate::interp::Runtime;
use crate::ops::arg;
use crate::value::{ObjId, PropKey, Value};

pub(crate) fn init(rt: &mut Runtime) {
    let ip = rt.intr.iterator_proto;
    let ctor = rt.make_ctor("Iterator", 0, iterator_ctor, ip);
    rt.def_global("Iterator", Value::Object(ctor));
    rt.def_fn(ctor, "from", 1, iterator_from);

    // `constructor` and @@toStringTag are accessors whose setters ignore the
    // prototype itself (web compatibility, §27.1.4.1 / §27.1.4.14).
    let g = rt.new_native("get constructor", 0, get_constructor);
    let s = rt.new_native("set constructor", 1, set_constructor);
    rt.heap.get_mut(ip).props.insert(PropKey::Atom(atoms::CONSTRUCTOR), Prop { slot: Slot::Accessor { get: Some(g), set: Some(s) }, flags: C });
    let g = rt.new_native("get [Symbol.toStringTag]", 0, get_tag);
    let s = rt.new_native("set [Symbol.toStringTag]", 1, set_tag);
    rt.heap.get_mut(ip).props.insert(PropKey::Sym(sym::TO_STRING_TAG), Prop { slot: Slot::Accessor { get: Some(g), set: Some(s) }, flags: C });
    rt.heap.maybe_bump_proto_epoch(ip);

    rt.def_fn(ip, "map", 1, proto_map);
    rt.def_fn(ip, "filter", 1, proto_filter);
    rt.def_fn(ip, "take", 1, proto_take);
    rt.def_fn(ip, "drop", 1, proto_drop);
    rt.def_fn(ip, "flatMap", 1, proto_flat_map);
    rt.def_fn(ip, "reduce", 1, proto_reduce);
    rt.def_fn(ip, "toArray", 0, proto_to_array);
    rt.def_fn(ip, "forEach", 1, proto_for_each);
    rt.def_fn(ip, "some", 1, proto_some);
    rt.def_fn(ip, "every", 1, proto_every);
    rt.def_fn(ip, "find", 1, proto_find);
    rt.def_fn(ip, "includes", 1, proto_includes);
    rt.def_fn(ip, "join", 1, proto_join);
    rt.def_fn(ip, "chunks", 1, proto_chunks);
    rt.def_fn(ip, "windows", 1, proto_windows);
    rt.def_fn_sym(ip, sym::DISPOSE, "[Symbol.dispose]", 0, proto_dispose);

    let hp = rt.heap.alloc(Object::new(Some(ip), Kind::Ordinary));
    rt.intr.iterator_helper_proto = hp;
    rt.def_fn(hp, "next", 0, helper_next);
    rt.def_fn(hp, "return", 0, helper_return);
    rt.def_tag(hp, "Iterator Helper");

    let wp = rt.heap.alloc(Object::new(Some(ip), Kind::Ordinary));
    rt.intr.wrap_for_valid_iter_proto = wp;
    rt.def_fn(wp, "next", 0, wrap_next);
    rt.def_fn(wp, "return", 0, wrap_return);
}

fn iterator_ctor(rt: &mut Runtime, _this: &Value, _args: &[Value]) -> R {
    let nt = rt.new_target.clone();
    let own = rt.get_str(rt.global, "Iterator").ok();
    if nt.is_undefined() || own.map(|o| Runtime::same_value(&o, &nt)).unwrap_or(false) {
        return Err(rt.type_error("Iterator is an abstract class and cannot be constructed directly"));
    }
    let ip = rt.intr.iterator_proto;
    let proto = rt.proto_for_new(ip)?;
    Ok(Value::Object(rt.new_object_with_proto(Some(proto))))
}

fn get_constructor(rt: &mut Runtime, _this: &Value, _args: &[Value]) -> R {
    rt.get_str(rt.global, "Iterator").or(Ok(Value::Undefined))
}
fn get_tag(_rt: &mut Runtime, _this: &Value, _args: &[Value]) -> R {
    Ok(Value::str("Iterator"))
}

/// SetterThatIgnoresPrototypeProperties (§27.1.4.1.1 note).
fn ignore_proto_setter(rt: &mut Runtime, this: &Value, key: PropKey, v: Value) -> R {
    let o = match this {
        Value::Object(o) => *o,
        _ => return Err(rt.type_error("Iterator.prototype setter called on a non-object")),
    };
    if o == rt.intr.iterator_proto {
        return Err(rt.type_error("Cannot assign to this property of Iterator.prototype"));
    }
    if rt.get_own_property(o, key.clone())?.is_none() {
        rt.create_data_property_or_throw(o, key, v)?;
    } else {
        if !rt.set_prop(o, key, v, this)? {
            return Err(rt.type_error("Cannot assign to read only property"));
        }
    }
    Ok(Value::Undefined)
}
fn set_constructor(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    ignore_proto_setter(rt, this, PropKey::Atom(atoms::CONSTRUCTOR), arg(args, 0))
}
fn set_tag(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    ignore_proto_setter(rt, this, PropKey::Sym(sym::TO_STRING_TAG), arg(args, 0))
}

fn new_record(rt: &mut Runtime, iter: Value, next: Value) -> ObjId {
    rt.alloc(Object::new(None, Kind::IterRecord(Box::new(IterRecord { iter, next, done: false, array: None }))))
}

/// GetIteratorDirect (§7.4.2).
fn iterator_direct(rt: &mut Runtime, o: ObjId) -> Result<ObjId, Value> {
    let next = rt.get_o(o, PropKey::Atom(atoms::NEXT))?;
    Ok(new_record(rt, Value::Object(o), next))
}

/// GetIteratorFlattenable (§7.4.13).
fn iterator_flattenable(rt: &mut Runtime, v: &Value, allow_strings: bool) -> Result<ObjId, Value> {
    if !v.is_object() && !(allow_strings && v.is_string()) {
        return Err(rt.type_error("Value is not an iterator or iterable"));
    }
    let it = match rt.get_method(v, PropKey::Sym(sym::ITERATOR))? {
        None => v.clone(),
        Some(m) => rt.call_value(&m, v, &[])?,
    };
    match it {
        Value::Object(o) => iterator_direct(rt, o),
        _ => Err(rt.type_error("Iterator is not an object")),
    }
}

/// IteratorClose with a throw completion: the original error wins.
fn close_with(rt: &mut Runtime, rec: ObjId, e: Value) -> Value {
    let _ = rt.iter_close(rec);
    e
}

fn this_iter(rt: &mut Runtime, this: &Value) -> Result<ObjId, Value> {
    match this {
        Value::Object(o) => Ok(*o),
        _ => Err(rt.type_error("Iterator helper called on a non-object")),
    }
}

/// Validates a callback argument; on failure the receiver is closed first.
fn callback(rt: &mut Runtime, o: ObjId, f: &Value) -> Result<(), Value> {
    if rt.is_callable(f) {
        return Ok(());
    }
    let e = rt.type_error("Iterator helper argument is not a function");
    let rec = new_record(rt, Value::Object(o), Value::Undefined);
    Err(close_with(rt, rec, e))
}

fn iterator_from(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let rec = iterator_flattenable(rt, &arg(args, 0), true)?;
    let iter = match &rt.heap.get(rec).kind {
        Kind::IterRecord(r) => r.iter.clone(),
        _ => unreachable!(),
    };
    let ctor = rt.get_str(rt.global, "Iterator")?;
    if rt.ordinary_has_instance(&ctor, &iter)? {
        return Ok(iter);
    }
    let p = rt.intr.wrap_for_valid_iter_proto;
    Ok(Value::Object(rt.alloc(Object::new(Some(p), Kind::Iter(Box::new(IterState::Wrap { rec }))))))
}

fn wrapped(rt: &mut Runtime, this: &Value) -> Result<(Value, Value), Value> {
    if let Value::Object(o) = this {
        if let Kind::Iter(st) = &rt.heap.get(*o).kind {
            if let IterState::Wrap { rec } = &**st {
                if let Kind::IterRecord(r) = &rt.heap.get(*rec).kind {
                    return Ok((r.iter.clone(), r.next.clone()));
                }
            }
        }
    }
    Err(rt.type_error("Method called on incompatible receiver"))
}

fn wrap_next(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let (iter, next) = wrapped(rt, this)?;
    rt.call_value(&next, &iter, &[])
}

fn wrap_return(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let (iter, _) = wrapped(rt, this)?;
    match rt.get_method(&iter, PropKey::Atom(atoms::RETURN))? {
        None => Ok(rt.iter_result(Value::Undefined, true)),
        Some(m) => rt.call_value(&m, &iter, &[]),
    }
}

// ---- lazy helpers ----

fn make_helper(rt: &mut Runtime, o: ObjId, kind: HelperKind, f: Value, remaining: f64) -> R {
    let rec = iterator_direct(rt, o)?;
    let p = rt.intr.iterator_helper_proto;
    let st = HelperState { kind, rec, f, counter: 0.0, remaining, inner: None, buf: Vec::new(), running: false, done: false };
    Ok(Value::Object(rt.alloc(Object::new(Some(p), Kind::Iter(Box::new(IterState::Helper(st)))))))
}

fn proto_map(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let o = this_iter(rt, this)?;
    let f = arg(args, 0);
    callback(rt, o, &f)?;
    make_helper(rt, o, HelperKind::Map, f, 0.0)
}
fn proto_filter(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let o = this_iter(rt, this)?;
    let f = arg(args, 0);
    callback(rt, o, &f)?;
    make_helper(rt, o, HelperKind::Filter, f, 0.0)
}
fn proto_flat_map(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let o = this_iter(rt, this)?;
    let f = arg(args, 0);
    callback(rt, o, &f)?;
    make_helper(rt, o, HelperKind::FlatMap, f, 0.0)
}

fn limit(rt: &mut Runtime, o: ObjId, v: &Value) -> Result<f64, Value> {
    let n = match rt.to_num(v) {
        Ok(n) => n,
        Err(e) => {
            let rec = new_record(rt, Value::Object(o), Value::Undefined);
            return Err(close_with(rt, rec, e));
        }
    };
    if n.is_nan() || n.trunc() < 0.0 || (n.is_finite() && n > MAX_SAFE) {
        let e = rt.range_error(&format!("{} must be positive", crate::numconv::num_to_string(n)));
        let rec = new_record(rt, Value::Object(o), Value::Undefined);
        return Err(close_with(rt, rec, e));
    }
    Ok(n.trunc())
}

const MAX_SAFE: f64 = 9007199254740991.0;

/// Throws `e` after closing the receiver `o` (whose `next` was not read yet).
fn close_receiver(rt: &mut Runtime, o: ObjId, e: Value) -> Value {
    let rec = new_record(rt, Value::Object(o), Value::Undefined);
    close_with(rt, rec, e)
}

/// Validates the size argument of `chunks`/`windows`: an integral Number in
/// [1, 2^32 - 1], never coerced.
fn chunk_size(rt: &mut Runtime, o: ObjId, v: &Value, what: &str) -> Result<f64, Value> {
    let n = match v {
        Value::Number(n) if n.is_finite() && n.trunc() == *n => *n,
        _ => {
            let e = rt.type_error(&format!("{what} must be an integral Number"));
            return Err(close_receiver(rt, o, e));
        }
    };
    if !(1.0..=4294967295.0).contains(&n) {
        let e = rt.range_error(&format!("{what} must be between 1 and 2^32 - 1"));
        return Err(close_receiver(rt, o, e));
    }
    Ok(n)
}

fn proto_chunks(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let o = this_iter(rt, this)?;
    let n = chunk_size(rt, o, &arg(args, 0), "chunkSize")?;
    make_helper(rt, o, HelperKind::Chunks, Value::Undefined, n)
}

fn proto_windows(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let o = this_iter(rt, this)?;
    let n = chunk_size(rt, o, &arg(args, 0), "windowSize")?;
    let partial = match arg(args, 1) {
        Value::Undefined => false,
        Value::String(s) if s.eq_str("only-full") => false,
        Value::String(s) if s.eq_str("allow-partial") => true,
        _ => {
            let e = rt.type_error("undersized must be \"only-full\" or \"allow-partial\"");
            return Err(close_receiver(rt, o, e));
        }
    };
    make_helper(rt, o, HelperKind::Windows { partial }, Value::Undefined, n)
}

fn proto_take(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let o = this_iter(rt, this)?;
    let n = limit(rt, o, &arg(args, 0))?;
    make_helper(rt, o, HelperKind::Take, Value::Undefined, n)
}
fn proto_drop(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let o = this_iter(rt, this)?;
    let n = limit(rt, o, &arg(args, 0))?;
    make_helper(rt, o, HelperKind::Drop, Value::Undefined, n)
}

fn helper_obj(rt: &mut Runtime, this: &Value) -> Result<ObjId, Value> {
    if let Value::Object(o) = this {
        if let Kind::Iter(st) = &rt.heap.get(*o).kind {
            if matches!(**st, IterState::Helper(_)) {
                return Ok(*o);
            }
        }
    }
    Err(rt.type_error("Iterator helper method called on incompatible receiver"))
}

fn helper(rt: &mut Runtime, o: ObjId) -> &mut HelperState {
    match &mut rt.heap.get_mut(o).kind {
        Kind::Iter(st) => match &mut **st {
            IterState::Helper(h) => h,
            _ => unreachable!(),
        },
        _ => unreachable!(),
    }
}

fn helper_next(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let o = helper_obj(rt, this)?;
    let h = helper(rt, o);
    if h.running {
        return Err(rt.type_error("Generator is already running"));
    }
    if h.done {
        return Ok(rt.iter_result(Value::Undefined, true));
    }
    h.running = true;
    let r = helper_step(rt, o);
    let h = helper(rt, o);
    h.running = false;
    match r {
        Ok(Some(v)) => Ok(rt.iter_result(v, false)),
        Ok(None) => {
            helper(rt, o).done = true;
            Ok(rt.iter_result(Value::Undefined, true))
        }
        Err(e) => {
            helper(rt, o).done = true;
            Err(e)
        }
    }
}

/// One step of a helper: `Ok(None)` when it is finished.
fn helper_step(rt: &mut Runtime, o: ObjId) -> Result<Option<Value>, Value> {
    let (kind, rec, f) = {
        let h = helper(rt, o);
        (h.kind, h.rec, h.f.clone())
    };
    match kind {
        HelperKind::Map | HelperKind::Filter => loop {
            let v = match rt.iter_step(rec)? {
                Some(v) => v,
                None => return Ok(None),
            };
            let c = {
                let h = helper(rt, o);
                let c = h.counter;
                h.counter += 1.0;
                c
            };
            let r = match rt.call_value(&f, &Value::Undefined, &[v.clone(), Value::Number(c)]) {
                Ok(r) => r,
                Err(e) => return Err(close_with(rt, rec, e)),
            };
            if kind == HelperKind::Map {
                return Ok(Some(r));
            }
            if rt.to_boolean(&r) {
                return Ok(Some(v));
            }
        },
        HelperKind::Take => {
            let rem = helper(rt, o).remaining;
            if rem == 0.0 {
                rt.iter_close(rec)?;
                return Ok(None);
            }
            if rem != f64::INFINITY {
                helper(rt, o).remaining = rem - 1.0;
            }
            rt.iter_step(rec)
        }
        HelperKind::Drop => {
            loop {
                let rem = helper(rt, o).remaining;
                if rem <= 0.0 {
                    break;
                }
                if rem != f64::INFINITY {
                    helper(rt, o).remaining = rem - 1.0;
                }
                if rt.iter_step(rec)?.is_none() {
                    return Ok(None);
                }
            }
            rt.iter_step(rec)
        }
        HelperKind::Chunks => {
            let size = helper(rt, o).remaining as usize;
            loop {
                match rt.iter_step(rec)? {
                    Some(v) => {
                        let h = helper(rt, o);
                        h.buf.push(v);
                        if h.buf.len() == size {
                            let items = std::mem::take(&mut h.buf);
                            return Ok(Some(Value::Object(rt.new_array_from(items))));
                        }
                    }
                    None => {
                        let items = std::mem::take(&mut helper(rt, o).buf);
                        if items.is_empty() {
                            return Ok(None);
                        }
                        // The final partial chunk; the record is done now.
                        return Ok(Some(Value::Object(rt.new_array_from(items))));
                    }
                }
            }
        }
        HelperKind::Windows { partial } => {
            let size = helper(rt, o).remaining as usize;
            loop {
                match rt.iter_step(rec)? {
                    Some(v) => {
                        let h = helper(rt, o);
                        if h.buf.len() == size {
                            h.buf.remove(0);
                        }
                        h.buf.push(v);
                        if h.buf.len() == size {
                            let items = h.buf.clone();
                            return Ok(Some(Value::Object(rt.new_array_from(items))));
                        }
                    }
                    None => {
                        let h = helper(rt, o);
                        if partial && !h.buf.is_empty() && h.buf.len() < size {
                            let items = std::mem::take(&mut h.buf);
                            return Ok(Some(Value::Object(rt.new_array_from(items))));
                        }
                        return Ok(None);
                    }
                }
            }
        }
        HelperKind::FlatMap => loop {
            if let Some(inner) = helper(rt, o).inner {
                match rt.iter_step(inner) {
                    Ok(Some(v)) => return Ok(Some(v)),
                    Ok(None) => {
                        helper(rt, o).inner = None;
                        continue;
                    }
                    Err(e) => return Err(close_with(rt, rec, e)),
                }
            }
            let v = match rt.iter_step(rec)? {
                Some(v) => v,
                None => return Ok(None),
            };
            let c = {
                let h = helper(rt, o);
                let c = h.counter;
                h.counter += 1.0;
                c
            };
            let mapped = match rt.call_value(&f, &Value::Undefined, &[v, Value::Number(c)]) {
                Ok(r) => r,
                Err(e) => return Err(close_with(rt, rec, e)),
            };
            match iterator_flattenable(rt, &mapped, false) {
                Ok(inner) => helper(rt, o).inner = Some(inner),
                Err(e) => return Err(close_with(rt, rec, e)),
            }
        },
    }
}

fn helper_return(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let o = helper_obj(rt, this)?;
    let h = helper(rt, o);
    if h.running {
        return Err(rt.type_error("Generator is already running"));
    }
    if h.done {
        return Ok(rt.iter_result(Value::Undefined, true));
    }
    h.done = true;
    let (rec, inner) = (h.rec, h.inner.take());
    if let Some(inner) = inner {
        if let Err(e) = rt.iter_close(inner) {
            return Err(close_with(rt, rec, e));
        }
    }
    rt.iter_close(rec)?;
    Ok(rt.iter_result(Value::Undefined, true))
}

// ---- eager helpers ----

/// Runs `f(value, counter)` over the receiver; `stop` decides from the
/// callback result whether to stop early (closing the iterator) and with
/// what value.
fn consume(rt: &mut Runtime, this: &Value, args: &[Value], stop: fn(&mut Runtime, &Value, &Value) -> Option<Value>, end: Value) -> R {
    let o = this_iter(rt, this)?;
    let f = arg(args, 0);
    callback(rt, o, &f)?;
    let rec = iterator_direct(rt, o)?;
    let mut counter = 0.0;
    while let Some(v) = rt.iter_step(rec)? {
        let r = match rt.call_value(&f, &Value::Undefined, &[v.clone(), Value::Number(counter)]) {
            Ok(r) => r,
            Err(e) => return Err(close_with(rt, rec, e)),
        };
        if let Some(out) = stop(rt, &r, &v) {
            rt.iter_close(rec)?;
            return Ok(out);
        }
        counter += 1.0;
    }
    Ok(end)
}

fn proto_for_each(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    consume(rt, this, args, |_, _, _| None, Value::Undefined)
}
fn proto_some(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    consume(rt, this, args, |rt, r, _| rt.to_boolean(r).then_some(Value::Bool(true)), Value::Bool(false))
}
fn proto_every(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    consume(rt, this, args, |rt, r, _| (!rt.to_boolean(r)).then_some(Value::Bool(false)), Value::Bool(true))
}
fn proto_find(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    consume(rt, this, args, |rt, r, v| rt.to_boolean(r).then(|| v.clone()), Value::Undefined)
}

fn proto_to_array(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let o = this_iter(rt, this)?;
    let rec = iterator_direct(rt, o)?;
    let mut items = Vec::new();
    while let Some(v) = rt.iter_step(rec)? {
        items.push(v);
    }
    Ok(Value::Object(rt.new_array_from(items)))
}

fn proto_reduce(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let o = this_iter(rt, this)?;
    let f = arg(args, 0);
    callback(rt, o, &f)?;
    let rec = iterator_direct(rt, o)?;
    let (mut acc, mut counter) = if args.len() >= 2 {
        (arg(args, 1), 0.0)
    } else {
        match rt.iter_step(rec)? {
            Some(v) => (v, 1.0),
            None => return Err(rt.type_error("Reduce of empty iterator with no initial value")),
        }
    };
    while let Some(v) = rt.iter_step(rec)? {
        acc = match rt.call_value(&f, &Value::Undefined, &[acc, v, Value::Number(counter)]) {
            Ok(r) => r,
            Err(e) => return Err(close_with(rt, rec, e)),
        };
        rt.keep(&acc);
        counter += 1.0;
    }
    Ok(acc)
}

fn proto_includes(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let o = this_iter(rt, this)?;
    let search = arg(args, 0);
    let to_skip = match arg(args, 1) {
        Value::Undefined => 0.0,
        Value::Number(n) if n.is_infinite() || (n.is_finite() && n.trunc() == n) => n,
        _ => {
            let e = rt.type_error("skippedElements must be an integral Number or Infinity");
            return Err(close_receiver(rt, o, e));
        }
    };
    if to_skip < 0.0 || (to_skip.is_finite() && to_skip > MAX_SAFE) {
        let e = rt.range_error("skippedElements out of range");
        return Err(close_receiver(rt, o, e));
    }
    let rec = iterator_direct(rt, o)?;
    let mut skipped = 0.0;
    while let Some(v) = rt.iter_step(rec)? {
        if skipped < to_skip {
            skipped += 1.0;
        } else if Runtime::same_value_zero(&v, &search) {
            rt.iter_close(rec)?;
            return Ok(Value::Bool(true));
        }
    }
    Ok(Value::Bool(false))
}

fn proto_join(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let o = this_iter(rt, this)?;
    let sep = match arg(args, 0) {
        Value::Undefined => crate::value::JsStr::new(","),
        s => match rt.to_js_string(&s) {
            Ok(s) => s,
            Err(e) => return Err(close_receiver(rt, o, e)),
        },
    };
    let rec = iterator_direct(rt, o)?;
    let sep = sep.as_slice().to_vec();
    let mut out: Vec<u16> = Vec::new();
    let mut first = true;
    while let Some(v) = rt.iter_step(rec)? {
        if !first {
            out.extend_from_slice(&sep);
        }
        first = false;
        if !v.is_nullish() {
            match rt.to_js_string(&v) {
                Ok(s) => out.extend_from_slice(s.as_slice()),
                Err(e) => return Err(close_with(rt, rec, e)),
            }
        }
    }
    Ok(Value::String(crate::value::JsStr::from_units(out)))
}

/// %IteratorPrototype% [ @@dispose ] (explicit resource management).
fn proto_dispose(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    if let Some(m) = rt.get_method(this, PropKey::Atom(atoms::RETURN))? {
        rt.call_value(&m, this, &[])?;
    }
    Ok(Value::Undefined)
}
