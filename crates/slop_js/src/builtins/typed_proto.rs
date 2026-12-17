//! %TypedArray%.prototype methods (§23.2.3) and the typed-array creation
//! abstract operations they share (TypedArraySpeciesCreate,
//! TypedArrayCreateFromConstructor, §23.2.4). Each method validates its
//! receiver (ValidateTypedArray) and uses the internal length, never the
//! `length` property; element reads after user code ran see a detached or
//! shrunk buffer as `undefined`.

use super::{R, arg, elem_size, is_big, kind_index, this_ta, this_ta_raw};
use crate::heap::*;
use crate::interner::sym;
use crate::interp::Runtime;
use crate::value::{JsStr, ObjId, PropKey, Value};
use std::cmp::Ordering;

pub(super) fn init(rt: &mut Runtime, tap: ObjId, tac: ObjId) {
    rt.def_fn(tac, "from", 1, ta_from);
    rt.def_fn(tac, "of", 0, ta_of);
    let methods: [(&str, u32, crate::heap::NativeFnPtr); 30] = [
        ("at", 1, ta_at),
        ("copyWithin", 2, ta_copy_within),
        ("entries", 0, ta_entries),
        ("every", 1, ta_every),
        ("fill", 1, ta_fill),
        ("filter", 1, ta_filter),
        ("find", 1, ta_find),
        ("findIndex", 1, ta_find_index),
        ("findLast", 1, ta_find_last),
        ("findLastIndex", 1, ta_find_last_index),
        ("forEach", 1, ta_for_each),
        ("includes", 1, ta_includes),
        ("indexOf", 1, ta_index_of),
        ("join", 1, ta_join),
        ("keys", 0, ta_keys),
        ("lastIndexOf", 1, ta_last_index_of),
        ("map", 1, ta_map),
        ("reduce", 1, ta_reduce),
        ("reduceRight", 1, ta_reduce_right),
        ("reverse", 0, ta_reverse),
        ("set", 1, ta_set),
        ("slice", 2, ta_slice),
        ("some", 1, ta_some),
        ("sort", 1, ta_sort),
        ("subarray", 2, ta_subarray),
        ("toLocaleString", 0, ta_to_locale_string),
        ("toReversed", 0, ta_to_reversed),
        ("toSorted", 1, ta_to_sorted),
        ("with", 2, ta_with),
        ("values", 0, ta_values),
    ];
    for (name, n, f) in methods {
        let v = rt.def_fn(tap, name, n, f);
        if name == "values" {
            rt.raw_set(tap, PropKey::Sym(sym::ITERATOR), Value::Object(v), WC);
        }
    }
    // %TypedArray%.prototype.toString is the same function object as Array.prototype.toString.
    let ap = rt.intr.array_proto;
    if let Ok(f) = rt.get_str(ap, "toString") {
        rt.def_val(tap, "toString", f, WC);
    }
}

fn kind_of(rt: &Runtime, o: ObjId) -> TaKind {
    match &rt.heap.get(o).kind {
        Kind::TypedArray(t) => t.kind,
        _ => TaKind::U8,
    }
}

/// Get(O, k) on a typed array: `undefined` past the current end.
fn elem(rt: &Runtime, o: ObjId, k: usize) -> Value {
    rt.typed_get(o, k).unwrap_or(Value::Undefined)
}

/// TypedArraySetElement: converts, then writes if the index is still valid.
fn set_elem(rt: &mut Runtime, o: ObjId, k: usize, v: &Value) -> Result<(), Value> {
    let n = rt.typed_coerce(o, v)?;
    rt.typed_set(o, k, &n);
    Ok(())
}

fn callback(rt: &mut Runtime, args: &[Value]) -> Result<Value, Value> {
    let f = arg(args, 0);
    if !rt.is_callable(&f) {
        let d = rt.describe(&f);
        return Err(rt.type_error(&format!("{d} is not a function")));
    }
    Ok(f)
}

