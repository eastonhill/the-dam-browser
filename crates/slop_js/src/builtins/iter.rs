//! Iterator prototypes, built-in iterator objects and generator objects
//! (ECMA-262 §27.1, §27.5, §27.6).

use super::R;
use crate::heap::*;
use crate::interner::{atoms, sym};
use crate::interp::Runtime;
use crate::ops::arg;
use crate::value::{JsStr, ObjId, PropKey, Value};

pub(crate) fn init(rt: &mut Runtime) {
    let op = rt.intr.object_proto;
    let ip = rt.heap.alloc(Object::new(Some(op), Kind::Ordinary));
    rt.intr.iterator_proto = ip;
    rt.def_fn_sym(ip, sym::ITERATOR, "[Symbol.iterator]", 0, return_this);
    let aip = rt.heap.alloc(Object::new(Some(op), Kind::Ordinary));
    rt.intr.async_iterator_proto = aip;
    rt.def_fn_sym(aip, sym::ASYNC_ITERATOR, "[Symbol.asyncIterator]", 0, return_this);

    let mk = |rt: &mut Runtime, tag: &str| -> ObjId {
        let p = rt.heap.alloc(Object::new(Some(ip), Kind::Ordinary));
        rt.def_fn(p, "next", 0, builtin_next);
        rt.def_tag(p, tag);
        p
    };
    rt.intr.array_iter_proto = mk(rt, "Array Iterator");
    rt.intr.string_iter_proto = mk(rt, "String Iterator");
    rt.intr.map_iter_proto = mk(rt, "Map Iterator");
    rt.intr.set_iter_proto = mk(rt, "Set Iterator");
    rt.intr.regexp_string_iter_proto = mk(rt, "RegExp String Iterator");
    let next_of = |rt: &mut Runtime, proto: ObjId| rt.get_str(proto, "next").ok().and_then(|v| v.as_object()).unwrap_or_default();
    rt.intr.array_iter_next = next_of(rt, rt.intr.array_iter_proto);
    rt.intr.string_iter_next = next_of(rt, rt.intr.string_iter_proto);
    rt.intr.map_iter_next = next_of(rt, rt.intr.map_iter_proto);
    rt.intr.set_iter_next = next_of(rt, rt.intr.set_iter_proto);

    // Generators.
    let gp = rt.heap.alloc(Object::new(Some(ip), Kind::Ordinary));
    rt.intr.generator_proto = gp;
    rt.def_fn(gp, "next", 1, gen_next);
    rt.def_fn(gp, "return", 1, gen_return);
    rt.def_fn(gp, "throw", 1, gen_throw);
    rt.def_tag(gp, "Generator");
    let gfp = rt.intr.generator_fn_proto;
    rt.raw_set(gfp, PropKey::Atom(atoms::PROTOTYPE), Value::Object(gp), C);
    rt.raw_set(gp, PropKey::Atom(atoms::CONSTRUCTOR), Value::Object(gfp), C);

    let agp = rt.heap.alloc(Object::new(Some(aip), Kind::Ordinary));
    rt.intr.async_generator_proto = agp;
    rt.def_fn(agp, "next", 1, agen_next);
    rt.def_fn(agp, "return", 1, agen_return);
    rt.def_fn(agp, "throw", 1, agen_throw);
    rt.def_tag(agp, "AsyncGenerator");
    let agfp = rt.intr.async_generator_fn_proto;
    rt.raw_set(agfp, PropKey::Atom(atoms::PROTOTYPE), Value::Object(agp), C);
    rt.raw_set(agp, PropKey::Atom(atoms::CONSTRUCTOR), Value::Object(agfp), C);

    // %AsyncFromSyncIteratorPrototype%
    let afs = rt.heap.alloc(Object::new(Some(aip), Kind::Ordinary));
    rt.intr.async_from_sync_proto = afs;
    rt.def_fn(afs, "next", 1, afs_next);
    rt.def_fn(afs, "return", 1, afs_return);
    rt.def_fn(afs, "throw", 1, afs_throw);
}

fn return_this(_rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    Ok(this.clone())
}

