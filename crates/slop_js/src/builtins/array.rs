//! Array (ECMA-262 §23.1). Methods are generic over array-likes as specified,
//! with shortcuts for dense arrays where no user code can observe the difference.

use super::R;
use crate::heap::*;
use crate::interner::{atoms, sym};
use crate::interp::Runtime;
use crate::ops::arg;
use crate::value::{JsStr, ObjId, PropKey, Value};

pub(crate) fn init(rt: &mut Runtime) {
    let op = rt.intr.object_proto;
    let proto = rt.heap.alloc(Object::new(Some(op), Kind::Array(ArrayData { elems: Vec::new(), len: 0, len_writable: true, sparse: 0 })));
    rt.heap.get_mut(proto).props.init_dict(44);
    rt.intr.array_proto = proto;
    let ctor = rt.make_ctor("Array", 1, array_ctor, proto);
    rt.intr.array_ctor = ctor;
    rt.def_global("Array", Value::Object(ctor));
    rt.def_fn(ctor, "isArray", 1, is_array);
    rt.def_fn(ctor, "of", 0, of);
    rt.def_fn(ctor, "from", 1, from);
    rt.def_getter_sym(ctor, sym::SPECIES, "[Symbol.species]", super::promise::species);

    let fns: &[(&str, u32, NativeFnPtr)] = &[
        ("at", 1, at),
        ("concat", 1, concat),
        ("copyWithin", 2, copy_within),
        ("entries", 0, entries),
        ("every", 1, every),
        ("fill", 1, fill),
        ("filter", 1, filter),
        ("find", 1, find),
        ("findIndex", 1, find_index),
        ("findLast", 1, find_last),
        ("findLastIndex", 1, find_last_index),
        ("flat", 0, flat),
        ("flatMap", 1, flat_map),
        ("forEach", 1, for_each),
        ("includes", 1, includes),
        ("indexOf", 1, index_of),
        ("join", 1, join),
        ("keys", 0, keys),
        ("lastIndexOf", 1, last_index_of),
        ("map", 1, map),
        ("pop", 0, pop),
        ("push", 1, push),
        ("reduce", 1, reduce),
        ("reduceRight", 1, reduce_right),
        ("reverse", 0, reverse),
        ("shift", 0, shift),
        ("slice", 2, slice),
        ("some", 1, some),
        ("sort", 1, sort),
        ("splice", 2, splice),
        ("toLocaleString", 0, to_locale_string),
        ("toString", 0, to_string),
        ("unshift", 1, unshift),
        ("toReversed", 0, to_reversed),
        ("toSorted", 1, to_sorted),
        ("toSpliced", 2, to_spliced),
        ("with", 2, with),
    ];
    for (name, arity, f) in fns {
        rt.def_fn(proto, name, *arity, *f);
    }
    let values = rt.def_fn(proto, "values", 0, values);
    rt.intr.array_values = values;
    rt.raw_set(proto, PropKey::Sym(sym::ITERATOR), Value::Object(values), WC);
    let un = rt.heap.alloc(Object::new(None, Kind::Ordinary));
    for n in ["at", "copyWithin", "entries", "fill", "find", "findIndex", "findLast", "findLastIndex", "flat", "flatMap", "includes", "keys", "toReversed", "toSorted", "toSpliced", "values"] {
        rt.def_val(un, n, Value::Bool(true), WEC);
    }
    rt.raw_set(proto, PropKey::Sym(sym::UNSCOPABLES), Value::Object(un), C);
}

fn array_ctor(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let proto = rt.proto_for_new(rt.intr.array_proto)?;
    let a = if args.len() == 1 {
        match &args[0] {
            Value::Number(n) => {
                let len = *n as u32;
                if len as f64 != *n {
                    return Err(rt.range_error("Invalid array length"));
                }
                let a = rt.new_array_from(Vec::new());
                if let Kind::Array(ad) = &mut rt.heap.get_mut(a).kind {
                    ad.len = len;
                }
                a
            }
            other => rt.new_array_from(vec![other.clone()]),
        }
    } else {
        rt.new_array_from(args.to_vec())
    };
    rt.heap.set_proto(a, Some(proto));
    Ok(Value::Object(a))
}

fn is_array(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    Ok(Value::Bool(rt.is_array(&arg(args, 0))?))
}

fn set_length(rt: &mut Runtime, o: ObjId, len: f64) -> Result<(), Value> {
    rt.set_o(o, PropKey::Atom(atoms::LENGTH), Value::Number(len))
}

fn of(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let a = if rt.is_constructor(this) {
        match rt.construct_value(this, &[Value::Number(args.len() as f64)], None)? {
            Value::Object(o) => o,
            _ => return Err(rt.type_error("constructor did not return an object")),
        }
    } else {
        rt.new_array_from(Vec::new())
    };
    for (i, v) in args.iter().enumerate() {
        rt.create_data_property_or_throw(a, PropKey::Index(i as u32), v.clone())?;
    }
    set_length(rt, a, args.len() as f64)?;
    Ok(Value::Object(a))
}

fn from(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let items = arg(args, 0);
    let mapfn = arg(args, 1);
    let this_arg = arg(args, 2);
    let mapping = !mapfn.is_undefined();
    if mapping && !rt.is_callable(&mapfn) {
        return Err(rt.type_error("Array.from: when provided, the second argument must be a function"));
    }
    let use_iter = if items.is_nullish() { None } else { rt.get_method(&items, PropKey::Sym(sym::ITERATOR))? };
    let is_ctor = rt.is_constructor(this);
    let plain = matches!(this, Value::Object(o) if *o == rt.intr.array_ctor) || !is_ctor;
    if let Some(m) = use_iter {
        let a = if plain {
            rt.new_array_from(Vec::new())
        } else {
            match rt.construct_value(this, &[], None)? {
                Value::Object(o) => o,
                _ => return Err(rt.type_error("constructor did not return an object")),
            }
        };
        let rec = rt.get_iterator_from_method(&items, &m)?;
        let mut k = 0u32;
        while let Some(v) = rt.iter_step(rec)? {
            let r = (|| {
                let v = if mapping { rt.call_value(&mapfn, &this_arg, &[v, Value::Number(k as f64)])? } else { v };
                rt.create_data_property_or_throw(a, PropKey::Index(k), v)
            })();
            if let Err(e) = r {
                let _ = rt.iter_close(rec);
                return Err(e);
            }
            k += 1;
        }
        set_length(rt, a, k as f64)?;
        return Ok(Value::Object(a));
    }
    let src = rt.to_object(&items)?;
    let len = rt.length_of(src)?;
    let a = if plain {
        rt.new_array_from(Vec::new())
    } else {
        match rt.construct_value(this, &[Value::Number(len)], None)? {
            Value::Object(o) => o,
            _ => return Err(rt.type_error("constructor did not return an object")),
        }
    };
    let mut k = 0.0;
    while k < len {
        let key = rt.index_key(k);
        let v = rt.get_o(src, key)?;
        let v = if mapping { rt.call_value(&mapfn, &this_arg, &[v, Value::Number(k)])? } else { v };
        rt.create_data_property_or_throw(a, key, v)?;
        k += 1.0;
    }
    set_length(rt, a, len)?;
    Ok(Value::Object(a))
}

/// ArraySpeciesCreate (§23.1.3.2.1? / 10.4.2.2).
fn species_create(rt: &mut Runtime, o: ObjId, len: f64) -> Result<ObjId, Value> {
    // Fast path for plain built-in Arrays with unmodified `Array.prototype.constructor` and `Array[Symbol.species]`.
    {
        let obj = rt.heap.get(o);
        if matches!(obj.kind, Kind::Array(_)) && obj.proto == Some(rt.intr.array_proto) && obj.props.is_empty() && !obj.has_host_hooks {
            let ap = rt.heap.get(rt.intr.array_proto);
            if matches!(ap.props.get(PropKey::Atom(atoms::CONSTRUCTOR)), Some(Prop { slot: Slot::Data(Value::Object(co)), .. }) if *co == rt.intr.array_ctor) {
                let ac = rt.heap.get(rt.intr.array_ctor);
                if matches!(ac.props.get(PropKey::Sym(sym::SPECIES)), Some(Prop { slot: Slot::Accessor { .. }, .. })) {
                    return new_array_len(rt, len);
                }
            }
        }
    }
    if !rt.is_array(&Value::Object(o))? {
        return new_array_len(rt, len);
    }
    let mut c = rt.get_o(o, PropKey::Atom(atoms::CONSTRUCTOR))?;
    if let Value::Object(co) = &c {
        // Another realm's %Array% makes an array of this realm (§10.4.2.3 step 4.b).
        if *co != rt.intr.array_ctor && rt.realms.iter().any(|r| r.intr.array_ctor == *co) {
            return new_array_len(rt, len);
        }
        if *co == rt.intr.array_ctor {
            // Fast path: unmodified species.
            let sp = rt.heap.get(*co).props.get(PropKey::Sym(sym::SPECIES)).cloned();
            if matches!(sp, Some(Prop { slot: Slot::Accessor { .. }, .. })) {
                return new_array_len(rt, len);
            }
        }
        c = rt.get_o(*co, PropKey::Sym(sym::SPECIES))?;
        if c.is_null() {
            c = Value::Undefined;
        }
    }
    if c.is_undefined() {
        return new_array_len(rt, len);
    }
    if !rt.is_constructor(&c) {
        return Err(rt.type_error("object.constructor[Symbol.species] is not a constructor"));
    }
    match rt.construct_value(&c, &[Value::Number(len)], None)? {
        Value::Object(o) => Ok(o),
        _ => Err(rt.type_error("species constructor did not return an object")),
    }
}