/// TypedArrayCreateFromConstructor (§23.2.4.2).
fn create_from_ctor(rt: &mut Runtime, c: &Value, args: &[Value]) -> Result<ObjId, Value> {
    let v = rt.construct_value(c, args, None)?;
    let o = match v {
        Value::Object(o) if matches!(rt.heap.get(o).kind, Kind::TypedArray(_)) => o,
        _ => return Err(rt.type_error("the constructor did not return a typed array")),
    };
    let len = rt.typed_validate(o)?;
    if let [Value::Number(n)] = args {
        if (len as f64) < *n {
            return Err(rt.type_error("the constructor returned a typed array that is too short"));
        }
    }
    Ok(o)
}

/// TypedArraySpeciesCreate (§23.2.4.1).
fn species_create(rt: &mut Runtime, o: ObjId, args: &[Value]) -> Result<ObjId, Value> {
    let kind = kind_of(rt, o);
    let default = rt.intr.typed_ctors[kind_index(kind)];
    let c = rt.species_constructor(o, default)?;
    if let ([Value::Number(n)], Value::Object(co)) = (args, &c) {
        if *co == default {
            return rt.new_typed(kind, *n as usize);
        }
    }
    let r = create_from_ctor(rt, &c, args)?;
    if is_big(kind_of(rt, r)) != is_big(kind) {
        return Err(rt.type_error("the species constructor made a typed array of another content type"));
    }
    Ok(r)
}

fn ta_from(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let c = this.clone();
    if !rt.is_constructor(&c) {
        return Err(rt.type_error("TypedArray.from: this is not a constructor"));
    }
    let mapfn = arg(args, 1);
    let mapping = !mapfn.is_undefined();
    if mapping && !rt.is_callable(&mapfn) {
        return Err(rt.type_error("TypedArray.from: mapper is not a function"));
    }
    let this_arg = arg(args, 2);
    let src = arg(args, 0);
    let using_iter = if src.is_nullish() { None } else { rt.get_method(&src, PropKey::Sym(sym::ITERATOR))? };
    if let Some(m) = using_iter {
        let rec = rt.get_iterator_from_method(&src, &m)?;
        let mut values = Vec::new();
        while let Some(x) = rt.iter_step(rec)? {
            values.push(x);
        }
        let t = create_from_ctor(rt, &c, &[Value::Number(values.len() as f64)])?;
        for (k, v) in values.into_iter().enumerate() {
            let v = if mapping { rt.call_value(&mapfn, &this_arg, &[v, Value::Number(k as f64)])? } else { v };
            set_elem(rt, t, k, &v)?;
        }
        return Ok(Value::Object(t));
    }
    let so = rt.to_object(&src)?;
    let len = rt.length_of(so)?;
    let t = create_from_ctor(rt, &c, &[Value::Number(len)])?;
    let mut k = 0.0;
    while k < len {
        let key = rt.index_key(k);
        let v = rt.get_o(so, key)?;
        let v = if mapping { rt.call_value(&mapfn, &this_arg, &[v, Value::Number(k)])? } else { v };
        set_elem(rt, t, k as usize, &v)?;
        k += 1.0;
    }
    Ok(Value::Object(t))
}

fn ta_of(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    if !rt.is_constructor(this) {
        return Err(rt.type_error("TypedArray.of: this is not a constructor"));
    }
    let t = create_from_ctor(rt, this, &[Value::Number(args.len() as f64)])?;
    for (k, v) in args.iter().enumerate() {
        set_elem(rt, t, k, v)?;
    }
    Ok(Value::Object(t))
}

fn ta_at(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let (o, _, _, _, len) = this_ta(rt, this)?;
    let rel = rt.to_integer_or_inf(&arg(args, 0))?;
    let k = if rel >= 0.0 { rel } else { len as f64 + rel };
    if k < 0.0 || k >= len as f64 {
        return Ok(Value::Undefined);
    }
    Ok(elem(rt, o, k as usize))
}