impl Runtime {
    pub(crate) fn new_array_iterator(&mut self, obj: Value, kind: IterKind) -> Value {
        let p = self.intr.array_iter_proto;
        Value::Object(self.alloc(Object::new(Some(p), Kind::Iter(Box::new(IterState::Array { obj, idx: 0, kind, done: false })))))
    }
}

/// Direct step of any built-in iterator, returning `Ok(Some(value))` or
/// `Ok(None)` when exhausted — without allocating an `{ value, done }` wrapper.
pub(crate) fn builtin_next_value(rt: &mut Runtime, this: &Value) -> Result<Option<Value>, Value> {
    let io = match this {
        Value::Object(o) if matches!(rt.heap.get(*o).kind, Kind::Iter(_)) => *o,
        _ => return Err(rt.type_error("next method called on incompatible receiver")),
    };
    enum Step {
        Done,
        Array(Value, u32, IterKind),
        Map(ObjId, usize, IterKind),
        Set(ObjId, usize, IterKind),
        Value(Value),
        RegExp(Value, JsStr, bool, bool),
    }
    let step = match &mut rt.heap.get_mut(io).kind {
        Kind::Iter(st) => match &mut **st {
            IterState::Array { obj, idx, kind, done } => {
                if *done {
                    Step::Done
                } else {
                    Step::Array(obj.clone(), *idx, *kind)
                }
            }
            IterState::String { s, pos } => {
                let u = s.as_slice();
                if *pos >= u.len() {
                    Step::Done
                } else {
                    let a = u[*pos];
                    let mut n = 1;
                    if (0xD800..0xDC00).contains(&a) && *pos + 1 < u.len() && (0xDC00..0xE000).contains(&u[*pos + 1]) {
                        n = 2;
                    }
                    let piece = JsStr::from_slice(&u[*pos..*pos + n]);
                    *pos += n;
                    Step::Value(Value::String(piece))
                }
            }
            IterState::Map { obj, cursor, kind, done } => {
                if *done {
                    Step::Done
                } else {
                    Step::Map(*obj, *cursor, *kind)
                }
            }
            IterState::Set { obj, cursor, kind, done } => {
                if *done {
                    Step::Done
                } else {
                    Step::Set(*obj, *cursor, *kind)
                }
            }
            IterState::RegExp { re, s, global, unicode, done } => {
                if *done {
                    Step::Done
                } else {
                    Step::RegExp(re.clone(), s.clone(), *global, *unicode)
                }
            }
            IterState::Wrap { .. } | IterState::Helper(_) => Step::Done,
        },
        _ => Step::Done,
    };
    match step {
        Step::Done => Ok(None),
        Step::Value(v) => Ok(Some(v)),
        Step::Map(coll, cursor, kind) => {
            let out = match &mut rt.heap.get_mut(coll).kind {
                Kind::Map(m) => {
                    let r = match kind {
                        IterKind::Keys => m.next_key(cursor).map(|k| (k, None)),
                        IterKind::Values => m.next_value(cursor).map(|v| (v, None)),
                        IterKind::Entries => m.next_entry(cursor).map(|(k, v)| (k, Some(v))),
                    };
                    if r.is_none() {
                        m.close_cursor(cursor);
                    }
                    r
                }
                _ => None,
            };
            match out {
                None => {
                    if let Kind::Iter(st) = &mut rt.heap.get_mut(io).kind {
                        if let IterState::Map { done, .. } = &mut **st {
                            *done = true;
                        }
                    }
                    Ok(None)
                }
                Some((a, None)) => Ok(Some(a)),
                Some((k, Some(v))) => Ok(Some(Value::Object(rt.new_array_from(vec![k, v])))),
            }
        }
        Step::Set(coll, cursor, kind) => {
            let found = match &mut rt.heap.get_mut(coll).kind {
                Kind::Set(m) => {
                    let k = m.next_key(cursor);
                    if k.is_none() {
                        m.close_cursor(cursor);
                    }
                    k
                }
                _ => None,
            };
            match found {
                None => {
                    if let Kind::Iter(st) = &mut rt.heap.get_mut(io).kind {
                        if let IterState::Set { done, .. } = &mut **st {
                            *done = true;
                        }
                    }
                    Ok(None)
                }
                Some(k) => match kind {
                    IterKind::Keys | IterKind::Values => Ok(Some(k)),
                    IterKind::Entries => {
                        let k2 = k.clone();
                        Ok(Some(Value::Object(rt.new_array_from(vec![k, k2]))))
                    }
                },
            }
        }
        Step::Array(obj, i, kind) => {
            let o = match &obj {
                Value::Object(o) => *o,
                _ => return Ok(None),
            };
            // Fast path for plain dense `Kind::Array`.
            if let Kind::Array(a) = &rt.heap.get(o).kind {
                if i >= a.len {
                    if let Kind::Iter(st) = &mut rt.heap.get_mut(io).kind {
                        if let IterState::Array { done, .. } = &mut **st {
                            *done = true;
                        }
                    }
                    return Ok(None);
                }
                let fast_val = match kind {
                    IterKind::Keys => Some(Value::Number(i as f64)),
                    IterKind::Values => a.elems.get(i as usize).and_then(|e| e.clone()),
                    IterKind::Entries => a.elems.get(i as usize).and_then(|e| e.clone()),
                };
                if let Some(v) = fast_val {
                    if let Kind::Iter(st) = &mut rt.heap.get_mut(io).kind {
                        if let IterState::Array { idx, .. } = &mut **st {
                            *idx = i + 1;
                        }
                    }
                    return match kind {
                        IterKind::Keys | IterKind::Values => Ok(Some(v)),
                        IterKind::Entries => Ok(Some(Value::Object(rt.new_array_from(vec![Value::Number(i as f64), v])))),
                    };
                }
            }
            let len = match &rt.heap.get(o).kind {
                // %ArrayIteratorPrototype%.next: a detached or out-of-bounds typed array throws.
                Kind::TypedArray(_) => rt.typed_validate(o)? as f64,
                _ => rt.length_of(o)?,
            };
            if (i as f64) >= len {
                if let Kind::Iter(st) = &mut rt.heap.get_mut(io).kind {
                    if let IterState::Array { done, .. } = &mut **st {
                        *done = true;
                    }
                }
                return Ok(None);
            }
            // §23.1.5.2.1 step 11: Set [[ArrayLikeNextIndex]] to index + 1 after reading length.
            if let Kind::Iter(st) = &mut rt.heap.get_mut(io).kind {
                if let IterState::Array { idx, .. } = &mut **st {
                    *idx = i + 1;
                }
            }
            let out = match kind {
                IterKind::Keys => Value::Number(i as f64),
                IterKind::Values => rt.get_o(o, PropKey::Index(i))?,
                IterKind::Entries => {
                    let v = rt.get_o(o, PropKey::Index(i))?;
                    Value::Object(rt.new_array_from(vec![Value::Number(i as f64), v]))
                }
            };
            Ok(Some(out))
        }
        Step::RegExp(re, s, global, unicode) => {
            let m = rt.regexp_exec_generic(&re, &s)?;
            let set_done = |rt: &mut Runtime| {
                if let Kind::Iter(st) = &mut rt.heap.get_mut(io).kind {
                    if let IterState::RegExp { done, .. } = &mut **st {
                        *done = true;
                    }
                }
            };
            match m {
                Value::Object(mo) => {
                    if !global {
                        set_done(rt);
                        return Ok(Some(m));
                    }
                    let m0 = rt.get_o(mo, PropKey::Index(0))?;
                    let ms = rt.to_js_string(&m0)?;
                    if ms.is_empty() {
                        if let Value::Object(ro) = &re {
                            let li = rt.get_o(*ro, PropKey::Atom(atoms::LAST_INDEX))?;
                            let li = rt.to_length(&li)?;
                            let ni = super::regexp::advance_index(&s, li as usize, unicode);
                            rt.set_o(*ro, PropKey::Atom(atoms::LAST_INDEX), Value::Number(ni as f64))?;
                        }
                    }
                    Ok(Some(m))
                }
                _ => {
                    set_done(rt);
                    Ok(None)
                }
            }
        }
    }
}

