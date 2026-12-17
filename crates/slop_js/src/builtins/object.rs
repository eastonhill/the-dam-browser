//! Object and Object.prototype (ECMA-262 §20.1).

use super::R;
use crate::heap::*;
use crate::interner::{atoms, sym};
use crate::interp::Runtime;
use crate::ops::{PropDesc, arg};
use crate::value::{JsStr, ObjId, PropKey, Value};

pub(crate) fn init(rt: &mut Runtime) {
    let proto = rt.intr.object_proto;
    let ctor = rt.make_ctor("Object", 1, object_ctor, proto);
    rt.intr.object_ctor = ctor;
    rt.def_global("Object", Value::Object(ctor));

    rt.def_fn(ctor, "keys", 1, keys);
    rt.def_fn(ctor, "values", 1, values);
    rt.def_fn(ctor, "entries", 1, entries);
    rt.def_fn(ctor, "assign", 2, assign);
    rt.def_fn(ctor, "create", 2, create);
    rt.def_fn(ctor, "defineProperty", 3, define_property);
    rt.def_fn(ctor, "defineProperties", 2, define_properties);
    rt.def_fn(ctor, "getPrototypeOf", 1, get_prototype_of);
    rt.def_fn(ctor, "setPrototypeOf", 2, set_prototype_of);
    rt.def_fn(ctor, "freeze", 1, freeze);
    rt.def_fn(ctor, "isFrozen", 1, is_frozen);
    rt.def_fn(ctor, "seal", 1, seal);
    rt.def_fn(ctor, "isSealed", 1, is_sealed);
    rt.def_fn(ctor, "preventExtensions", 1, prevent_extensions);
    rt.def_fn(ctor, "isExtensible", 1, is_extensible);
    rt.def_fn(ctor, "getOwnPropertyNames", 1, get_own_property_names);
    rt.def_fn(ctor, "getOwnPropertySymbols", 1, get_own_property_symbols);
    rt.def_fn(ctor, "getOwnPropertyDescriptor", 2, get_own_property_descriptor);
    rt.def_fn(ctor, "getOwnPropertyDescriptors", 1, get_own_property_descriptors);
    rt.def_fn(ctor, "fromEntries", 1, from_entries);
    rt.def_fn(ctor, "is", 2, is);
    rt.def_fn(ctor, "hasOwn", 2, has_own);
    rt.def_fn(ctor, "groupBy", 2, group_by);

    rt.def_fn(proto, "hasOwnProperty", 1, has_own_property);
    rt.def_fn(proto, "isPrototypeOf", 1, is_prototype_of);
    rt.def_fn(proto, "propertyIsEnumerable", 1, property_is_enumerable);
    rt.def_fn(proto, "toString", 0, to_string);
    rt.def_fn(proto, "toLocaleString", 0, to_locale_string);
    rt.def_fn(proto, "valueOf", 0, value_of);
    rt.def_accessor(proto, "__proto__", proto_get, proto_set);
    rt.def_fn(proto, "__defineGetter__", 2, define_getter);
    rt.def_fn(proto, "__defineSetter__", 2, define_setter);
    rt.def_fn(proto, "__lookupGetter__", 1, lookup_getter);
    rt.def_fn(proto, "__lookupSetter__", 1, lookup_setter);
}

fn object_ctor(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let nt = rt.new_target.clone();
    let is_subclass = matches!(&nt, Value::Object(o) if *o != rt.intr.object_ctor);
    if is_subclass {
        let p = rt.proto_for_new(rt.intr.object_proto)?;
        return Ok(Value::Object(rt.new_object_with_proto(Some(p))));
    }
    let v = arg(args, 0);
    if v.is_nullish() {
        return Ok(Value::Object(rt.new_plain_object()));
    }
    Ok(Value::Object(rt.to_object(&v)?))
}

fn keys(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let o = rt.to_object(&arg(args, 0))?;
    let ks = rt.enumerable_own_keys(o)?;
    let items = ks.into_iter().map(|k| rt.key_to_value(k)).collect();
    Ok(Value::Object(rt.new_array_from(items)))
}

fn values(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let o = rt.to_object(&arg(args, 0))?;
    let ks = rt.own_keys(o)?;
    let mut items = Vec::new();
    for k in ks {
        if matches!(k, PropKey::Sym(_)) {
            continue;
        }
        if let Some(p) = rt.get_own_property(o, k)? {
            if p.enumerable() {
                items.push(rt.get_o(o, k)?);
            }
        }
    }
    Ok(Value::Object(rt.new_array_from(items)))
}