fn ta_copy_within(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let (o, kind, buf, off, len) = this_ta(rt, this)?;
    let lenf = len as f64;
    let to = rt.rel_index(&arg(args, 0), lenf, 0.0)?;
    let from = rt.rel_index(&arg(args, 1), lenf, 0.0)?;
    let fin = rt.rel_index(&arg(args, 2), lenf, lenf)?;
    let count = (fin - from).min(lenf - to);
    if count > 0.0 {
        let len = match rt.typed_view_len(o) {
            Some(n) => n as f64,
            None => return Err(rt.type_error("Cannot perform this operation on a detached or out-of-bounds TypedArray")),
        };
        let count = count.min(len - from).min(len - to);
        if count > 0.0 {
            let es = elem_size(kind);
            let (to, from, count) = (to as usize * es + off, from as usize * es + off, count as usize * es);
            if let Kind::ArrayBuffer(b) = &mut rt.heap.get_mut(buf).kind {
                b.copy_within(from, to, count);
            }
        }
    }
    Ok(this.clone())
}

fn ta_entries(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    this_ta(rt, this)?;
    Ok(rt.new_array_iterator(this.clone(), IterKind::Entries))
}
fn ta_keys(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    this_ta(rt, this)?;
    Ok(rt.new_array_iterator(this.clone(), IterKind::Keys))
}
fn ta_values(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    this_ta(rt, this)?;
    Ok(rt.new_array_iterator(this.clone(), IterKind::Values))
}

/// Calls the predicate on each element in order (or reverse); returns the
/// first index and value for which `stop(result)` holds.
fn scan(rt: &mut Runtime, this: &Value, args: &[Value], rev: bool, stop: bool) -> Result<Option<(usize, Value)>, Value> {
    let (o, _, _, _, len) = this_ta(rt, this)?;
    let f = callback(rt, args)?;
    let this_arg = arg(args, 1);
    for i in 0..len {
        let k = if rev { len - 1 - i } else { i };
        let v = elem(rt, o, k);
        let r = rt.call_value(&f, &this_arg, &[v.clone(), Value::Number(k as f64), this.clone()])?;
        if rt.to_boolean(&r) == stop {
            return Ok(Some((k, v)));
        }
    }
    Ok(None)
}

fn ta_every(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    Ok(Value::Bool(scan(rt, this, args, false, false)?.is_none()))
}
fn ta_some(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    Ok(Value::Bool(scan(rt, this, args, false, true)?.is_some()))
}
fn ta_find(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    Ok(scan(rt, this, args, false, true)?.map(|x| x.1).unwrap_or(Value::Undefined))
}
fn ta_find_last(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    Ok(scan(rt, this, args, true, true)?.map(|x| x.1).unwrap_or(Value::Undefined))
}
fn ta_find_index(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    Ok(Value::Number(scan(rt, this, args, false, true)?.map(|x| x.0 as f64).unwrap_or(-1.0)))
}
fn ta_find_last_index(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    Ok(Value::Number(scan(rt, this, args, true, true)?.map(|x| x.0 as f64).unwrap_or(-1.0)))
}
fn ta_for_each(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let (o, _, _, _, len) = this_ta(rt, this)?;
    let f = callback(rt, args)?;
    let this_arg = arg(args, 1);
    for k in 0..len {
        let v = elem(rt, o, k);
        rt.call_value(&f, &this_arg, &[v, Value::Number(k as f64), this.clone()])?;
    }
    Ok(Value::Undefined)
}

fn ta_fill(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let (o, _, _, _, len) = this_ta(rt, this)?;
    let v = rt.typed_coerce(o, &arg(args, 0))?;
    let from = rt.rel_index(&arg(args, 1), len as f64, 0.0)? as usize;
    let to = rt.rel_index(&arg(args, 2), len as f64, len as f64)? as usize;
    let len = rt.typed_validate(o)?;
    for i in from..to.min(len) {
        rt.typed_set(o, i, &v);
    }
    Ok(this.clone())
}