/// `next` of all built-in iterator kinds.
pub(crate) fn builtin_next(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    match builtin_next_value(rt, this)? {
        Some(v) => Ok(rt.iter_result(v, false)),
        None => Ok(rt.iter_result(Value::Undefined, true)),
    }
}

fn this_gen(rt: &mut Runtime, this: &Value, kind: GenKind) -> Result<ObjId, Value> {
    match this {
        Value::Object(o) => match &rt.heap.get(*o).kind {
            Kind::Generator(g) if g.kind == kind => Ok(*o),
            _ => Err(rt.type_error("next method called on incompatible receiver")),
        },
        _ => Err(rt.type_error("next method called on incompatible receiver")),
    }
}

fn gen_next(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let g = this_gen(rt, this, GenKind::Sync)?;
    rt.generator_resume(g, ResumeMode::Next, arg(args, 0))
}
fn gen_return(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let g = this_gen(rt, this, GenKind::Sync)?;
    rt.generator_resume(g, ResumeMode::Return, arg(args, 0))
}
fn gen_throw(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let g = this_gen(rt, this, GenKind::Sync)?;
    rt.generator_resume(g, ResumeMode::Throw, arg(args, 0))
}

fn agen_enqueue(rt: &mut Runtime, this: &Value, mode: ResumeMode, value: Value) -> R {
    let promise = rt.new_promise();
    let g = match this_gen(rt, this, GenKind::AsyncGen) {
        Ok(g) => g,
        Err(e) => {
            rt.reject_promise(promise, e);
            return Ok(Value::Object(promise));
        }
    };
    if let Kind::Generator(gd) = &mut rt.heap.get_mut(g).kind {
        gd.queue.push_back(AsyncGenRequest { mode, value, promise });
    }
    rt.async_gen_drain(g);
    Ok(Value::Object(promise))
}