fn new_array_len(rt: &mut Runtime, len: f64) -> Result<ObjId, Value> {
    if len > 4294967295.0 {
        return Err(rt.range_error("Invalid array length"));
    }
    let a = rt.new_array_from(Vec::new());
    if let Kind::Array(ad) = &mut rt.heap.get_mut(a).kind {
        ad.len = len as u32;
    }
    Ok(a)
}

/// Element `i` if present (HasProperty + Get).
fn get_present(rt: &mut Runtime, o: ObjId, i: f64) -> Result<Option<Value>, Value> {
    if let Kind::Array(a) = &rt.heap.get(o).kind {
        if let Some(Some(v)) = a.elems.get(i as usize) {
            return Ok(Some(v.clone()));
        }
    }
    let k = rt.index_key(i);
    if rt.has_property(o, k)? { Ok(Some(rt.get_o(o, k)?)) } else { Ok(None) }
}

/// True when the array is dense, complete and has no holes: its elements can be
/// read without consulting the prototype chain.
fn is_dense(rt: &Runtime, o: ObjId) -> bool {
    match &rt.heap.get(o).kind {
        Kind::Array(a) => a.sparse == 0 && a.elems.len() == a.len as usize && a.elems.iter().all(|e| e.is_some()),
        _ => false,
    }
}

/// True when any object on `o`'s prototype chain has an own array-index
/// property (or is a Proxy / TypedArray / host object / non-empty Array).
pub(crate) fn proto_has_indices(rt: &Runtime, o: ObjId) -> bool {
    let mut cur = rt.heap.get(o).proto;
    while let Some(p) = cur {
        let obj = rt.heap.get(p);
        if obj.has_host_hooks {
            return true;
        }
        match &obj.kind {
            Kind::Proxy(_) | Kind::TypedArray(_) => return true,
            Kind::Array(a) => {
                if a.len > 0 || a.sparse > 0 {
                    return true;
                }
            }
            Kind::String(s) if !s.is_empty() => return true,
            _ => {
                let h = &rt.heap;
                let known = h.no_index_proto.get() == p.0 && h.no_index_epoch.get() == h.proto_epoch;
                if !known {
                    if obj.props.iter().any(|(k, _)| matches!(k, PropKey::Index(_))) {
                        return true;
                    }
                    // Only a prototype's key additions bump the epoch.
                    if obj.is_proto {
                        h.no_index_proto.set(p.0);
                        h.no_index_epoch.set(h.proto_epoch);
                    }
                }
            }
        }
        cur = obj.proto;
    }
    false
}

fn dense_vec(rt: &Runtime, o: ObjId) -> Option<Vec<Value>> {
    if !is_dense(rt, o) {
        return None;
    }
    match &rt.heap.get(o).kind {
        Kind::Array(a) => Some(a.elems.iter().map(|e| e.clone().unwrap_or(Value::Undefined)).collect()),
        _ => None,
    }
}

fn callback(rt: &mut Runtime, args: &[Value]) -> Result<Value, Value> {
    let f = arg(args, 0);
    if !rt.is_callable(&f) {
        let d = rt.describe(&f);
        return Err(rt.type_error(&format!("{} is not a function", d)));
    }
    Ok(f)
}

fn at(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let o = rt.to_object(this)?;
    let len = rt.length_of(o)?;
    let rel = rt.to_integer_or_inf(&arg(args, 0))?;
    let k = if rel >= 0.0 { rel } else { len + rel };
    if k < 0.0 || k >= len {
        return Ok(Value::Undefined);
    }
    let key = rt.index_key(k);
    rt.get_o(o, key)
}

fn is_concat_spreadable(rt: &mut Runtime, v: &Value) -> Result<bool, Value> {
    let o = match v {
        Value::Object(o) => *o,
        _ => return Ok(false),
    };
    let s = rt.get_o(o, PropKey::Sym(sym::IS_CONCAT_SPREADABLE))?;
    if !s.is_undefined() {
        return Ok(rt.to_boolean(&s));
    }
    rt.is_array(v)
}

fn concat(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let o = rt.to_object(this)?;
    let a = species_create(rt, o, 0.0)?;
    let mut n = 0.0;
    let mut items = vec![Value::Object(o)];
    items.extend_from_slice(args);
    let plain_target = matches!(&rt.heap.get(a).kind, Kind::Array(ad) if ad.len == 0) && rt.heap.get(a).proto == Some(rt.intr.array_proto);
    for item in items {
        if is_concat_spreadable(rt, &item)? {
            let io = item.as_object().unwrap_or_default();
            if plain_target {
                if let Some(v) = dense_vec(rt, io) {
                    if let Kind::Array(ad) = &mut rt.heap.get_mut(a).kind {
                        if ad.sparse == 0 && ad.elems.len() == n as usize {
                            n += v.len() as f64;
                            ad.elems.extend(v.into_iter().map(Some));
                            ad.len = n as u32;
                            continue;
                        }
                    }
                }
            }
            let len = rt.length_of(io)?;
            if n + len > 9007199254740991.0 {
                return Err(rt.type_error("Invalid array length"));
            }
            let mut k = 0.0;
            while k < len {
                if let Some(v) = get_present(rt, io, k)? {
                    let key = rt.index_key(n);
                    rt.create_data_property_or_throw(a, key, v)?;
                }
                n += 1.0;
                k += 1.0;
            }
        } else {
            let key = rt.index_key(n);
            rt.create_data_property_or_throw(a, key, item)?;
            n += 1.0;
        }
    }
    set_length(rt, a, n)?;
    Ok(Value::Object(a))
}

fn copy_within(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let o = rt.to_object(this)?;
    let len = rt.length_of(o)?;
    let mut to = rt.rel_index(&arg(args, 0), len, 0.0)?;
    let mut from = rt.rel_index(&arg(args, 1), len, 0.0)?;
    let fin = rt.rel_index(&arg(args, 2), len, len)?;
    let mut count = (fin - from).min(len - to);
    let dir = if from < to && to < from + count {
        from += count - 1.0;
        to += count - 1.0;
        -1.0
    } else {
        1.0
    };
    while count > 0.0 {
        let fk = rt.index_key(from);
        let tk = rt.index_key(to);
        if rt.has_property(o, fk)? {
            let v = rt.get_o(o, fk)?;
            rt.set_o(o, tk, v)?;
        } else if !rt.delete(o, tk)? {
            return Err(rt.type_error("Cannot delete property"));
        }
        from += dir;
        to += dir;
        count -= 1.0;
    }
    Ok(Value::Object(o))
}

