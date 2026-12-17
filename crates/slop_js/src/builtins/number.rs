//! Number and Boolean (ECMA-262 §21.1, §20.3).

use super::R;
use crate::heap::*;
use crate::interp::Runtime;
use crate::numconv;
use crate::ops::arg;
use crate::value::Value;

pub(crate) fn init(rt: &mut Runtime) {
    let op = rt.intr.object_proto;
    let proto = rt.heap.alloc(Object::new(Some(op), Kind::Number(0.0)));
    rt.intr.number_proto = proto;
    let ctor = rt.make_ctor("Number", 1, number_ctor, proto);
    rt.def_global("Number", Value::Object(ctor));
    for (name, v) in [
        ("MAX_SAFE_INTEGER", 9007199254740991.0),
        ("MIN_SAFE_INTEGER", -9007199254740991.0),
        ("MAX_VALUE", f64::MAX),
        ("MIN_VALUE", 5e-324),
        ("EPSILON", f64::EPSILON),
        ("POSITIVE_INFINITY", f64::INFINITY),
        ("NEGATIVE_INFINITY", f64::NEG_INFINITY),
        ("NaN", f64::NAN),
    ] {
        rt.def_val(ctor, name, Value::Number(v), 0);
    }
    rt.def_fn(ctor, "isFinite", 1, is_finite);
    rt.def_fn(ctor, "isInteger", 1, is_integer);
    rt.def_fn(ctor, "isNaN", 1, is_nan);
    rt.def_fn(ctor, "isSafeInteger", 1, is_safe_integer);
    rt.def_fn(proto, "toString", 1, to_string);
    rt.def_fn(proto, "toLocaleString", 0, to_locale_string);
    rt.def_fn(proto, "valueOf", 0, value_of);
    rt.def_fn(proto, "toFixed", 1, to_fixed);
    rt.def_fn(proto, "toExponential", 1, to_exponential);
    rt.def_fn(proto, "toPrecision", 1, to_precision);

    let bproto = rt.heap.alloc(Object::new(Some(op), Kind::Boolean(false)));
    rt.intr.boolean_proto = bproto;
    let bctor = rt.make_ctor("Boolean", 1, boolean_ctor, bproto);
    rt.def_global("Boolean", Value::Object(bctor));
    rt.def_fn(bproto, "toString", 0, bool_to_string);
    rt.def_fn(bproto, "valueOf", 0, bool_value_of);
}

fn number_ctor(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let n = match args.first() {
        Some(v) => match rt.to_numeric(v)? {
            Value::BigInt(b) => b.to_f64(),
            p => rt.to_num(&p)?,
        },
        None => 0.0,
    };
    if rt.new_target.is_undefined() {
        return Ok(Value::Number(n));
    }
    let proto = rt.proto_for_new(rt.intr.number_proto)?;
    Ok(Value::Object(rt.alloc(Object::new(Some(proto), Kind::Number(n)))))
}

fn this_num(rt: &mut Runtime, this: &Value) -> Result<f64, Value> {
    match this {
        Value::Number(n) => Ok(*n),
        Value::Object(o) => match &rt.heap.get(*o).kind {
            Kind::Number(n) => Ok(*n),
            _ => Err(rt.this_type_error("Number")),
        },
        _ => Err(rt.this_type_error("Number")),
    }
}

fn is_finite(_rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    Ok(Value::Bool(matches!(arg(args, 0), Value::Number(n) if n.is_finite())))
}
fn is_integer(_rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    Ok(Value::Bool(matches!(arg(args, 0), Value::Number(n) if n.is_finite() && n.fract() == 0.0)))
}
fn is_nan(_rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    Ok(Value::Bool(matches!(arg(args, 0), Value::Number(n) if n.is_nan())))
}
fn is_safe_integer(_rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    Ok(Value::Bool(matches!(arg(args, 0), Value::Number(n) if n.is_finite() && n.fract() == 0.0 && n.abs() <= 9007199254740991.0)))
}