fn entries(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let o = rt.to_object(&arg(args, 0))?;
    let ks = rt.own_keys(o)?;
    let mut items = Vec::new();
    for k in ks {
        if matches!(k, PropKey::Sym(_)) {
            continue;
        }
        if let Some(p) = rt.get_own_property(o, k)? {
            if p.enumerable() {
                let v = rt.get_o(o, k)?;
                let kv = rt.key_to_value(k);
                let pair = rt.new_array_from(vec![kv, v]);
                items.push(Value::Object(pair));
            }
        }
    }
    Ok(Value::Object(rt.new_array_from(items)))
}

fn assign(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let to = rt.to_object(&arg(args, 0))?;
    let tov = Value::Object(to);
    for src in args.iter().skip(1) {
        if src.is_nullish() {
            continue;
        }
        let from = rt.to_object(src)?;
        let ks = rt.own_keys(from)?;
        for k in ks {
            if let Some(p) = rt.get_own_property(from, k)? {
                if p.enumerable() {
                    let v = rt.get_o(from, k)?;
                    rt.set_v(&tov, k, v, true)?;
                }
            }
        }
    }
    Ok(tov)
}

fn define_props(rt: &mut Runtime, o: ObjId, props: &Value) -> Result<(), Value> {
    let p = rt.to_object(props)?;
    let ks = rt.own_keys(p)?;
    let mut descs = Vec::new();
    for k in ks {
        if let Some(pr) = rt.get_own_property(p, k)? {
            if pr.enumerable() {
                let dv = rt.get_o(p, k)?;
                descs.push((k, rt.to_property_descriptor(&dv)?));
            }
        }
    }
    for (k, d) in descs {
        rt.define_or_throw(o, k, &d)?;
    }
    Ok(())
}

fn create(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let proto = match arg(args, 0) {
        Value::Object(p) => Some(p),
        Value::Null => None,
        _ => return Err(rt.type_error("Object prototype may only be an Object or null")),
    };
    let o = rt.new_object_with_proto(proto);
    let props = arg(args, 1);
    if !props.is_undefined() {
        define_props(rt, o, &props)?;
    }
    Ok(Value::Object(o))
}

fn define_property(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let o = match arg(args, 0) {
        Value::Object(o) => o,
        _ => return Err(rt.type_error("Object.defineProperty called on non-object")),
    };
    let k = rt.to_property_key(&arg(args, 1))?;
    let d = rt.to_property_descriptor(&arg(args, 2))?;
    rt.define_or_throw(o, k, &d)?;
    Ok(Value::Object(o))
}

fn define_properties(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let o = match arg(args, 0) {
        Value::Object(o) => o,
        _ => return Err(rt.type_error("Object.defineProperties called on non-object")),
    };
    define_props(rt, o, &arg(args, 1))?;
    Ok(Value::Object(o))
}

fn get_prototype_of(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let o = rt.to_object(&arg(args, 0))?;
    Ok(rt.get_prototype_of(o)?.map(Value::Object).unwrap_or(Value::Null))
}

fn set_prototype_of(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let v = arg(args, 0);
    if v.is_nullish() {
        return Err(rt.type_error("Object.setPrototypeOf called on null or undefined"));
    }
    let proto = match arg(args, 1) {
        Value::Object(p) => Some(p),
        Value::Null => None,
        _ => return Err(rt.type_error("Object prototype may only be an Object or null")),
    };
    if let Value::Object(o) = &v {
        if !rt.set_prototype_of(*o, proto)? {
            return Err(rt.type_error("Cannot set prototype (cyclic or non-extensible)"));
        }
    }
    Ok(v)
}

fn freeze(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let v = arg(args, 0);
    if let Value::Object(o) = &v {
        if !rt.set_integrity(*o, true)? {
            return Err(rt.type_error("Cannot freeze"));
        }
    }
    Ok(v)
}

fn seal(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let v = arg(args, 0);
    if let Value::Object(o) = &v {
        if !rt.set_integrity(*o, false)? {
            return Err(rt.type_error("Cannot seal"));
        }
    }
    Ok(v)
}

fn test_integrity(rt: &mut Runtime, v: &Value, frozen: bool) -> R {
    let o = match v {
        Value::Object(o) => *o,
        _ => return Ok(Value::Bool(true)),
    };
    if rt.is_extensible(o)? {
        return Ok(Value::Bool(false));
    }
    let ks = rt.own_keys(o)?;
    for k in ks {
        if let Some(p) = rt.get_own_property(o, k)? {
            if p.configurable() || (frozen && matches!(p.slot, Slot::Data(_)) && p.writable()) {
                return Ok(Value::Bool(false));
            }
        }
    }
    Ok(Value::Bool(true))
}

