//! Symbol (ECMA-262 §20.4).

use super::R;
use crate::heap::*;
use crate::interner::{WELL_KNOWN_SYMBOLS, sym};
use crate::interp::Runtime;
use crate::ops::arg;
use crate::value::{PropKey, Symbol, Value};

pub(crate) fn init(rt: &mut Runtime) {
    let op = rt.intr.object_proto;
    let proto = rt.heap.alloc(Object::new(Some(op), Kind::Ordinary));
    rt.intr.symbol_proto = proto;
    let ctor = rt.make_ctor("Symbol", 0, symbol_ctor, proto);
    rt.def_global("Symbol", Value::Object(ctor));
    for (i, name) in WELL_KNOWN_SYMBOLS.iter().enumerate() {
        let short = name.trim_start_matches("Symbol.");
        rt.def_val(ctor, short, Value::Symbol(Symbol(i as u32)), 0);
    }
    rt.def_fn(ctor, "for", 1, symbol_for);
    rt.def_fn(ctor, "keyFor", 1, key_for);
    rt.def_fn(proto, "toString", 0, to_string);
    rt.def_fn(proto, "valueOf", 0, value_of);
    rt.def_getter(proto, "description", description);
    let tp = rt.new_native("[Symbol.toPrimitive]", 1, value_of);
    rt.raw_set(proto, PropKey::Sym(sym::TO_PRIMITIVE), Value::Object(tp), C);
    rt.def_tag(proto, "Symbol");
}

fn symbol_ctor(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    if !rt.new_target.is_undefined() {
        return Err(rt.type_error("Symbol is not a constructor"));
    }
    let d = arg(args, 0);
    let desc = if d.is_undefined() { None } else { Some(rt.to_js_string(&d)?) };
    Ok(Value::Symbol(rt.new_symbol(desc)))
}

fn symbol_for(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let key = rt.to_js_string(&arg(args, 0))?;
    if let Some(s) = rt.interner.registry.get(&key) {
        return Ok(Value::Symbol(*s));
    }
    let s = rt.new_symbol(Some(key.clone()));
    rt.interner.registry.insert(key, s);
    Ok(Value::Symbol(s))
}

fn key_for(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    match arg(args, 0) {
        Value::Symbol(s) => {
            for (k, v) in rt.interner.registry.iter() {
                if *v == s {
                    return Ok(Value::String(k.clone()));
                }
            }
            Ok(Value::Undefined)
        }
        _ => Err(rt.type_error("Symbol.keyFor requires a symbol")),
    }
}

fn this_symbol(rt: &mut Runtime, this: &Value) -> Result<Symbol, Value> {
    match this {
        Value::Symbol(s) => Ok(*s),
        Value::Object(o) => match &rt.heap.get(*o).kind {
            Kind::Symbol(s) => Ok(*s),
            _ => Err(rt.type_error("not a symbol")),
        },
        _ => Err(rt.type_error("not a symbol")),
    }
}

pub(crate) fn symbol_descriptive_string(rt: &Runtime, s: Symbol) -> String {
    let d = rt.interner.symbols.get(s.0 as usize).and_then(|d| d.description.clone()).map(|d| d.to_rust_string()).unwrap_or_default();
    format!("Symbol({})", d)
}

fn to_string(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let s = this_symbol(rt, this)?;
    Ok(Value::str(&symbol_descriptive_string(rt, s)))
}

fn value_of(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    Ok(Value::Symbol(this_symbol(rt, this)?))
}

fn description(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let s = this_symbol(rt, this)?;
    Ok(rt.interner.symbols.get(s.0 as usize).and_then(|d| d.description.clone()).map(Value::String).unwrap_or(Value::Undefined))
}
