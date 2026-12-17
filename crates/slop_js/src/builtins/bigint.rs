//! The BigInt constructor and prototype (ECMA-262 §21.2).

use std::rc::Rc;

use super::R;
use crate::bigint::BigInt;
use crate::heap::*;
use crate::interp::Runtime;
use crate::ops::{Hint, arg};
use crate::value::Value;

pub(crate) fn init(rt: &mut Runtime) {
    let op = rt.intr.object_proto;
    let proto = rt.heap.alloc(Object::new(Some(op), Kind::Ordinary));
    rt.intr.bigint_proto = proto;
    let ctor = rt.make_ctor("BigInt", 1, bigint_ctor, proto);
    rt.def_global("BigInt", Value::Object(ctor));
    rt.def_fn(ctor, "asIntN", 2, as_int_n);
    rt.def_fn(ctor, "asUintN", 2, as_uint_n);
    rt.def_fn(proto, "toString", 0, to_string);
    rt.def_fn(proto, "toLocaleString", 0, to_locale_string);
    rt.def_fn(proto, "valueOf", 0, value_of);
    rt.def_tag(proto, "BigInt");
}

pub(crate) fn big(b: BigInt) -> Value {
    Value::BigInt(Rc::new(b))
}

fn bigint_ctor(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    if !rt.new_target.is_undefined() {
        return Err(rt.type_error("BigInt is not a constructor"));
    }
    let prim = rt.to_primitive(&arg(args, 0), Hint::Number)?;
    if let Value::Number(n) = prim {
        return match BigInt::from_f64(n) {
            Some(b) => Ok(big(b)),
            None => {
                let s = crate::numconv::num_to_string(n);
                Err(rt.range_error(&format!("The number {} cannot be converted to a BigInt because it is not an integer", s)))
            }
        };
    }
    Ok(Value::BigInt(rt.to_bigint(&prim)?))
}

fn this_big(rt: &mut Runtime, this: &Value) -> Result<Rc<BigInt>, Value> {
    match this {
        Value::BigInt(b) => Ok(b.clone()),
        Value::Object(o) => match &rt.heap.get(*o).kind {
            Kind::BigInt(b) => Ok(b.clone()),
            _ => Err(rt.this_type_error("BigInt")),
        },
        _ => Err(rt.this_type_error("BigInt")),
    }
}

fn to_string(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let b = this_big(rt, this)?;
    let r = arg(args, 0);
    let radix = if r.is_undefined() { 10.0 } else { rt.to_integer_or_inf(&r)? };
    if !(2.0..=36.0).contains(&radix) {
        return Err(rt.range_error("toString() radix must be between 2 and 36"));
    }
    Ok(Value::str(&b.to_string_radix(radix as u32)))
}

fn to_locale_string(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    // en-US grouping.
    let b = this_big(rt, this)?;
    let s = b.to_string_radix(10);
    let (sign, digits) = match s.strip_prefix('-') {
        Some(d) => ("-", d),
        None => ("", s.as_str()),
    };
    let mut out = String::from(sign);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    Ok(Value::str(&out))
}

fn value_of(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    Ok(Value::BigInt(this_big(rt, this)?))
}

fn as_n(rt: &mut Runtime, args: &[Value], signed: bool) -> R {
    let bits = rt.to_index(&arg(args, 0))? as u64;
    let b = rt.to_bigint(&arg(args, 1))?;
    if bits > b.bit_len() + 1 {
        // Wide enough to hold the value unchanged, except that an unsigned
        // wrap of a negative value needs all those bits.
        if signed || !b.neg {
            return Ok(Value::BigInt(b));
        }
        if bits > crate::bigint::MAX_BITS {
            return Err(rt.range_error("Maximum BigInt size exceeded"));
        }
    }
    Ok(big(if signed { b.as_int_n(bits) } else { b.as_uint_n(bits) }))
}

fn as_int_n(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    as_n(rt, args, true)
}
fn as_uint_n(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    as_n(rt, args, false)
}