fn is_frozen(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    test_integrity(rt, &arg(args, 0), true)
}

fn is_sealed(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    test_integrity(rt, &arg(args, 0), false)
}

fn prevent_extensions(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let v = arg(args, 0);
    if let Value::Object(o) = &v {
        if !rt.prevent_extensions(*o)? {
            return Err(rt.type_error("Cannot prevent extensions"));
        }
    }
    Ok(v)
}

fn is_extensible(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    match arg(args, 0) {
        Value::Object(o) => Ok(Value::Bool(rt.is_extensible(o)?)),
        _ => Ok(Value::Bool(false)),
    }
}

fn get_own_property_names(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let o = rt.to_object(&arg(args, 0))?;
    let ks = rt.own_keys(o)?;
    let items = ks.into_iter().filter(|k| !matches!(k, PropKey::Sym(_))).map(|k| rt.key_to_value(k)).collect();
    Ok(Value::Object(rt.new_array_from(items)))
}

fn get_own_property_symbols(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let o = rt.to_object(&arg(args, 0))?;
    let ks = rt.own_keys(o)?;
    let items = ks.into_iter().filter(|k| matches!(k, PropKey::Sym(_))).map(|k| rt.key_to_value(k)).collect();
    Ok(Value::Object(rt.new_array_from(items)))
}

fn get_own_property_descriptor(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let o = rt.to_object(&arg(args, 0))?;
    let k = rt.to_property_key(&arg(args, 1))?;
    match rt.get_own_property(o, k)? {
        Some(p) => Ok(rt.from_property_descriptor(&p)),
        None => Ok(Value::Undefined),
    }
}

fn get_own_property_descriptors(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let o = rt.to_object(&arg(args, 0))?;
    let out = rt.new_plain_object();
    let ks = rt.own_keys(o)?;
    for k in ks {
        if let Some(p) = rt.get_own_property(o, k)? {
            let d = rt.from_property_descriptor(&p);
            rt.create_data_property(out, k, d)?;
        }
    }
    Ok(Value::Object(out))
}

fn from_entries(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let out = rt.new_plain_object();
    let rec = rt.get_iterator(&arg(args, 0))?;
    while let Some(item) = rt.iter_step(rec)? {
        let r = (|| {
            let io = match &item {
                Value::Object(o) => *o,
                _ => return Err(rt.type_error("Iterator value is not an entry object")),
            };
            let k = rt.get_o(io, PropKey::Index(0))?;
            let v = rt.get_o(io, PropKey::Index(1))?;
            let k = rt.to_property_key(&k)?;
            rt.create_data_property(out, k, v)?;
            Ok(())
        })();
        if let Err(e) = r {
            let _ = rt.iter_close(rec);
            return Err(e);
        }
    }
    Ok(Value::Object(out))
}

fn is(_rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    Ok(Value::Bool(Runtime::same_value(&arg(args, 0), &arg(args, 1))))
}

fn has_own(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let o = rt.to_object(&arg(args, 0))?;
    let k = rt.to_property_key(&arg(args, 1))?;
    Ok(Value::Bool(rt.has_own_property(o, k)?))
}

fn group_by(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let f = arg(args, 1);
    if !rt.is_callable(&f) {
        return Err(rt.type_error("callback is not a function"));
    }
    let out = rt.new_object_with_proto(None);
    let items = rt.iterate_to_vec(&arg(args, 0))?;
    for (i, it) in items.into_iter().enumerate() {
        let kv = rt.call_value(&f, &Value::Undefined, &[it.clone(), Value::Number(i as f64)])?;
        let k = rt.to_property_key(&kv)?;
        let cur = rt.get_o(out, k)?;
        match cur {
            Value::Object(a) => {
                let len = rt.length_of(a)?;
                let ik = rt.index_key(len);
                rt.create_data_property(a, ik, it)?;
            }
            _ => {
                let a = rt.new_array_from(vec![it]);
                rt.create_data_property(out, k, Value::Object(a))?;
            }
        }
    }
    Ok(Value::Object(out))
}

fn has_own_property(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let k = rt.to_property_key(&arg(args, 0))?;
    let o = rt.to_object(this)?;
    Ok(Value::Bool(rt.has_own_property(o, k)?))
}

