//! Reflect (ECMA-262 §28.1).

use super::R;
use crate::heap::*;
use crate::interp::Runtime;
use crate::ops::arg;
use crate::value::{ObjId, Value};

pub(crate) fn init(rt: &mut Runtime) {
    let op = rt.intr.object_proto;
    let r = rt.heap.alloc(Object::new(Some(op), Kind::Ordinary));
    rt.def_global("Reflect", Value::Object(r));
    rt.def_tag(r, "Reflect");
    rt.def_fn(r, "apply", 3, apply);
    rt.def_fn(r, "construct", 2, construct);
    rt.def_fn(r, "defineProperty", 3, define_property);
    rt.def_fn(r, "deleteProperty", 2, delete_property);
    rt.def_fn(r, "get", 2, get);
    rt.def_fn(r, "getOwnPropertyDescriptor", 2, get_own_property_descriptor);
    rt.def_fn(r, "getPrototypeOf", 1, get_prototype_of);
    rt.def_fn(r, "has", 2, has);
    rt.def_fn(r, "isExtensible", 1, is_extensible);
    rt.def_fn(r, "ownKeys", 1, own_keys);
    rt.def_fn(r, "preventExtensions", 1, prevent_extensions);
    rt.def_fn(r, "set", 3, set);
    rt.def_fn(r, "setPrototypeOf", 2, set_prototype_of);
}

fn target(rt: &mut Runtime, args: &[Value]) -> Result<ObjId, Value> {
    match arg(args, 0) {
        Value::Object(o) => Ok(o),
        _ => Err(rt.type_error("Reflect method called on non-object")),
    }
}

fn apply(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let f = arg(args, 0);
    if !rt.is_callable(&f) {
        return Err(rt.type_error("Reflect.apply target is not callable"));
    }
    let list = rt.list_from_array_like(&arg(args, 2))?;
    rt.call_value(&f, &arg(args, 1), &list)
}

fn construct(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let f = arg(args, 0);
    if !rt.is_constructor(&f) {
        return Err(rt.type_error("Reflect.construct target is not a constructor"));
    }
    let nt = if args.len() > 2 { args[2].clone() } else { f.clone() };
    if !rt.is_constructor(&nt) {
        return Err(rt.type_error("Reflect.construct newTarget is not a constructor"));
    }
    let list = rt.list_from_array_like(&arg(args, 1))?;
    rt.construct_value(&f, &list, Some(&nt))
}

fn define_property(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let o = target(rt, args)?;
    let k = rt.to_property_key(&arg(args, 1))?;
    let d = rt.to_property_descriptor(&arg(args, 2))?;
    Ok(Value::Bool(rt.define_own_property(o, k, &d)?))
}

fn delete_property(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let o = target(rt, args)?;
    let k = rt.to_property_key(&arg(args, 1))?;
    Ok(Value::Bool(rt.delete(o, k)?))
}

fn get(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let o = target(rt, args)?;
    let k = rt.to_property_key(&arg(args, 1))?;
    let recv = if args.len() > 2 { args[2].clone() } else { Value::Object(o) };
    rt.get_prop(o, k, &recv)
}

fn get_own_property_descriptor(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let o = target(rt, args)?;
    let k = rt.to_property_key(&arg(args, 1))?;
    match rt.get_own_property(o, k)? {
        Some(p) => Ok(rt.from_property_descriptor(&p)),
        None => Ok(Value::Undefined),
    }
}

fn get_prototype_of(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let o = target(rt, args)?;
    Ok(rt.get_prototype_of(o)?.map(Value::Object).unwrap_or(Value::Null))
}

fn has(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let o = target(rt, args)?;
    let k = rt.to_property_key(&arg(args, 1))?;
    Ok(Value::Bool(rt.has_property(o, k)?))
}

fn is_extensible(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let o = target(rt, args)?;
    Ok(Value::Bool(rt.is_extensible(o)?))
}

fn own_keys(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let o = target(rt, args)?;
    let ks = rt.own_keys(o)?;
    let items = ks.into_iter().map(|k| rt.key_to_value(k)).collect();
    Ok(Value::Object(rt.new_array_from(items)))
}

fn prevent_extensions(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let o = target(rt, args)?;
    Ok(Value::Bool(rt.prevent_extensions(o)?))
}

fn set(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let o = target(rt, args)?;
    let k = rt.to_property_key(&arg(args, 1))?;
    let recv = if args.len() > 3 { args[3].clone() } else { Value::Object(o) };
    Ok(Value::Bool(rt.set_prop(o, k, arg(args, 2), &recv)?))
}

fn set_prototype_of(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let o = target(rt, args)?;
    let p = match arg(args, 1) {
        Value::Object(p) => Some(p),
        Value::Null => None,
        _ => return Err(rt.type_error("Object prototype may only be an Object or null")),
    };
    Ok(Value::Bool(rt.set_prototype_of(o, p)?))
}