fn ta_filter(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let (o, _, _, _, len) = this_ta(rt, this)?;
    let f = callback(rt, args)?;
    let this_arg = arg(args, 1);
    let mut kept = Vec::new();
    for k in 0..len {
        let v = elem(rt, o, k);
        let r = rt.call_value(&f, &this_arg, &[v.clone(), Value::Number(k as f64), this.clone()])?;
        if rt.to_boolean(&r) {
            kept.push(v);
        }
    }
    let a = species_create(rt, o, &[Value::Number(kept.len() as f64)])?;
    for (n, v) in kept.iter().enumerate() {
        set_elem(rt, a, n, v)?;
    }
    Ok(Value::Object(a))
}

fn ta_includes(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let (o, _, _, _, len) = this_ta(rt, this)?;
    if len == 0 {
        return Ok(Value::Bool(false));
    }
    let n = rt.to_integer_or_inf(&arg(args, 1))?;
    if n == f64::INFINITY {
        return Ok(Value::Bool(false));
    }
    let start = if n >= 0.0 { n } else { (len as f64 + n).max(0.0) } as usize;
    let target = arg(args, 0);
    for k in start..len {
        if Runtime::same_value_zero(&elem(rt, o, k), &target) {
            return Ok(Value::Bool(true));
        }
    }
    Ok(Value::Bool(false))
}

fn ta_index_of(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let (o, _, _, _, len) = this_ta(rt, this)?;
    if len == 0 {
        return Ok(Value::Number(-1.0));
    }
    let n = rt.to_integer_or_inf(&arg(args, 1))?;
    if n == f64::INFINITY {
        return Ok(Value::Number(-1.0));
    }
    let start = if n >= 0.0 { n } else { (len as f64 + n).max(0.0) } as usize;
    let target = arg(args, 0);
    for k in start..len {
        // HasProperty: indices past the current end are absent.
        if let Some(v) = rt.typed_get(o, k) {
            if Runtime::strict_equals(&v, &target) {
                return Ok(Value::Number(k as f64));
            }
        }
    }
    Ok(Value::Number(-1.0))
}

fn ta_last_index_of(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let (o, _, _, _, len) = this_ta(rt, this)?;
    if len == 0 {
        return Ok(Value::Number(-1.0));
    }
    let n = if args.len() > 1 { rt.to_integer_or_inf(&args[1])? } else { len as f64 - 1.0 };
    if n == f64::NEG_INFINITY {
        return Ok(Value::Number(-1.0));
    }
    let mut k = if n >= 0.0 { n.min(len as f64 - 1.0) } else { len as f64 + n };
    let target = arg(args, 0);
    while k >= 0.0 {
        if let Some(v) = rt.typed_get(o, k as usize) {
            if Runtime::strict_equals(&v, &target) {
                return Ok(Value::Number(k));
            }
        }
        k -= 1.0;
    }
    Ok(Value::Number(-1.0))
}

fn join_elems(rt: &mut Runtime, o: ObjId, len: usize, sep: &JsStr, locale: bool) -> R {
    let mut out: Vec<u16> = Vec::new();
    for k in 0..len {
        if k > 0 {
            out.extend_from_slice(sep.as_slice());
        }
        let v = elem(rt, o, k);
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
    }
    Ok(Value::String(JsStr::from_units(out)))
}

fn ta_join(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let (o, _, _, _, len) = this_ta(rt, this)?;
    let s = arg(args, 0);
    let sep = if s.is_undefined() { JsStr::new(",") } else { rt.to_js_string(&s)? };
    join_elems(rt, o, len, &sep, false)
}