fn entries(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let o = rt.to_object(this)?;
    Ok(rt.new_array_iterator(Value::Object(o), IterKind::Entries))
}
fn keys(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let o = rt.to_object(this)?;
    Ok(rt.new_array_iterator(Value::Object(o), IterKind::Keys))
}
fn values(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let o = rt.to_object(this)?;
    Ok(rt.new_array_iterator(Value::Object(o), IterKind::Values))
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum Each {
    ForEach,
    Every,
    Some,
    Map,
    Filter,
}

fn each(rt: &mut Runtime, this: &Value, args: &[Value], mode: Each) -> R {
    let o = rt.to_object(this)?;
    let ov = Value::Object(o);
    let len = rt.length_of(o)?;
    let f = callback(rt, args)?;
    let t = arg(args, 1);
    let out = match mode {
        Each::Map => Some(species_create(rt, o, len)?),
        Each::Filter => Some(species_create(rt, o, 0.0)?),
        _ => None,
    };
    if let Some(a) = out {
        rt.keep(&Value::Object(a));
    }
    // When `out` is a fresh plain Array created by `new_array_len` (not exposed
    // to the callback), we can write elements directly into its dense storage
    // instead of going through `DefineOwnProperty` on every element.
    let plain_out = out.is_some_and(|a| {
        let obj = rt.heap.get(a);
        obj.extensible
            && obj.props.is_empty()
            && obj.proto == Some(rt.intr.array_proto)
            && matches!(&obj.kind, Kind::Array(ad) if ad.sparse == 0 && ad.elems.is_empty() && ad.len_writable)
    });
    if plain_out && mode == Each::Map && len <= 4_000_000.0 {
        if let Some(a) = out {
            if let Kind::Array(ad) = &mut rt.heap.get_mut(a).kind {
                ad.elems.reserve(len as usize);
            }
        }
    }
    if let Some(cb) = rt.prepare_callback(&f, &t)? {
        let loop_tbase = rt.temp_roots.len();
        let res = (|| -> R {
            let mut to = 0.0;
            let mut k = 0.0;

            // Bulk Tier-2B `OptFn` fast path for dense numeric arrays:
            // `OptFn` is pure numeric (or updates a single captured numeric env slot, without
            // allocating, mutating objects, throwing or triggering GC), so we can iterate over
            // `elems` tightly without per-element heap lookups or `CallFrame` setup.
            #[cfg(target_arch = "x86_64")]
            if let Some(of) = cb.opt_fn {
                let n = len as usize;
                let ok_out = match mode {
                    Each::Map | Each::Filter => plain_out && out.is_some(),
                    Each::ForEach | Each::Every | Each::Some => true,
                };
                // Resolve optional captured numeric env variable once before entering the tight loop.
                let env_resolved: Option<(Option<(crate::heap::EnvId, u16)>, f64)> = match of.env_slot {
                    None => Some((None, 0.0)),
                    Some((hops, slot)) => {
                        let mut e = cb.env;
                        let mut ok = true;
                        for _ in 0..hops {
                            if let Some(p) = rt.heap.env(e).parent {
                                e = p;
                            } else {
                                ok = false;
                                break;
                            }
                        }
                        if ok {
                            match rt.heap.env(e).slot(slot as usize) {
                                Some(Some(Value::Number(v))) => Some((Some((e, slot)), *v)),
                                _ => None,
                            }
                        } else {
                            None
                        }
                    }
                };
                if let Some((env_target, env_init)) = env_resolved {
                    if of.nparams <= 2
                        && ok_out
                        && (n as f64) == len
                        && rt.steps_left.is_none()
                        && rt.deadline.is_none()
                        && rt.heap.threshold > 0
                        && !rt.terminated
                    {
                        let is_dense_src = matches!(&rt.heap.get(o).kind, Kind::Array(a) if a.sparse == 0 && a.elems.len() >= n);
                        if is_dense_src {
                            let mut out_elems: Vec<Option<Value>> = if let Some(a) = out {
                                if let Kind::Array(ad) = &mut rt.heap.get_mut(a).kind {
                                    std::mem::take(&mut ad.elems)
                                } else {
                                    Vec::new()
                                }
                            } else {
                                Vec::new()
                            };
                            if mode == Each::Filter && out_elems.capacity() < (n / 2).min(1_000_000) {
                                out_elems.reserve((n / 2).min(1_000_000));
                            }
                            let mut done_idx = 0usize;
                            let mut early_ret: Option<Value> = None;
                            let mut budget: u32;
                            let mut args_buf = [0.0f64, 0.0, 0.0, env_init];
                            let mut out_f64 = 0.0f64;
                            let entry = of.entry;
                            let pass_idx = of.nparams >= 2;
                            if let Kind::Array(src) = &rt.heap.get(o).kind {
                                let slice = &src.elems[..n];
                                // Hoist `match mode` outside the per-element loop and check `rt.interrupt`
                                // once per 4096-element chunk so the inner loop has zero mode-dispatch overhead.
                                'chunk: while done_idx < n {
                                    if rt.interrupt.load(std::sync::atomic::Ordering::Relaxed) {
                                        break;
                                    }
                                    let chunk_end = (done_idx + 4096).min(n);
                                    match mode {
                                        Each::Map => {
                                            while done_idx < chunk_end {
                                                let Some(Value::Number(x0)) = slice[done_idx] else { break 'chunk };
                                                args_buf[0] = x0;
                                                if pass_idx {
                                                    args_buf[1] = done_idx as f64;
                                                }
                                                budget = 20_000_000;
                                                let tag = unsafe { entry(&mut budget, args_buf.as_mut_ptr(), &mut out_f64) };
                                                if tag == crate::jit::opt_fn::OPT_RET_DEOPT {
                                                    break 'chunk;
                                                }
                                                let v = if tag == crate::jit::opt_fn::OPT_RET_NUM {
                                                    Value::Number(out_f64)
                                                } else if tag == crate::jit::opt_fn::OPT_RET_BOOL {
                                                    Value::Bool(out_f64 != 0.0)
                                                } else {
                                                    Value::Undefined
                                                };
                                                out_elems.push(Some(v));
                                                done_idx += 1;
                                            }
                                        }
                                        Each::Filter => {
                                            while done_idx < chunk_end {
                                                let Some(Value::Number(x0)) = slice[done_idx] else { break 'chunk };
                                                args_buf[0] = x0;
                                                if pass_idx {
                                                    args_buf[1] = done_idx as f64;
                                                }
                                                budget = 20_000_000;
                                                let tag = unsafe { entry(&mut budget, args_buf.as_mut_ptr(), &mut out_f64) };
                                                if tag == crate::jit::opt_fn::OPT_RET_DEOPT {
                                                    break 'chunk;
                                                }
                                                let truthy = if tag == crate::jit::opt_fn::OPT_RET_BOOL {
                                                    out_f64 != 0.0
                                                } else if tag == crate::jit::opt_fn::OPT_RET_NUM {
                                                    out_f64 != 0.0 && !out_f64.is_nan()
                                                } else {
                                                    false
                                                };
                                                if truthy {
                                                    out_elems.push(Some(Value::Number(x0)));
                                                }
                                                done_idx += 1;
                                            }
                                        }
                                        Each::ForEach => {
                                            while done_idx < chunk_end {
                                                let Some(Value::Number(x0)) = slice[done_idx] else { break 'chunk };
                                                args_buf[0] = x0;
                                                if pass_idx {
                                                    args_buf[1] = done_idx as f64;
                                                }
                                                budget = 20_000_000;
                                                let tag = unsafe { entry(&mut budget, args_buf.as_mut_ptr(), &mut out_f64) };
                                                if tag == crate::jit::opt_fn::OPT_RET_DEOPT {
                                                    break 'chunk;
                                                }
                                                done_idx += 1;
                                            }
                                        }
                                        Each::Every => {
                                            while done_idx < chunk_end {
                                                let Some(Value::Number(x0)) = slice[done_idx] else { break 'chunk };
                                                args_buf[0] = x0;
                                                if pass_idx {
                                                    args_buf[1] = done_idx as f64;
                                                }
                                                budget = 20_000_000;
                                                let tag = unsafe { entry(&mut budget, args_buf.as_mut_ptr(), &mut out_f64) };
                                                if tag == crate::jit::opt_fn::OPT_RET_DEOPT {
                                                    break 'chunk;
                                                }
                                                let truthy = if tag == crate::jit::opt_fn::OPT_RET_BOOL {
                                                    out_f64 != 0.0
                                                } else if tag == crate::jit::opt_fn::OPT_RET_NUM {
                                                    out_f64 != 0.0 && !out_f64.is_nan()
                                                } else {
                                                    false
                                                };
                                                if !truthy {
                                                    early_ret = Some(Value::Bool(false));
                                                    done_idx += 1;
                                                    break 'chunk;
                                                }
                                                done_idx += 1;
                                            }
                                        }
                                        Each::Some => {
                                            while done_idx < chunk_end {
                                                let Some(Value::Number(x0)) = slice[done_idx] else { break 'chunk };
                                                args_buf[0] = x0;
                                                if pass_idx {
                                                    args_buf[1] = done_idx as f64;
                                                }
                                                budget = 20_000_000;
                                                let tag = unsafe { entry(&mut budget, args_buf.as_mut_ptr(), &mut out_f64) };
                                                if tag == crate::jit::opt_fn::OPT_RET_DEOPT {
                                                    break 'chunk;
                                                }
                                                let truthy = if tag == crate::jit::opt_fn::OPT_RET_BOOL {
                                                    out_f64 != 0.0
                                                } else if tag == crate::jit::opt_fn::OPT_RET_NUM {
                                                    out_f64 != 0.0 && !out_f64.is_nan()
                                                } else {
                                                    false
                                                };
                                                if truthy {
                                                    early_ret = Some(Value::Bool(true));
                                                    done_idx += 1;
                                                    break 'chunk;
                                                }
                                                done_idx += 1;
                                            }
                                        }
                                    }
                                }
                            }
                            if let Some((target_env, slot)) = env_target {
                                if let Some(s) = rt.heap.env_mut(target_env).slot_mut(slot as usize) {
                                    *s = Some(Value::Number(args_buf[3]));
                                }
                            }
                            if let Some(a) = out {
                                if let Kind::Array(ad) = &mut rt.heap.get_mut(a).kind {
                                    if mode == Each::Filter {
                                        ad.len = out_elems.len() as u32;
                                        to = ad.len as f64;
                                    }
                                    ad.elems = out_elems;
                                }
                            }
                            if let Some(v) = early_ret {
                                return Ok(v);
                            }
                            k = done_idx as f64;
                        }
                    }
                }
            }

            while k < len {
                let idx = k as usize;
                let elem = if idx as f64 == k {
                    if let Kind::Array(a) = &rt.heap.get(o).kind {
                        if a.sparse == 0 {
                            a.elems.get(idx).and_then(|s| s.clone())
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                let present = match elem {
                    Some(v) => Some(v),
                    None => get_present(rt, o, k)?,
                };
                if let Some(v) = present {
                    if mode == Each::Filter {
                        rt.keep(&v);
                        let r = rt.invoke_prepared_3(&cb, v.clone(), k, o)?;
                        if rt.to_boolean(&r) {
                            if let Some(a) = out {
                                if plain_out {
                                    if let Kind::Array(ad) = &mut rt.heap.get_mut(a).kind {
                                        ad.elems.push(Some(v));
                                        ad.len = ad.elems.len() as u32;
                                    }
                                } else {
                                    let key = rt.index_key(to);
                                    rt.create_data_property_or_throw(a, key, v)?;
                                }
                                to += 1.0;
                            }
                        }
                    } else {
                        let r = rt.invoke_prepared_3(&cb, v, k, o)?;
                        match mode {
                            Each::ForEach => {}
                            Each::Every => {
                                if !rt.to_boolean(&r) {
                                    return Ok(Value::Bool(false));
                                }
                            }
                            Each::Some => {
                                if rt.to_boolean(&r) {
                                    return Ok(Value::Bool(true));
                                }
                            }
                            Each::Map => {
                                if let Some(a) = out {
                                    if plain_out {
                                        if let Kind::Array(ad) = &mut rt.heap.get_mut(a).kind {
                                            if idx == ad.elems.len() {
                                                ad.elems.push(Some(r));
                                            } else if idx > ad.elems.len() {
                                                ad.elems.resize(idx, None);
                                                ad.elems.push(Some(r));
                                            } else {
                                                ad.elems[idx] = Some(r);
                                            }
                                        }
                                    } else {
                                        let key = rt.index_key(k);
                                        rt.create_data_property_or_throw(a, key, r)?;
                                    }
                                }
                            }
                            Each::Filter => unreachable!(),
                        }
                    }
                    if rt.temp_roots.len() > loop_tbase {
                        rt.temp_roots.truncate(loop_tbase);
                    }
                }
                k += 1.0;
            }
            Ok(match mode {
                Each::ForEach => Value::Undefined,
                Each::Every => Value::Bool(true),
                Each::Some => Value::Bool(false),
                _ => out.map(Value::Object).unwrap_or(Value::Undefined),
            })
        })();
        rt.finish_prepared_callback(cb);
        return res;
    }
    let mut to = 0.0;
    let mut k = 0.0;
    while k < len {
        let elem = {
            let idx = k as usize;
            if idx as f64 == k {
                if let Kind::Array(a) = &rt.heap.get(o).kind {
                    if a.sparse == 0 {
                        a.elems.get(idx).and_then(|s| s.clone())
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        };
        let present = match elem {
            Some(v) => Some(v),
            None => get_present(rt, o, k)?,
        };
        if let Some(v) = present {
            let r = rt.call_value(&f, &t, &[v.clone(), Value::Number(k), ov.clone()])?;
            match mode {
                Each::ForEach => {}
                Each::Every => {
                    if !rt.to_boolean(&r) {
                        return Ok(Value::Bool(false));
                    }
                }
                Each::Some => {
                    if rt.to_boolean(&r) {
                        return Ok(Value::Bool(true));
                    }
                }
                Each::Map => {
                    if let Some(a) = out {
                        if plain_out {
                            if let Kind::Array(ad) = &mut rt.heap.get_mut(a).kind {
                                let idx = k as usize;
                                if idx == ad.elems.len() {
                                    ad.elems.push(Some(r));
                                } else if idx > ad.elems.len() {
                                    ad.elems.resize(idx, None);
                                    ad.elems.push(Some(r));
                                } else {
                                    ad.elems[idx] = Some(r);
                                }
                            }
                        } else {
                            let key = rt.index_key(k);
                            rt.create_data_property_or_throw(a, key, r)?;
                        }
                    }
                }
                Each::Filter => {
                    if rt.to_boolean(&r) {
                        if let Some(a) = out {
                            if plain_out {
                                if let Kind::Array(ad) = &mut rt.heap.get_mut(a).kind {
                                    ad.elems.push(Some(v));
                                    ad.len = ad.elems.len() as u32;
                                }
                            } else {
                                let key = rt.index_key(to);
                                rt.create_data_property_or_throw(a, key, v)?;
                            }
                            to += 1.0;
                        }
                    }
                }
            }
        }
        k += 1.0;
    }
    Ok(match mode {
        Each::ForEach => Value::Undefined,
        Each::Every => Value::Bool(true),
        Each::Some => Value::Bool(false),
        _ => out.map(Value::Object).unwrap_or(Value::Undefined),
    })
}

fn every(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    each(rt, this, args, Each::Every)
}
fn some(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    each(rt, this, args, Each::Some)
}
fn for_each(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    each(rt, this, args, Each::ForEach)
}
fn map(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    each(rt, this, args, Each::Map)
}
fn filter(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    each(rt, this, args, Each::Filter)
}

fn fill(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let o = rt.to_object(this)?;
    let len = rt.length_of(o)?;
    let mut k = rt.rel_index(&arg(args, 1), len, 0.0)?;
    let fin = rt.rel_index(&arg(args, 2), len, len)?;
    let v = arg(args, 0);
    while k < fin {
        let key = rt.index_key(k);
        rt.set_o(o, key, v.clone())?;
        k += 1.0;
    }
    Ok(Value::Object(o))
}

fn find_impl(rt: &mut Runtime, this: &Value, args: &[Value], from_end: bool, want_index: bool) -> R {
    let o = rt.to_object(this)?;
    let ov = Value::Object(o);
    let len = rt.length_of(o)?;
    let f = callback(rt, args)?;
    let t = arg(args, 1);
    if let Some(cb) = rt.prepare_callback(&f, &t)? {
        let loop_tbase = rt.temp_roots.len();
        let res = (|| -> R {
            let mut i = 0.0;
            while i < len {
                let k = if from_end { len - 1.0 - i } else { i };
                let idx = k as usize;
                let v = if idx as f64 == k {
                    let elem = if let Kind::Array(a) = &rt.heap.get(o).kind {
                        if a.sparse == 0 {
                            a.elems.get(idx).and_then(|s| s.clone())
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    match elem {
                        Some(v) => v,
                        None => {
                            let key = rt.index_key(k);
                            rt.get_o(o, key)?
                        }
                    }
                } else {
                    let key = rt.index_key(k);
                    rt.get_o(o, key)?
                };
                let r = if want_index {
                    rt.invoke_prepared_3(&cb, v, k, o)?
                } else {
                    rt.keep(&v);
                    let r = rt.invoke_prepared_3(&cb, v.clone(), k, o)?;
                    if rt.to_boolean(&r) {
                        return Ok(v);
                    }
                    if rt.temp_roots.len() > loop_tbase {
                        rt.temp_roots.truncate(loop_tbase);
                    }
                    i += 1.0;
                    continue;
                };
                if rt.to_boolean(&r) {
                    return Ok(Value::Number(k));
                }
                if rt.temp_roots.len() > loop_tbase {
                    rt.temp_roots.truncate(loop_tbase);
                }
                i += 1.0;
            }
            Ok(if want_index { Value::Number(-1.0) } else { Value::Undefined })
        })();
        rt.finish_prepared_callback(cb);
        if let Ok(v) = &res {
            rt.keep(v);
        }
        return res;
    }
    let mut i = 0.0;
    while i < len {
        let k = if from_end { len - 1.0 - i } else { i };
        let key = rt.index_key(k);
        let v = rt.get_o(o, key)?;
        let r = rt.call_value(&f, &t, &[v.clone(), Value::Number(k), ov.clone()])?;
        if rt.to_boolean(&r) {
            return Ok(if want_index { Value::Number(k) } else { v });
        }
        i += 1.0;
    }
    Ok(if want_index { Value::Number(-1.0) } else { Value::Undefined })
}

fn find(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    find_impl(rt, this, args, false, false)
}
fn find_index(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    find_impl(rt, this, args, false, true)
}
fn find_last(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    find_impl(rt, this, args, true, false)
}
fn find_last_index(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    find_impl(rt, this, args, true, true)
}

fn flatten_into(rt: &mut Runtime, target: ObjId, src: ObjId, len: f64, mut ti: f64, depth: f64, mapper: Option<(&Value, &Value)>, level: u32) -> Result<f64, Value> {
    if level > 500 {
        return Err(rt.range_error("Maximum call stack size exceeded"));
    }
    let mut k = 0.0;
    while k < len {
        if let Some(mut v) = get_present(rt, src, k)? {
            if let Some((f, t)) = mapper {
                v = rt.call_value(f, t, &[v, Value::Number(k), Value::Object(src)])?;
            }
            let should = depth > 0.0 && rt.is_array(&v)?;
            if should {
                let vo = v.as_object().unwrap_or_default();
                let vlen = rt.length_of(vo)?;
                ti = flatten_into(rt, target, vo, vlen, ti, depth - 1.0, None, level + 1)?;
            } else {
                if ti >= 9007199254740991.0 {
                    return Err(rt.type_error("Invalid array length"));
                }
                let key = rt.index_key(ti);
                rt.create_data_property_or_throw(target, key, v)?;
                ti += 1.0;
            }
        }
        k += 1.0;
    }
    Ok(ti)
}

fn flat(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let o = rt.to_object(this)?;
    let len = rt.length_of(o)?;
    let d = arg(args, 0);
    let depth = if d.is_undefined() { 1.0 } else { rt.to_integer_or_inf(&d)? };
    let a = species_create(rt, o, 0.0)?;
    flatten_into(rt, a, o, len, 0.0, depth, None, 0)?;
    Ok(Value::Object(a))
}

fn flat_map(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let o = rt.to_object(this)?;
    let len = rt.length_of(o)?;
    let f = callback(rt, args)?;
    let t = arg(args, 1);
    let a = species_create(rt, o, 0.0)?;
    flatten_into(rt, a, o, len, 0.0, 1.0, Some((&f, &t)), 0)?;
    Ok(Value::Object(a))
}

fn includes(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let o = rt.to_object(this)?;
    let len = rt.length_of(o)?;
    if len == 0.0 {
        return Ok(Value::Bool(false));
    }
    let n = rt.to_integer_or_inf(&arg(args, 1))?;
    let mut k = if n >= 0.0 { n } else { (len + n).max(0.0) };
    let target = arg(args, 0);
    if is_dense(rt, o) {
        if let Kind::Array(a) = &rt.heap.get(o).kind {
            return Ok(Value::Bool(a.elems.iter().skip(k as usize).flatten().any(|v| Runtime::same_value_zero(v, &target))));
        }
    }
    while k < len {
        let key = rt.index_key(k);
        let v = rt.get_o(o, key)?;
        if Runtime::same_value_zero(&v, &target) {
            return Ok(Value::Bool(true));
        }
        k += 1.0;
    }
    Ok(Value::Bool(false))
}

fn index_of(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let o = rt.to_object(this)?;
    let len = rt.length_of(o)?;
    if len == 0.0 {
        return Ok(Value::Number(-1.0));
    }
    let n = rt.to_integer_or_inf(&arg(args, 1))?;
    let mut k = if n >= 0.0 { n } else { (len + n).max(0.0) };
    let target = arg(args, 0);
    if is_dense(rt, o) {
        if let Kind::Array(a) = &rt.heap.get(o).kind {
            let start = k as usize;
            if start >= a.elems.len() {
                return Ok(Value::Number(-1.0));
            }
            if let Value::Number(t) = target {
                if t.is_nan() {
                    return Ok(Value::Number(-1.0));
                }
                let slice = &a.elems[start..];
                for (i, slot) in slice.iter().enumerate() {
                    if let Some(Value::Number(x)) = slot {
                        if *x == t {
                            return Ok(Value::Number((start + i) as f64));
                        }
                    }
                }
                return Ok(Value::Number(-1.0));
            }
            return Ok(Value::Number(
                a.elems
                    .iter()
                    .enumerate()
                    .skip(start)
                    .find(|(_, v)| matches!(v, Some(v) if Runtime::strict_equals(v, &target)))
                    .map(|(i, _)| i as f64)
                    .unwrap_or(-1.0),
            ));
        }
    }
    while k < len {
        if let Some(v) = get_present(rt, o, k)? {
            if Runtime::strict_equals(&v, &target) {
                return Ok(Value::Number(k));
            }
        }
        k += 1.0;
    }
    Ok(Value::Number(-1.0))
}

fn last_index_of(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let o = rt.to_object(this)?;
    let len = rt.length_of(o)?;
    if len == 0.0 {
        return Ok(Value::Number(-1.0));
    }
    let n = if args.len() > 1 { rt.to_integer_or_inf(&args[1])? } else { len - 1.0 };
    let mut k = if n >= 0.0 { n.min(len - 1.0) } else { len + n };
    let target = arg(args, 0);
    while k >= 0.0 {
        if let Some(v) = get_present(rt, o, k)? {
            if Runtime::strict_equals(&v, &target) {
                return Ok(Value::Number(k));
            }
        }
        k -= 1.0;
    }
    Ok(Value::Number(-1.0))
}

fn join_impl(rt: &mut Runtime, o: ObjId, len: f64, sep: &JsStr, locale: bool) -> R {
    // Cycle guard (also bounds recursion through nested arrays).
    if rt.join_stack.contains(&o) {
        return Ok(Value::String(JsStr::empty()));
    }
    if rt.join_stack.len() > 200 {
        return Err(rt.range_error("Maximum call stack size exceeded"));
    }
    rt.join_stack.push(o);
    let r = (|| {
        if !locale && len == 0.0 {
            return Ok(Value::String(JsStr::empty()));
        }
        // Fast path for dense arrays whose elements are all strings / null / undefined / holes
        // (with no indexed properties on the prototype chain): precompute exact length and copy directly.
        if !locale && len > 0.0 && len <= u32::MAX as f64 && !proto_has_indices(rt, o) {
            let n = len as usize;
            let max_str_len = rt.max_str_len;
            let fast_res: Option<Result<JsStr, bool>> = match &rt.heap.get(o).kind {
                Kind::Array(a) if a.sparse == 0 && a.elems.len() == n => {
                    let mut total: usize = 0;
                    let mut ok = true;
                    let mut overflow = false;
                    let mut all_inline_le8 = true;
                    for elem in &a.elems {
                        match elem {
                            Some(Value::String(s)) => {
                                let slen = if let Some((il, _)) = s.as_inline_buf() {
                                    if il > 8 {
                                        all_inline_le8 = false;
                                    }
                                    il
                                } else {
                                    all_inline_le8 = false;
                                    s.len()
                                };
                                if all_inline_le8 {
                                    // `n <= u32::MAX` and each element `<= 8`, so `total` cannot overflow 64-bit `usize`.
                                    total += slen;
                                } else {
                                    match total.checked_add(slen) {
                                        Some(t) => total = t,
                                        None => {
                                            overflow = true;
                                            break;
                                        }
                                    }
                                }
                            }
                            Some(Value::Undefined | Value::Null) | None => {
                                all_inline_le8 = false;
                            }
                            _ => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if !ok {
                        None
                    } else {
                        let sep_units = sep.as_slice();
                        if !overflow {
                            match (n - 1).checked_mul(sep_units.len()).and_then(|s| total.checked_add(s)) {
                                Some(t) if t <= max_str_len => {
                                    // Reserve 8 extra `u16`s of tail slack so inline strings (`<= 8` units)
                                    // can be copied with a single 16-byte vector load/store (`movdqu`).
                                    let mut out: Vec<u16> = JsStr::take_large_u16_buf(t.saturating_add(8));
                                    let has_slack = out.capacity() >= t.saturating_add(8);
                                    // SAFETY: `t` is the exact sum of all string element lengths plus
                                    // `(n - 1) * sep_units.len()`, so `dst` writes exactly `t` elements,
                                    // and `has_slack` guarantees at least 8 `u16`s of spare capacity past `dst`.
                                    unsafe {
                                        let mut dst = out.as_mut_ptr();
                                        let sep_len = sep_units.len();
                                        if sep_len == 1 {
                                            let sep0 = *sep_units.get_unchecked(0);
                                            if let Some(Some(Value::String(s))) = a.elems.first() {
                                                if has_slack {
                                                    if let Some((slen, buf)) = s.as_inline_buf() {
                                                        if slen <= 8 {
                                                            std::ptr::copy_nonoverlapping(buf.as_ptr(), dst, 8);
                                                            dst = dst.add(slen);
                                                        } else {
                                                            std::ptr::copy_nonoverlapping(buf.as_ptr(), dst, slen);
                                                            dst = dst.add(slen);
                                                        }
                                                    } else {
                                                        let sl = s.as_slice();
                                                        let slen = sl.len();
                                                        std::ptr::copy_nonoverlapping(sl.as_ptr(), dst, slen);
                                                        dst = dst.add(slen);
                                                    }
                                                } else {
                                                    let sl = s.as_slice();
                                                    let slen = sl.len();
                                                    std::ptr::copy_nonoverlapping(sl.as_ptr(), dst, slen);
                                                    dst = dst.add(slen);
                                                }
                                            }
                                            if has_slack && all_inline_le8 {
                                                // Pass 1 proved every element is `Some(Value::String(s))` with
                                                // inline length `<= 8`, so skip per-element tag/variant checks.
                                                for elem in &a.elems[1..] {
                                                    *dst = sep0;
                                                    dst = dst.add(1);
                                                    let Some(Value::String(s)) = elem else {
                                                        std::hint::unreachable_unchecked();
                                                    };
                                                    let Some((slen, buf)) = s.as_inline_buf() else {
                                                        std::hint::unreachable_unchecked();
                                                    };
                                                    std::ptr::copy_nonoverlapping(buf.as_ptr(), dst, 8);
                                                    dst = dst.add(slen);
                                                }
                                            } else if has_slack {
                                                for elem in &a.elems[1..] {
                                                    *dst = sep0;
                                                    dst = dst.add(1);
                                                    if let Some(Value::String(s)) = elem {
                                                        if let Some((slen, buf)) = s.as_inline_buf() {
                                                            if slen <= 8 {
                                                                std::ptr::copy_nonoverlapping(buf.as_ptr(), dst, 8);
                                                                dst = dst.add(slen);
                                                            } else {
                                                                std::ptr::copy_nonoverlapping(buf.as_ptr(), dst, slen);
                                                                dst = dst.add(slen);
                                                            }
                                                        } else {
                                                            let sl = s.as_slice();
                                                            let slen = sl.len();
                                                            std::ptr::copy_nonoverlapping(sl.as_ptr(), dst, slen);
                                                            dst = dst.add(slen);
                                                        }
                                                    }
                                                }
                                            } else {
                                                for elem in &a.elems[1..] {
                                                    *dst = sep0;
                                                    dst = dst.add(1);
                                                    if let Some(Value::String(s)) = elem {
                                                        let sl = s.as_slice();
                                                        let slen = sl.len();
                                                        std::ptr::copy_nonoverlapping(sl.as_ptr(), dst, slen);
                                                        dst = dst.add(slen);
                                                    }
                                                }
                                            }
                                        } else if sep_len == 0 {
                                            if has_slack && all_inline_le8 {
                                                for elem in &a.elems {
                                                    let Some(Value::String(s)) = elem else {
                                                        std::hint::unreachable_unchecked();
                                                    };
                                                    let Some((slen, buf)) = s.as_inline_buf() else {
                                                        std::hint::unreachable_unchecked();
                                                    };
                                                    std::ptr::copy_nonoverlapping(buf.as_ptr(), dst, 8);
                                                    dst = dst.add(slen);
                                                }
                                            } else if has_slack {
                                                for elem in &a.elems {
                                                    if let Some(Value::String(s)) = elem {
                                                        if let Some((slen, buf)) = s.as_inline_buf() {
                                                            if slen <= 8 {
                                                                std::ptr::copy_nonoverlapping(buf.as_ptr(), dst, 8);
                                                                dst = dst.add(slen);
                                                            } else {
                                                                std::ptr::copy_nonoverlapping(buf.as_ptr(), dst, slen);
                                                                dst = dst.add(slen);
                                                            }
                                                        } else {
                                                            let sl = s.as_slice();
                                                            let slen = sl.len();
                                                            std::ptr::copy_nonoverlapping(sl.as_ptr(), dst, slen);
                                                            dst = dst.add(slen);
                                                        }
                                                    }
                                                }
                                            } else {
                                                for elem in &a.elems {
                                                    if let Some(Value::String(s)) = elem {
                                                        let sl = s.as_slice();
                                                        let slen = sl.len();
                                                        std::ptr::copy_nonoverlapping(sl.as_ptr(), dst, slen);
                                                        dst = dst.add(slen);
                                                    }
                                                }
                                            }
                                        } else {
                                            for (idx, elem) in a.elems.iter().enumerate() {
                                                if idx > 0 {
                                                    std::ptr::copy_nonoverlapping(sep_units.as_ptr(), dst, sep_len);
                                                    dst = dst.add(sep_len);
                                                }
                                                if let Some(Value::String(s)) = elem {
                                                    let sl = s.as_slice();
                                                    let slen = sl.len();
                                                    std::ptr::copy_nonoverlapping(sl.as_ptr(), dst, slen);
                                                    dst = dst.add(slen);
                                                }
                                            }
                                        }
                                        out.set_len(t);
                                    }
                                    Some(Ok(JsStr::from_vec_buf(out)))
                                }
                                _ => Some(Err(true)),
                            }
                        } else {
                            Some(Err(true))
                        }
                    }
                }
                _ => None,
            };
            match fast_res {
                Some(Ok(s)) => return Ok(Value::String(s)),
                Some(Err(_)) => return Err(rt.range_error("Invalid string length")),
                None => {}
            }
        }
        let mut out: Vec<u16> = Vec::new();
        let mut k = 0.0;
        while k < len {
            if k > 0.0 {
                out.extend_from_slice(sep.as_slice());
            }
            let key = rt.index_key(k);
            let v = rt.get_o(o, key)?;
            if let (Value::Number(n), false) = (&v, locale) {
                if crate::numconv::push_int_units(*n, &mut out) {
                    if out.len() > rt.max_str_len {
                        return Err(rt.range_error("Invalid string length"));
                    }
                    k += 1.0;
                    continue;
                }
            }
            if !v.is_nullish() {
                let s = if locale {
                    let lk = rt.key("toLocaleString");
                    let f = rt.get_v(&v, lk)?;
                    let r = rt.call_value(&f, &v, &[])?;
                    rt.to_js_string(&r)?
                } else {
                    rt.to_js_string(&v)?
                };
                out.extend_from_slice(s.as_slice());
            }
            if out.len() > rt.max_str_len {
                return Err(rt.range_error("Invalid string length"));
            }
            k += 1.0;
        }
        Ok(Value::String(JsStr::from_units(out)))
    })();
    rt.join_stack.pop();
    r
}

fn join(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let o = rt.to_object(this)?;
    let len = rt.length_of(o)?;
    let s = arg(args, 0);
    let sep = if s.is_undefined() { JsStr::new(",") } else { rt.to_js_string(&s)? };
    join_impl(rt, o, len, &sep, false)
}

fn to_locale_string(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let o = rt.to_object(this)?;
    let len = rt.length_of(o)?;
    join_impl(rt, o, len, &JsStr::new(","), true)
}

fn to_string(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let o = rt.to_object(this)?;
    let j = rt.get_o(o, PropKey::Atom(atoms::JOIN))?;
    if rt.is_callable(&j) {
        return rt.call_value(&j, &Value::Object(o), &[]);
    }
    super::object::to_string(rt, &Value::Object(o), &[])
}

fn pop(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let o = rt.to_object(this)?;
    if let Kind::Array(a) = &mut rt.heap.get_mut(o).kind {
        if a.sparse == 0 && a.len_writable && a.len > 0 && a.elems.len() == a.len as usize {
            if let Some(Some(v)) = a.elems.last() {
                let v = v.clone();
                a.elems.pop();
                a.len -= 1;
                return Ok(v);
            }
        }
    }
    let len = rt.length_of(o)?;
    if len == 0.0 {
        set_length(rt, o, 0.0)?;
        return Ok(Value::Undefined);
    }
    let key = rt.index_key(len - 1.0);
    let v = rt.get_o(o, key)?;
    if !rt.delete(o, key)? {
        return Err(rt.type_error("Cannot delete property"));
    }
    set_length(rt, o, len - 1.0)?;
    Ok(v)
}

pub(crate) fn push(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let o = rt.to_object(this)?;
    if !proto_has_indices(rt, o) {
        let obj = rt.heap.get_mut(o);
        let ext = obj.extensible;
        if let Kind::Array(a) = &mut obj.kind {
            if ext && a.sparse == 0 && a.len_writable && a.elems.len() == a.len as usize && (a.len as usize + args.len()) < u32::MAX as usize {
                a.elems.extend(args.iter().cloned().map(Some));
                a.len = a.elems.len() as u32;
                let n = a.len;
                rt.charge(args.len() * 16);
                if rt.terminated {
                    return Err(Value::Undefined);
                }
                return Ok(Value::Number(n as f64));
            }
        }
    }
    let mut len = rt.length_of(o)?;
    if len + args.len() as f64 > 9007199254740991.0 {
        return Err(rt.type_error("Pushing elements past 2^53-1"));
    }
    for v in args {
        let key = rt.index_key(len);
        rt.set_o(o, key, v.clone())?;
        len += 1.0;
    }
    set_length(rt, o, len)?;
    Ok(Value::Number(len))
}

fn reduce_impl(rt: &mut Runtime, this: &Value, args: &[Value], right: bool) -> R {
    let o = rt.to_object(this)?;
    let ov = Value::Object(o);
    let len = rt.length_of(o)?;
    let f = callback(rt, args)?;
    let mut i = 0.0;
    let mut acc = None;
    if args.len() >= 2 {
        acc = Some(args[1].clone());
    } else {
        while i < len {
            let k = if right { len - 1.0 - i } else { i };
            i += 1.0;
            if let Some(v) = get_present(rt, o, k)? {
                acc = Some(v);
                break;
            }
        }
    }
    let mut acc = match acc {
        Some(a) => a,
        None => return Err(rt.type_error("Reduce of empty array with no initial value")),
    };
    if let Some(cb) = rt.prepare_callback(&f, &Value::Undefined)? {
        let loop_tbase = rt.temp_roots.len();
        let res = (|| -> R {
            // Bulk Tier-2B `OptFn` fast path for dense numeric `reduce`/`reduceRight`.
            #[cfg(target_arch = "x86_64")]
            if let (Some(of), &Value::Number(mut acc_f64)) = (cb.opt_fn, &acc) {
                let n = len as usize;
                let start_i = i as usize;
                if of.env_slot.is_none()
                    && of.nparams <= 3
                    && (n as f64) == len
                    && (start_i as f64) == i
                    && rt.steps_left.is_none()
                    && rt.deadline.is_none()
                    && rt.heap.threshold > 0
                    && !rt.terminated
                {
                    let mut done_i = start_i;
                    let mut budget: u32;
                    let mut args_buf = [0.0f64; 4];
                    let mut out_f64 = 0.0f64;
                    let entry = of.entry;
                    if let Kind::Array(src) = &rt.heap.get(o).kind {
                        if src.sparse == 0 && src.elems.len() >= n {
                            let slice = &src.elems[..n];
                            let pass_idx = of.nparams >= 3;
                            'chunk: while done_i < n {
                                if rt.interrupt.load(std::sync::atomic::Ordering::Relaxed) {
                                    break;
                                }
                                let chunk_end = (done_i + 4096).min(n);
                                while done_i < chunk_end {
                                    let idx = if right { n - 1 - done_i } else { done_i };
                                    let Some(Value::Number(x)) = slice[idx] else { break 'chunk };
                                    args_buf[0] = acc_f64;
                                    args_buf[1] = x;
                                    if pass_idx {
                                        args_buf[2] = idx as f64;
                                    }
                                    budget = 20_000_000;
                                    let tag = unsafe { entry(&mut budget, args_buf.as_mut_ptr(), &mut out_f64) };
                                    if tag != crate::jit::opt_fn::OPT_RET_NUM {
                                        break 'chunk;
                                    }
                                    acc_f64 = out_f64;
                                    done_i += 1;
                                }
                            }
                        }
                    }
                    if done_i > start_i {
                        acc = Value::Number(acc_f64);
                        i = done_i as f64;
                    }
                }
            }

            while i < len {
                let k = if right { len - 1.0 - i } else { i };
                let idx = k as usize;
                let elem = if idx as f64 == k {
                    if let Kind::Array(a) = &rt.heap.get(o).kind {
                        if a.sparse == 0 {
                            a.elems.get(idx).and_then(|s| s.clone())
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                let present = match elem {
                    Some(v) => Some(v),
                    None => {
                        rt.keep(&acc);
                        get_present(rt, o, k)?
                    }
                };
                if let Some(v) = present {
                    acc = rt.invoke_prepared_4(&cb, acc, v, k, o)?;
                    if rt.temp_roots.len() > loop_tbase {
                        rt.temp_roots.truncate(loop_tbase);
                    }
                }
                i += 1.0;
            }
            Ok(acc)
        })();
        rt.finish_prepared_callback(cb);
        if let Ok(v) = &res {
            rt.keep(v);
        }
        return res;
    }
    while i < len {
        let k = if right { len - 1.0 - i } else { i };
        let elem = {
            let idx = k as usize;
            if idx as f64 == k {
                if let Kind::Array(a) = &rt.heap.get(o).kind {
                    if a.sparse == 0 {
                        a.elems.get(idx).and_then(|s| s.clone())
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        };
        let present = match elem {
            Some(v) => Some(v),
            None => get_present(rt, o, k)?,
        };
        if let Some(v) = present {
            acc = rt.call_value(&f, &Value::Undefined, &[acc, v, Value::Number(k), ov.clone()])?;
        }
        i += 1.0;
    }
    Ok(acc)
}

fn reduce(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    reduce_impl(rt, this, args, false)
}
fn reduce_right(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    reduce_impl(rt, this, args, true)
}

fn reverse(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let o = rt.to_object(this)?;
    if is_dense(rt, o) {
        if let Kind::Array(a) = &mut rt.heap.get_mut(o).kind {
            a.elems.reverse();
            return Ok(Value::Object(o));
        }
    }
    let len = rt.length_of(o)?;
    let mid = (len / 2.0).floor();
    let mut lower = 0.0;
    while lower != mid {
        let upper = len - lower - 1.0;
        let lk = rt.index_key(lower);
        let uk = rt.index_key(upper);
        let le = rt.has_property(o, lk)?;
        let lv = if le { rt.get_o(o, lk)? } else { Value::Undefined };
        let ue = rt.has_property(o, uk)?;
        let uv = if ue { rt.get_o(o, uk)? } else { Value::Undefined };
        match (le, ue) {
            (true, true) => {
                rt.set_o(o, lk, uv)?;
                rt.set_o(o, uk, lv)?;
            }
            (false, true) => {
                rt.set_o(o, lk, uv)?;
                if !rt.delete(o, uk)? {
                    return Err(rt.type_error("Cannot delete property"));
                }
            }
            (true, false) => {
                if !rt.delete(o, lk)? {
                    return Err(rt.type_error("Cannot delete property"));
                }
                rt.set_o(o, uk, lv)?;
            }
            (false, false) => {}
        }
        lower += 1.0;
    }
    Ok(Value::Object(o))
}

fn shift(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let o = rt.to_object(this)?;
    if is_dense(rt, o) {
        if let Kind::Array(a) = &mut rt.heap.get_mut(o).kind {
            if a.len_writable && !a.elems.is_empty() {
                let v = a.elems.remove(0).unwrap_or(Value::Undefined);
                a.len -= 1;
                return Ok(v);
            }
        }
    }
    let len = rt.length_of(o)?;
    if len == 0.0 {
        set_length(rt, o, 0.0)?;
        return Ok(Value::Undefined);
    }
    let first = rt.get_o(o, PropKey::Index(0))?;
    let mut k = 1.0;
    while k < len {
        let from = rt.index_key(k);
        let to = rt.index_key(k - 1.0);
        if rt.has_property(o, from)? {
            let v = rt.get_o(o, from)?;
            rt.set_o(o, to, v)?;
        } else if !rt.delete(o, to)? {
            return Err(rt.type_error("Cannot delete property"));
        }
        k += 1.0;
    }
    let last = rt.index_key(len - 1.0);
    if !rt.delete(o, last)? {
        return Err(rt.type_error("Cannot delete property"));
    }
    set_length(rt, o, len - 1.0)?;
    Ok(first)
}

fn slice(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    // Ultra-fast path for dense plain `Array.prototype.slice` with numeric/undefined indices.
    if let Value::Object(o) = *this {
        let fast_indices = match (args.first(), args.get(1)) {
            (None | Some(Value::Undefined) | Some(Value::Number(_)), None | Some(Value::Undefined) | Some(Value::Number(_))) => true,
            _ => false,
        };
        if fast_indices && is_dense(rt, o) {
            let obj = rt.heap.get(o);
            if obj.proto == Some(rt.intr.array_proto) && obj.props.is_empty() && !obj.has_host_hooks {
                let ap = rt.heap.get(rt.intr.array_proto);
                let species_ok = matches!(ap.props.get(PropKey::Atom(atoms::CONSTRUCTOR)), Some(Prop { slot: Slot::Data(Value::Object(co)), .. }) if *co == rt.intr.array_ctor)
                    && matches!(rt.heap.get(rt.intr.array_ctor).props.get(PropKey::Sym(sym::SPECIES)), Some(Prop { slot: Slot::Accessor { .. }, .. }));
                if species_ok {
                    let len = match &obj.kind {
                        Kind::Array(a) => a.len as f64,
                        _ => unreachable!(),
                    };
                    let k = rt.rel_index(&arg(args, 0), len, 0.0)? as usize;
                    let fin = rt.rel_index(&arg(args, 1), len, len)? as usize;
                    let part: Vec<Option<Value>> = match &rt.heap.get(o).kind {
                        Kind::Array(src) => {
                            let s = k.min(src.elems.len());
                            let e = fin.max(k).min(src.elems.len());
                            src.elems[s..e].to_vec()
                        }
                        _ => Vec::new(),
                    };
                    let p = rt.intr.array_proto;
                    let ad = ArrayData { len: part.len() as u32, elems: part, len_writable: true, sparse: 0 };
                    let a = rt.heap.alloc(Object::new(Some(p), Kind::Array(ad)));
                    return Ok(Value::Object(a));
                }
            }
        }
    }
    let o = rt.to_object(this)?;
    let len = rt.length_of(o)?;
    let mut k = rt.rel_index(&arg(args, 0), len, 0.0)?;
    let fin = rt.rel_index(&arg(args, 1), len, len)?;
    let count = (fin - k).max(0.0);
    let a = species_create(rt, o, count)?;
    let plain = rt.heap.get(a).proto == Some(rt.intr.array_proto) && matches!(&rt.heap.get(a).kind, Kind::Array(ad) if ad.elems.is_empty() && ad.sparse == 0);
    if plain && is_dense(rt, o) && rt.length_of(o)? == len {
        let part: Vec<Option<Value>> = match &rt.heap.get(o).kind {
            Kind::Array(src) => src.elems[(k as usize).min(src.elems.len())..(fin.max(k) as usize).min(src.elems.len())].to_vec(),
            _ => Vec::new(),
        };
        if let Kind::Array(ad) = &mut rt.heap.get_mut(a).kind {
            ad.len = part.len() as u32;
            ad.elems = part;
        }
        return Ok(Value::Object(a));
    }
    let mut n = 0.0;
    while k < fin {
        if let Some(v) = get_present(rt, o, k)? {
            let key = rt.index_key(n);
            rt.create_data_property_or_throw(a, key, v)?;
        }
        k += 1.0;
        n += 1.0;
    }
    set_length(rt, a, n)?;
    Ok(Value::Object(a))
}

/// Stable merge sort with a fallible comparator (`less(a, b)`: a must come after b).
fn merge_sort(rt: &mut Runtime, v: Vec<Value>, cmp: &mut dyn FnMut(&mut Runtime, &Value, &Value) -> Result<bool, Value>) -> Result<Vec<Value>, Value> {
    let n = v.len();
    let mut src = v;
    let mut dst = src.clone();
    let mut width = 1;
    // Insertion sort small runs first.
    const RUN: usize = 8;
    let mut start = 0;
    while start < n {
        let end = (start + RUN).min(n);
        for i in start + 1..end {
            let mut j = i;
            while j > start && cmp(rt, &src[j - 1], &src[j])? {
                src.swap(j - 1, j);
                j -= 1;
            }
        }
        start = end;
    }
    width *= RUN;
    while width < n {
        let mut i = 0;
        while i < n {
            let mid = (i + width).min(n);
            let hi = (i + 2 * width).min(n);
            let (mut a, mut b, mut k) = (i, mid, i);
            while a < mid && b < hi {
                // Take from the right only if strictly smaller (stability).
                if cmp(rt, &src[a], &src[b])? {
                    dst[k] = src[b].clone();
                    b += 1;
                } else {
                    dst[k] = src[a].clone();
                    a += 1;
                }
                k += 1;
            }
            while a < mid {
                dst[k] = src[a].clone();
                a += 1;
                k += 1;
            }
            while b < hi {
                dst[k] = src[b].clone();
                b += 1;
                k += 1;
            }
            i += 2 * width;
        }
        std::mem::swap(&mut src, &mut dst);
        width *= 2;
    }
    Ok(src)
}

/// SortIndexedProperties + comparison (§23.1.3.30.1): sorted values, undefineds last.
pub(crate) fn sort_values(rt: &mut Runtime, items: Vec<Value>, comparefn: &Value) -> Result<Vec<Value>, Value> {
    let mut undef = 0;
    let mut vals = Vec::with_capacity(items.len());
    for v in items {
        if v.is_undefined() {
            undef += 1;
        } else {
            vals.push(v);
        }
    }
    let mut sorted = if comparefn.is_undefined() {
        // Default order: by string value. All numbers / all strings need no conversion calls.
        if vals.iter().all(|v| v.is_string()) {
            let mut keyed: Vec<(JsStr, Value)> = vals.into_iter().map(|v| (if let Value::String(s) = &v { s.clone() } else { JsStr::empty() }, v)).collect();
            keyed.sort_by(|a, b| a.0.as_slice().cmp(b.0.as_slice()));
            keyed.into_iter().map(|x| x.1).collect()
        } else {
            let mut keyed = Vec::with_capacity(vals.len());
            for v in vals {
                let s = rt.to_js_string(&v)?;
                keyed.push((s, v));
            }
            keyed.sort_by(|a, b| a.0.as_slice().cmp(b.0.as_slice()));
            keyed.into_iter().map(|x| x.1).collect()
        }
    } else {
        let f = comparefn.clone();
        let mut cmp = |rt: &mut Runtime, a: &Value, b: &Value| -> Result<bool, Value> {
            let r = rt.call_value(&f, &Value::Undefined, &[a.clone(), b.clone()])?;
            let n = match r {
                Value::Number(n) => n,
                other => rt.to_num(&other)?,
            };
            Ok(n > 0.0)
        };
        merge_sort(rt, vals, &mut cmp)?
    };
    for _ in 0..undef {
        sorted.push(Value::Undefined);
    }
    Ok(sorted)
}

fn sort(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let f = arg(args, 0);
    if !f.is_undefined() && !rt.is_callable(&f) {
        return Err(rt.type_error("The comparison function must be either a function or undefined"));
    }
    let o = rt.to_object(this)?;
    let len = rt.length_of(o)?;
    let mut items = Vec::new();
    let mut k = 0.0;
    while k < len {
        if let Some(v) = get_present(rt, o, k)? {
            items.push(v);
        }
        k += 1.0;
    }
    let count = items.len() as f64;
    let sorted = sort_values(rt, items, &f)?;
    let mut j = 0.0;
    for v in sorted {
        let key = rt.index_key(j);
        rt.set_o(o, key, v)?;
        j += 1.0;
    }
    // Holes move to the end.
    let mut k = count;
    while k < len {
        let key = rt.index_key(k);
        if !rt.delete(o, key)? {
            return Err(rt.type_error("Cannot delete property"));
        }
        k += 1.0;
    }
    Ok(Value::Object(o))
}

fn splice(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let o = rt.to_object(this)?;
    let len = rt.length_of(o)?;
    let start = rt.rel_index(&arg(args, 0), len, 0.0)?;
    let del = if args.is_empty() {
        0.0
    } else if args.len() == 1 {
        len - start
    } else {
        let d = rt.to_integer_or_inf(&args[1])?;
        d.clamp(0.0, len - start)
    };
    let items: &[Value] = if args.len() > 2 { &args[2..] } else { &[] };
    let ic = items.len() as f64;
    if len + ic - del > 9007199254740991.0 {
        return Err(rt.type_error("Invalid array length"));
    }
    let a = species_create(rt, o, del)?;
    let plain = rt.heap.get(a).proto == Some(rt.intr.array_proto) && matches!(&rt.heap.get(a).kind, Kind::Array(ad) if ad.elems.is_empty() && ad.sparse == 0);
    // The fast path only while the array is as long as it was measured: a
    // valueOf among the arguments may have shortened it.
    let len_writable = matches!(&rt.heap.get(o).kind, Kind::Array(src) if src.len_writable && src.elems.len() as f64 == len && f64::from(src.len) == len);
    if plain && len_writable && is_dense(rt, o) && rt.heap.get(o).extensible && a != o {
        let removed: Vec<Option<Value>> = match &mut rt.heap.get_mut(o).kind {
            Kind::Array(src) => {
                let s = start as usize;
                let e = (start + del) as usize;
                let r: Vec<Option<Value>> = src.elems.splice(s..e, items.iter().cloned().map(Some)).collect();
                src.len = src.elems.len() as u32;
                r
            }
            _ => Vec::new(),
        };
        if let Kind::Array(ad) = &mut rt.heap.get_mut(a).kind {
            ad.len = removed.len() as u32;
            ad.elems = removed;
        }
        return Ok(Value::Object(a));
    }
    let mut k = 0.0;
    while k < del {
        if let Some(v) = get_present(rt, o, start + k)? {
            let key = rt.index_key(k);
            rt.create_data_property_or_throw(a, key, v)?;
        }
        k += 1.0;
    }
    set_length(rt, a, del)?;
    if ic < del {
        let mut k = start;
        while k < len - del {
            let from = rt.index_key(k + del);
            let to = rt.index_key(k + ic);
            if rt.has_property(o, from)? {
                let v = rt.get_o(o, from)?;
                rt.set_o(o, to, v)?;
            } else if !rt.delete(o, to)? {
                return Err(rt.type_error("Cannot delete property"));
            }
            k += 1.0;
        }
        let mut k = len;
        while k > len - del + ic {
            let key = rt.index_key(k - 1.0);
            if !rt.delete(o, key)? {
                return Err(rt.type_error("Cannot delete property"));
            }
            k -= 1.0;
        }
    } else if ic > del {
        let mut k = len - del;
        while k > start {
            let from = rt.index_key(k + del - 1.0);
            let to = rt.index_key(k + ic - 1.0);
            if rt.has_property(o, from)? {
                let v = rt.get_o(o, from)?;
                rt.set_o(o, to, v)?;
            } else if !rt.delete(o, to)? {
                return Err(rt.type_error("Cannot delete property"));
            }
            k -= 1.0;
        }
    }
    for (i, v) in items.iter().enumerate() {
        let key = rt.index_key(start + i as f64);
        rt.set_o(o, key, v.clone())?;
    }
    set_length(rt, o, len - del + ic)?;
    Ok(Value::Object(a))
}

fn unshift(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let o = rt.to_object(this)?;
    if is_dense(rt, o) && rt.heap.get(o).extensible && !proto_has_indices(rt, o) {
        if let Kind::Array(a) = &mut rt.heap.get_mut(o).kind {
            if a.len_writable && (a.len as usize + args.len()) < u32::MAX as usize {
                a.elems.splice(0..0, args.iter().cloned().map(Some));
                a.len = a.elems.len() as u32;
                return Ok(Value::Number(a.len as f64));
            }
        }
    }
    let len = rt.length_of(o)?;
    let n = args.len() as f64;
    if n > 0.0 {
        if len + n > 9007199254740991.0 {
            return Err(rt.type_error("Invalid array length"));
        }
        let mut k = len;
        while k > 0.0 {
            let from = rt.index_key(k - 1.0);
            let to = rt.index_key(k + n - 1.0);
            if rt.has_property(o, from)? {
                let v = rt.get_o(o, from)?;
                rt.set_o(o, to, v)?;
            } else if !rt.delete(o, to)? {
                return Err(rt.type_error("Cannot delete property"));
            }
            k -= 1.0;
        }
        for (i, v) in args.iter().enumerate() {
            rt.set_o(o, PropKey::Index(i as u32), v.clone())?;
        }
    }
    set_length(rt, o, len + n)?;
    Ok(Value::Number(len + n))
}

fn snapshot(rt: &mut Runtime, o: ObjId) -> Result<Vec<Value>, Value> {
    if let Some(v) = dense_vec(rt, o) {
        return Ok(v);
    }
    let len = rt.length_of(o)?;
    if len > 4294967295.0 {
        return Err(rt.range_error("Invalid array length"));
    }
    let mut out = Vec::new();
    let mut k = 0.0;
    while k < len {
        let key = rt.index_key(k);
        out.push(rt.get_o(o, key)?);
        k += 1.0;
    }
    Ok(out)
}

fn to_reversed(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let o = rt.to_object(this)?;
    if let Some(mut v) = dense_vec(rt, o) {
        v.reverse();
        return Ok(Value::Object(rt.new_array_from(v)));
    }
    let len = rt.length_of(o)?;
    if len > 4294967295.0 {
        return Err(rt.range_error("Invalid array length"));
    }
    let mut out = Vec::with_capacity((len as usize).min(1024));
    let mut k = 0.0;
    while k < len {
        let from_key = rt.index_key(len - k - 1.0);
        out.push(rt.get_o(o, from_key)?);
        k += 1.0;
    }
    Ok(Value::Object(rt.new_array_from(out)))
}

fn to_sorted(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let f = arg(args, 0);
    if !f.is_undefined() && !rt.is_callable(&f) {
        return Err(rt.type_error("The comparison function must be either a function or undefined"));
    }
    let o = rt.to_object(this)?;
    let v = snapshot(rt, o)?;
    let sorted = sort_values(rt, v, &f)?;
    Ok(Value::Object(rt.new_array_from(sorted)))
}

fn to_spliced(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let o = rt.to_object(this)?;
    let len = rt.length_of(o)?;
    let start = rt.rel_index(&arg(args, 0), len, 0.0)?;
    let del = if args.is_empty() {
        0.0
    } else if args.len() == 1 {
        len - start
    } else {
        let d = rt.to_integer_or_inf(&args[1])?;
        d.clamp(0.0, len - start)
    };
    let items: &[Value] = if args.len() > 2 { &args[2..] } else { &[] };
    let new_len = len + items.len() as f64 - del;
    if new_len > 9007199254740991.0 {
        return Err(rt.type_error("Invalid array length"));
    }
    if new_len > 4294967295.0 {
        return Err(rt.range_error("Invalid array length"));
    }
    let mut out = Vec::with_capacity((new_len as usize).min(1024));
    let mut k = 0.0;
    while k < start {
        let key = rt.index_key(k);
        out.push(rt.get_o(o, key)?);
        k += 1.0;
    }
    out.extend(items.iter().cloned());
    let mut r = start + del;
    while r < len {
        let key = rt.index_key(r);
        out.push(rt.get_o(o, key)?);
        r += 1.0;
    }
    Ok(Value::Object(rt.new_array_from(out)))
}

fn with(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let o = rt.to_object(this)?;
    let len = rt.length_of(o)?;
    let rel = rt.to_integer_or_inf(&arg(args, 0))?;
    let idx = if rel >= 0.0 { rel } else { len + rel };
    if idx < 0.0 || idx >= len {
        return Err(rt.range_error("Invalid index"));
    }
    if len > 4294967295.0 {
        return Err(rt.range_error("Invalid array length"));
    }
    let val = arg(args, 1);
    if let Some(mut v) = dense_vec(rt, o) {
        if let Some(slot) = v.get_mut(idx as usize) {
            *slot = val;
        }
        return Ok(Value::Object(rt.new_array_from(v)));
    }
    let mut out = Vec::with_capacity((len as usize).min(1024));
    let mut k = 0.0;
    while k < len {
        let from_val = if k == idx {
            val.clone()
        } else {
            let key = rt.index_key(k);
            rt.get_o(o, key)?
        };
        out.push(from_val);
        k += 1.0;
    }
    Ok(Value::Object(rt.new_array_from(out)))
}