fn to_string(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let n = this_num(rt, this)?;
    let r = arg(args, 0);
    let radix = if r.is_undefined() { 10.0 } else { rt.to_integer_or_inf(&r)? };
    if !(2.0..=36.0).contains(&radix) {
        return Err(rt.range_error("toString() radix must be between 2 and 36"));
    }
    if radix == 10.0 {
        return Ok(Value::String(rt.num_str(n)));
    }
    Ok(Value::str(&numconv::to_radix_string(n, radix as u32)))
}

fn to_locale_string(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let n = this_num(rt, this)?;
    if !n.is_finite() {
        return Ok(Value::String(rt.num_str(n)));
    }
    // en-US style: grouping, at most three fraction digits.
    let s = numconv::to_fixed(n, 3);
    let (neg, s) = match s.strip_prefix('-') {
        Some(r) => (true, r.to_string()),
        None => (false, s),
    };
    let (int, frac) = s.split_once('.').unwrap_or((&s, ""));
    let frac = frac.trim_end_matches('0');
    let mut grouped = String::new();
    for (i, c) in int.chars().enumerate() {
        if i > 0 && (int.len() - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(c);
    }
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    out.push_str(&grouped);
    if !frac.is_empty() {
        out.push('.');
        out.push_str(frac);
    }
    Ok(Value::str(&out))
}

fn value_of(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    Ok(Value::Number(this_num(rt, this)?))
}

fn to_fixed(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let n = this_num(rt, this)?;
    let f = rt.to_integer_or_inf(&arg(args, 0))?;
    if !(0.0..=100.0).contains(&f) {
        return Err(rt.range_error("toFixed() digits argument must be between 0 and 100"));
    }
    if !n.is_finite() || n.abs() >= 1e21 {
        return Ok(Value::String(rt.num_str(n)));
    }
    let mut buf = [0u8; 32];
    if let Some(s) = numconv::to_fixed_fast(n, f as usize, &mut buf) {
        return Ok(Value::str(s));
    }
    Ok(Value::str(&numconv::to_fixed(n, f as usize)))
}

fn to_exponential(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let n = this_num(rt, this)?;
    let fv = arg(args, 0);
    let f = rt.to_integer_or_inf(&fv)?;
    if !n.is_finite() {
        return Ok(Value::String(rt.num_str(n)));
    }
    if !(0.0..=100.0).contains(&f) {
        return Err(rt.range_error("toExponential() argument must be between 0 and 100"));
    }
    Ok(Value::str(&numconv::to_exponential(n, if fv.is_undefined() { None } else { Some(f as usize) })))
}

fn to_precision(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let n = this_num(rt, this)?;
    let pv = arg(args, 0);
    if pv.is_undefined() {
        return Ok(Value::String(rt.num_str(n)));
    }
    let p = rt.to_integer_or_inf(&pv)?;
    if !n.is_finite() {
        return Ok(Value::String(rt.num_str(n)));
    }
    if !(1.0..=100.0).contains(&p) {
        return Err(rt.range_error("toPrecision() argument must be between 1 and 100"));
    }
    Ok(Value::str(&numconv::to_precision(n, p as usize)))
}

fn boolean_ctor(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let b = rt.to_boolean(&arg(args, 0));
    if rt.new_target.is_undefined() {
        return Ok(Value::Bool(b));
    }
    let proto = rt.proto_for_new(rt.intr.boolean_proto)?;
    Ok(Value::Object(rt.alloc(Object::new(Some(proto), Kind::Boolean(b)))))
}

fn this_bool(rt: &mut Runtime, this: &Value) -> Result<bool, Value> {
    match this {
        Value::Bool(b) => Ok(*b),
        Value::Object(o) => match &rt.heap.get(*o).kind {
            Kind::Boolean(b) => Ok(*b),
            _ => Err(rt.this_type_error("Boolean")),
        },
        _ => Err(rt.this_type_error("Boolean")),
    }
}
fn bool_to_string(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    Ok(Value::str(if this_bool(rt, this)? { "true" } else { "false" }))
}
fn bool_value_of(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    Ok(Value::Bool(this_bool(rt, this)?))
}