fn ta_to_locale_string(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let (o, _, _, _, len) = this_ta(rt, this)?;
    join_elems(rt, o, len, &JsStr::new(","), true)
}

fn ta_map(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let (o, _, _, _, len) = this_ta(rt, this)?;
    let f = callback(rt, args)?;
    let this_arg = arg(args, 1);
    let a = species_create(rt, o, &[Value::Number(len as f64)])?;
    for k in 0..len {
        let v = elem(rt, o, k);
        let r = rt.call_value(&f, &this_arg, &[v, Value::Number(k as f64), this.clone()])?;
        set_elem(rt, a, k, &r)?;
    }
    Ok(Value::Object(a))
}

fn reduce_impl(rt: &mut Runtime, this: &Value, args: &[Value], rev: bool) -> R {
    let (o, _, _, _, len) = this_ta(rt, this)?;
    let f = callback(rt, args)?;
    let mut order: Box<dyn Iterator<Item = usize>> = if rev { Box::new((0..len).rev()) } else { Box::new(0..len) };
    let mut acc = if args.len() > 1 {
        args[1].clone()
    } else {
        match order.next() {
            Some(k) => elem(rt, o, k),
            None => return Err(rt.type_error("Reduce of empty array with no initial value")),
        }
    };
    for k in order {
        let v = elem(rt, o, k);
        acc = rt.call_value(&f, &Value::Undefined, &[acc, v, Value::Number(k as f64), this.clone()])?;
    }
    Ok(acc)
}
fn ta_reduce(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    reduce_impl(rt, this, args, false)
}
fn ta_reduce_right(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    reduce_impl(rt, this, args, true)
}

fn ta_reverse(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let (o, _, _, _, len) = this_ta(rt, this)?;
    let (mut lo, mut hi) = (0, len);
    while lo + 1 < hi {
        hi -= 1;
        let a = elem(rt, o, lo);
        let b = elem(rt, o, hi);
        rt.typed_set(o, lo, &b);
        rt.typed_set(o, hi, &a);
        lo += 1;
    }
    Ok(this.clone())
}

/// %TypedArray%.prototype.set (§23.2.3.26).
fn ta_set(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let (o, kind, _, _, _) = this_ta_raw(rt, this)?;
    let target_off = rt.to_integer_or_inf(&arg(args, 1))?;
    if target_off < 0.0 {
        return Err(rt.range_error("offset is out of bounds"));
    }
    let src = arg(args, 0);
    if let Value::Object(s) = &src {
        if matches!(rt.heap.get(*s).kind, Kind::TypedArray(_)) {
            // SetTypedArrayFromTypedArray.
            let s = *s;
            let tlen = rt.typed_validate(o)?;
            let slen = rt.typed_validate(s)?;
            let skind = kind_of(rt, s);
            if is_big(skind) != is_big(kind) {
                return Err(rt.type_error("Cannot mix BigInt and other types"));
            }
            if target_off == f64::INFINITY || slen as f64 + target_off > tlen as f64 {
                return Err(rt.range_error("offset is out of bounds"));
            }
            let t0 = target_off as usize;
            if skind == kind {
                let bytes = rt.typed_read_bytes(s).unwrap_or_default();
                rt.typed_write_bytes(o, t0 * elem_size(kind), &bytes);
            } else {
                // Read everything first: source and target may share a buffer.
                let vals: Vec<Value> = (0..slen).map(|i| elem(rt, s, i)).collect();
                for (i, v) in vals.iter().enumerate() {
                    set_elem(rt, o, t0 + i, v)?;
                }
            }
            return Ok(Value::Undefined);
        }
    }
    // SetTypedArrayFromArrayLike.
    let tlen = rt.typed_validate(o)?;
    let so = rt.to_object(&src)?;
    let slen = rt.length_of(so)?;
    if target_off == f64::INFINITY || slen + target_off > tlen as f64 {
        return Err(rt.range_error("offset is out of bounds"));
    }
    let t0 = target_off as usize;
    let mut k = 0.0;
    while k < slen {
        let key = rt.index_key(k);
        let v = rt.get_o(so, key)?;
        set_elem(rt, o, t0 + k as usize, &v)?;
        k += 1.0;
    }
    Ok(Value::Undefined)
}