fn agen_next(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    agen_enqueue(rt, this, ResumeMode::Next, arg(args, 0))
}
fn agen_return(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    agen_enqueue(rt, this, ResumeMode::Return, arg(args, 0))
}
fn agen_throw(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    agen_enqueue(rt, this, ResumeMode::Throw, arg(args, 0))
}

// ---- %AsyncFromSyncIteratorPrototype% (§27.1.4) ----

fn afs_unwrap(rt: &mut Runtime, v: &Value, done: bool) -> R {
    Ok(rt.iter_result(v.clone(), done))
}
fn afs_unwrap_done(rt: &mut Runtime, _captured: &Value, args: &[Value]) -> R {
    afs_unwrap(rt, &arg(args, 0), true)
}
fn afs_unwrap_not_done(rt: &mut Runtime, _captured: &Value, args: &[Value]) -> R {
    afs_unwrap(rt, &arg(args, 0), false)
}

fn afs_close_on_reject(rt: &mut Runtime, captured: &Value, args: &[Value]) -> R {
    let err = arg(args, 0);
    if let Value::Object(rec) = captured {
        let _ = rt.iter_close(*rec);
    }
    Err(err)
}

fn afs_sync_rec(rt: &Runtime, this: &Value) -> Option<ObjId> {
    match this {
        Value::Object(o) => match &rt.heap.get(*o).kind {
            Kind::Iter(st) => match &**st {
                IterState::Wrap { rec } => Some(*rec),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

fn afs_continue(rt: &mut Runtime, result: Result<Value, Value>, promise: ObjId, rec: Option<ObjId>, close_on_rejection: bool) -> R {
    let r = (|| {
        let r = result?;
        let ro = match &r {
            Value::Object(o) => *o,
            _ => return Err(rt.type_error("Iterator result is not an object")),
        };
        let d = rt.get_o(ro, PropKey::Atom(atoms::DONE))?;
        let done = rt.to_boolean(&d);
        let v = rt.get_o(ro, PropKey::Atom(atoms::VALUE))?;
        let vp = match rt.promise_resolve_intrinsic(&v) {
            Ok(vp) => vp,
            Err(e) => {
                if !done && close_on_rejection {
                    if let Some(rec) = rec {
                        let _ = rt.iter_close(rec);
                    }
                }
                return Err(e);
            }
        };
        let h: NativeFnPtr = if done { afs_unwrap_done } else { afs_unwrap_not_done };
        let on_rejected = if !done && close_on_rejection {
            if let Some(rec) = rec {
                Handler::Native(afs_close_on_reject, Value::Object(rec))
            } else {
                Handler::Js(Value::Undefined)
            }
        } else {
            Handler::Js(Value::Undefined)
        };
        let cap = Capability { promise: Value::Object(promise), resolve: Value::Undefined, reject: Value::Undefined };
        rt.perform_then(vp, Handler::Native(h, Value::Undefined), on_rejected, Some(cap));
        Ok(())
    })();
    if let Err(e) = r {
        rt.reject_promise(promise, e);
    }
    Ok(Value::Object(promise))
}

fn afs_rec(rt: &mut Runtime, this: &Value) -> Option<(Value, Value)> {
    if let Value::Object(o) = this {
        if let Kind::Iter(st) = &rt.heap.get(*o).kind {
            if let IterState::Wrap { rec } = &**st {
                if let Kind::IterRecord(ir) = &rt.heap.get(*rec).kind {
                    if let Some((arr, _)) = ir.array {
                        // Materialise a real iterator for the fast-path record.
                        let _ = arr;
                        return None;
                    }
                    return Some((ir.iter.clone(), ir.next.clone()));
                }
            }
        }
    }
    None
}

fn afs_next(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let promise = rt.new_promise();
    // Fast-path array records have no JS-visible iterator: step them directly.
    let rec = afs_sync_rec(rt, this);
    match afs_rec(rt, this) {
        Some((iter, next)) => {
            let r = if args.is_empty() { rt.call_value(&next, &iter, &[]) } else { rt.call_value(&next, &iter, &[arg(args, 0)]) };
            afs_continue(rt, r, promise, rec, true)
        }
        None => {
            let r = match rec {
                Some(rec) => match rt.iter_step(rec) {
                    Ok(Some(v)) => Ok(rt.iter_result(v, false)),
                    Ok(None) => Ok(rt.iter_result(Value::Undefined, true)),
                    Err(e) => Err(e),
                },
                None => Err(rt.type_error("not an async-from-sync iterator")),
            };
            afs_continue(rt, r, promise, rec, true)
        }
    }
}

fn afs_return(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let promise = rt.new_promise();
    let v = arg(args, 0);
    let rec = afs_sync_rec(rt, this);
    match afs_rec(rt, this) {
        Some((iter, _)) => {
            let m = match rt.get_method(&iter, PropKey::Atom(atoms::RETURN)) {
                Ok(m) => m,
                Err(e) => {
                    rt.reject_promise(promise, e);
                    return Ok(Value::Object(promise));
                }
            };
            match m {
                None => {
                    let r = rt.iter_result(v, true);
                    rt.resolve_promise(promise, r);
                    Ok(Value::Object(promise))
                }
                Some(m) => {
                    let r = if args.is_empty() { rt.call_value(&m, &iter, &[]) } else { rt.call_value(&m, &iter, &[v]) };
                    afs_continue(rt, r, promise, rec, false)
                }
            }
        }
        None => {
            let r = rt.iter_result(v, true);
            rt.resolve_promise(promise, r);
            Ok(Value::Object(promise))
        }
    }
}

fn afs_throw(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let promise = rt.new_promise();
    let v = arg(args, 0);
    let rec = afs_sync_rec(rt, this);
    match afs_rec(rt, this) {
        Some((iter, _)) => {
            let m = match rt.get_method(&iter, PropKey::Atom(atoms::THROW)) {
                Ok(m) => m,
                Err(e) => {
                    rt.reject_promise(promise, e);
                    return Ok(Value::Object(promise));
                }
            };
            match m {
                None => {
                    if let Some(rec) = rec {
                        if let Err(e) = rt.iter_close(rec) {
                            rt.reject_promise(promise, e);
                            return Ok(Value::Object(promise));
                        }
                    }
                    let err = rt.type_error("The iterator does not provide a 'throw' method.");
                    rt.reject_promise(promise, err);
                    Ok(Value::Object(promise))
                }
                Some(m) => {
                    let r = if args.is_empty() { rt.call_value(&m, &iter, &[]) } else { rt.call_value(&m, &iter, &[v]) };
                    afs_continue(rt, r, promise, rec, true)
                }
            }
        }
        None => {
            if let Some(rec) = rec {
                if let Err(e) = rt.iter_close(rec) {
                    rt.reject_promise(promise, e);
                    return Ok(Value::Object(promise));
                }
            }
            let err = rt.type_error("The iterator does not provide a 'throw' method.");
            rt.reject_promise(promise, err);
            Ok(Value::Object(promise))
        }
    }
}