fn is_prototype_of(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let mut v = match arg(args, 0) {
        Value::Object(o) => o,
        _ => return Ok(Value::Bool(false)),
    };
    let o = rt.to_object(this)?;
    let mut guard = 0;
    loop {
        match rt.get_prototype_of(v)? {
            Some(p) => {
                if p == o {
                    return Ok(Value::Bool(true));
                }
                v = p;
            }
            None => return Ok(Value::Bool(false)),
        }
        guard += 1;
        if guard > 1_000_000 {
            return Ok(Value::Bool(false));
        }
    }
}

fn property_is_enumerable(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let k = rt.to_property_key(&arg(args, 0))?;
    let o = rt.to_object(this)?;
    Ok(Value::Bool(rt.get_own_property(o, k)?.map(|p| p.enumerable()).unwrap_or(false)))
}

/// Object.prototype.toString (§20.1.3.6).
pub(crate) fn to_string(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let o = match this {
        Value::Undefined => return Ok(Value::str("[object Undefined]")),
        Value::Null => return Ok(Value::str("[object Null]")),
        _ => rt.to_object(this)?,
    };
    let builtin = if rt.is_array(&Value::Object(o))? {
        "Array"
    } else {
        match &rt.heap.get(o).kind {
            Kind::Arguments(_) => "Arguments",
            Kind::Error(_) => "Error",
            Kind::Boolean(_) => "Boolean",
            Kind::Number(_) => "Number",
            Kind::String(_) => "String",
            Kind::Date(_) => "Date",
            Kind::RegExp(_) => "RegExp",
            _ => {
                if rt.heap.get(o).is_callable() {
                    "Function"
                } else {
                    "Object"
                }
            }
        }
    };
    let tag = rt.get_o(o, PropKey::Sym(sym::TO_STRING_TAG))?;
    let s = match tag {
        Value::String(t) => format!("[object {}]", t),
        _ => format!("[object {}]", builtin),
    };
    Ok(Value::str(&s))
}

fn to_locale_string(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let f = rt.get_v(this, PropKey::Atom(atoms::TO_STRING))?;
    rt.call_value(&f, this, &[])
}

fn value_of(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    Ok(Value::Object(rt.to_object(this)?))
}

fn proto_get(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let o = rt.to_object(this)?;
    Ok(rt.get_prototype_of(o)?.map(Value::Object).unwrap_or(Value::Null))
}

fn proto_set(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    if this.is_nullish() {
        return Err(rt.type_error("Object.prototype.__proto__ called on null or undefined"));
    }
    let proto = match arg(args, 0) {
        Value::Object(p) => Some(p),
        Value::Null => None,
        _ => return Ok(Value::Undefined),
    };
    if let Value::Object(o) = this {
        if !rt.set_prototype_of(*o, proto)? {
            return Err(rt.type_error("Cyclic __proto__ value"));
        }
    }
    Ok(Value::Undefined)
}

fn define_accessor(rt: &mut Runtime, this: &Value, args: &[Value], getter: bool) -> R {
    let o = rt.to_object(this)?;
    let f = arg(args, 1);
    if !rt.is_callable(&f) {
        return Err(rt.type_error("Accessor must be a function"));
    }
    let k = rt.to_property_key(&arg(args, 0))?;
    let mut d = PropDesc { enumerable: Some(true), configurable: Some(true), ..Default::default() };
    if getter {
        d.get = Some(f);
    } else {
        d.set = Some(f);
    }
    rt.define_or_throw(o, k, &d)?;
    Ok(Value::Undefined)
}

fn define_getter(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    define_accessor(rt, this, args, true)
}

fn define_setter(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    define_accessor(rt, this, args, false)
}

fn lookup_accessor(rt: &mut Runtime, this: &Value, args: &[Value], getter: bool) -> R {
    let mut o = rt.to_object(this)?;
    let k = rt.to_property_key(&arg(args, 0))?;
    let mut guard = 0;
    loop {
        if let Some(p) = rt.get_own_property(o, k)? {
            return Ok(match p.slot {
                Slot::Accessor { get, set } => (if getter { get } else { set }).map(Value::Object).unwrap_or(Value::Undefined),
                _ => Value::Undefined,
            });
        }
        match rt.get_prototype_of(o)? {
            Some(p) => o = p,
            None => return Ok(Value::Undefined),
        }
        guard += 1;
        if guard > 100_000 {
            return Ok(Value::Undefined);
        }
    }
}

fn lookup_getter(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    lookup_accessor(rt, this, args, true)
}

fn lookup_setter(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    lookup_accessor(rt, this, args, false)
}

#[allow(dead_code)]
fn unused(_: JsStr) {}