fn ta_slice(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let (o, kind, _, _, len) = this_ta(rt, this)?;
    let lenf = len as f64;
    let start = rt.rel_index(&arg(args, 0), lenf, 0.0)?;
    let end = rt.rel_index(&arg(args, 1), lenf, lenf)?;
    let count = (end - start).max(0.0);
    let a = species_create(rt, o, &[Value::Number(count)])?;
    if count > 0.0 {
        let len = match rt.typed_view_len(o) {
            Some(n) => n as f64,
            None => return Err(rt.type_error("Cannot perform this operation on a detached or out-of-bounds TypedArray")),
        };
        let end = end.min(len);
        let (start, end) = (start as usize, end as usize);
        if start < end {
            let akind = kind_of(rt, a);
            if akind == kind {
                // Byte by byte, front to back: the target may share the source's buffer.
                let es = elem_size(kind);
                let (_, sbuf, soff, _) = rt.typed_info(o).unwrap_or((kind, o, 0, 0));
                let (_, tbuf, toff, tlen) = rt.typed_info(a).unwrap_or((kind, a, 0, 0));
                let n = ((end - start) * es).min(tlen * es);
                let src = soff + start * es;
                if sbuf == tbuf {
                    if let Kind::ArrayBuffer(b) = &mut rt.heap.get_mut(sbuf).kind {
                        let blen = b.len();
                        let mut byte = [0u8; 1];
                        for i in 0..n {
                            if src + i < blen && toff + i < blen && b.read(src + i, &mut byte) {
                                b.write(toff + i, &byte);
                            }
                        }
                    }
                } else {
                    let bytes = rt.typed_read_bytes(o).unwrap_or_default();
                    let lo = (start * es).min(bytes.len());
                    let hi = (lo + n).min(bytes.len());
                    rt.typed_write_bytes(a, 0, &bytes[lo..hi]);
                }
            } else {
                for (n, k) in (start..end).enumerate() {
                    let v = elem(rt, o, k);
                    set_elem(rt, a, n, &v)?;
                }
            }
        }
    }
    Ok(Value::Object(a))
}

/// The default typed-array order (§23.2.4.7 CompareTypedArrayElements without a comparator).
fn default_cmp(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => {
            if x.is_nan() {
                return if y.is_nan() { Ordering::Equal } else { Ordering::Greater };
            }
            if y.is_nan() {
                return Ordering::Less;
            }
            match x.partial_cmp(y) {
                Some(Ordering::Equal) if *x == 0.0 => (y.is_sign_negative()).cmp(&x.is_sign_negative()),
                Some(o) => o,
                None => Ordering::Equal,
            }
        }
        (Value::BigInt(x), Value::BigInt(y)) => x.cmp_big(y),
        _ => Ordering::Equal,
    }
}

/// SortIndexedProperties over the first `len` elements (stable merge sort).
fn sorted_elems(rt: &mut Runtime, o: ObjId, len: usize, cmp: &Value) -> Result<Vec<Value>, Value> {
    let mut v: Vec<Value> = (0..len).map(|k| elem(rt, o, k)).collect();
    if cmp.is_undefined() {
        v.sort_by(default_cmp);
        return Ok(v);
    }
    // a must come after b.
    let after = |rt: &mut Runtime, a: &Value, b: &Value| -> Result<bool, Value> {
        let r = rt.call_value(cmp, &Value::Undefined, &[a.clone(), b.clone()])?;
        let n = rt.to_num(&r)?;
        Ok(n > 0.0)
    };
    let n = v.len();
    let mut width = 1;
    let mut buf = v.clone();
    while width < n {
        let mut i = 0;
        while i < n {
            let mid = (i + width).min(n);
            let hi = (i + 2 * width).min(n);
            let (mut a, mut b, mut k) = (i, mid, i);
            while a < mid && b < hi {
                if after(rt, &v[a], &v[b])? {
                    buf[k] = v[b].clone();
                    b += 1;
                } else {
                    buf[k] = v[a].clone();
                    a += 1;
                }
                k += 1;
            }
            buf[k..k + mid - a].clone_from_slice(&v[a..mid]);
            k += mid - a;
            buf[k..k + hi - b].clone_from_slice(&v[b..hi]);
            i += 2 * width;
        }
        std::mem::swap(&mut v, &mut buf);
        width *= 2;
    }
    Ok(v)
}

fn check_comparefn(rt: &mut Runtime, args: &[Value]) -> Result<Value, Value> {
    let f = arg(args, 0);
    if !f.is_undefined() && !rt.is_callable(&f) {
        return Err(rt.type_error("The comparison function must be either a function or undefined"));
    }
    Ok(f)
}

fn ta_sort(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let f = check_comparefn(rt, args)?;
    let (o, _, _, _, len) = this_ta(rt, this)?;
    let sorted = sorted_elems(rt, o, len, &f)?;
    for (k, v) in sorted.iter().enumerate() {
        rt.typed_set(o, k, v);
    }
    Ok(this.clone())
}

fn ta_to_sorted(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let f = check_comparefn(rt, args)?;
    let (o, kind, _, _, len) = this_ta(rt, this)?;
    let a = rt.new_typed(kind, len)?;
    let sorted = sorted_elems(rt, o, len, &f)?;
    for (k, v) in sorted.iter().enumerate() {
        if !v.is_undefined() {
            rt.typed_set(a, k, v);
        }
    }
    Ok(Value::Object(a))
}

fn ta_to_reversed(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let (o, kind, _, _, len) = this_ta(rt, this)?;
    let a = rt.new_typed(kind, len)?;
    for k in 0..len {
        if let Some(v) = rt.typed_get(o, len - 1 - k) {
            rt.typed_set(a, k, &v);
        }
    }
    Ok(Value::Object(a))
}

fn ta_with(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let (o, kind, _, _, len) = this_ta(rt, this)?;
    let rel = rt.to_integer_or_inf(&arg(args, 0))?;
    let idx = if rel >= 0.0 { rel } else { len as f64 + rel };
    let v = rt.typed_coerce(o, &arg(args, 1))?;
    // IsValidIntegerIndex against the current length (the coercion may have shrunk it).
    let cur = rt.typed_view_len(o).unwrap_or(0);
    if !(0.0..cur as f64).contains(&idx) {
        return Err(rt.range_error("Invalid typed array index"));
    }
    let a = rt.new_typed(kind, len)?;
    for k in 0..len {
        let x = if k == idx as usize { v.clone() } else { elem(rt, o, k) };
        set_elem(rt, a, k, &x)?;
    }
    Ok(Value::Object(a))
}

fn ta_subarray(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let (o, kind, buf, off, _) = this_ta_raw(rt, this)?;
    let len = rt.typed_view_len(o).unwrap_or(0) as f64;
    let tracking = matches!(&rt.heap.get(o).kind, Kind::TypedArray(t) if t.tracking);
    let start = rt.rel_index(&arg(args, 0), len, 0.0)?;
    let end_arg = arg(args, 1);
    let end = rt.rel_index(&end_arg, len, len)?;
    let begin_off = off as f64 + start * elem_size(kind) as f64;
    let mut list = vec![Value::Object(buf), Value::Number(begin_off)];
    if !(tracking && end_arg.is_undefined()) {
        list.push(Value::Number((end - start).max(0.0)));
    }
    Ok(Value::Object(species_create(rt, o, &list)?))
}
