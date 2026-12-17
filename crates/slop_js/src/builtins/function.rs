//! Function and Function.prototype (ECMA-262 §20.2).

use super::R;
use crate::heap::*;
use crate::interner::{atoms, sym};
use crate::interp::Runtime;
use crate::ops::arg;
use crate::value::{JsStr, PropKey, Value};

pub(crate) fn init(rt: &mut Runtime) {
    let proto = rt.intr.function_proto;
    let ctor = rt.make_ctor("Function", 1, function_ctor, proto);
    rt.def_global("Function", Value::Object(ctor));
    let call = rt.def_fn(proto, "call", 1, call);
    if let Kind::Native(n) = &mut rt.heap.get_mut(call).kind {
        n.special = 1;
    }
    let apply = rt.def_fn(proto, "apply", 2, apply);
    if let Kind::Native(n) = &mut rt.heap.get_mut(apply).kind {
        n.special = 2;
    }
    rt.def_fn(proto, "bind", 1, bind);
    rt.def_fn(proto, "toString", 0, to_string);
    let hi = rt.new_native("[Symbol.hasInstance]", 1, has_instance);
    rt.raw_set(proto, PropKey::Sym(sym::HAS_INSTANCE), Value::Object(hi), 0);
    rt.intr.has_instance = hi;
    // %ThrowTypeError% is frozen: non-extensible, `length` and `name` fixed.
    let thrower = rt.new_native("", 0, thrower);
    let t = rt.heap.get_mut(thrower);
    t.extensible = false;
    t.props.insert(PropKey::Atom(atoms::LENGTH), Prop::data(Value::Number(0.0), 0));
    t.props.insert(PropKey::Atom(atoms::NAME), Prop::data(Value::str(""), 0));
    rt.intr.throw_type_error = thrower;
    // `caller` / `arguments`: %ThrowTypeError% per ECMA-262 §10.2.4, with
    // web-compat sloppy-function handling inside `thrower`.
    for name in ["caller", "arguments"] {
        let k = rt.key(name);
        rt.heap.get_mut(proto).props.insert(k, Prop { slot: Slot::Accessor { get: Some(thrower), set: Some(thrower) }, flags: C });
        rt.heap.maybe_bump_proto_epoch(proto);
    }

    // GeneratorFunction, AsyncFunction, AsyncGeneratorFunction (not global).
    let op = rt.intr.object_proto;
    for (i, (name, f)) in [("GeneratorFunction", generator_function_ctor as NativeFnPtr), ("AsyncFunction", async_function_ctor), ("AsyncGeneratorFunction", async_generator_function_ctor)].into_iter().enumerate() {
        let p = rt.heap.alloc(Object::new(Some(proto), Kind::Ordinary));
        let c = rt.make_ctor(name, 1, f, p);
        rt.heap.set_proto(c, Some(ctor));
        rt.raw_set(p, PropKey::Atom(atoms::CONSTRUCTOR), Value::Object(c), C);
        rt.def_tag(p, name);
        match i {
            0 => rt.intr.generator_fn_proto = p,
            1 => rt.intr.async_fn_proto = p,
            _ => rt.intr.async_generator_fn_proto = p,
        }
    }
    let _ = op;
}

pub(crate) fn proto_call(_rt: &mut Runtime, _this: &Value, _args: &[Value]) -> R {
    Ok(Value::Undefined)
}

fn is_sloppy_function(rt: &Runtime, v: &Value) -> bool {
    match v {
        Value::Object(o) => match &rt.heap.get(*o).kind {
            Kind::Closure(c) => !c.proto.strict && c.proto.kind == crate::ast::FuncKind::Normal && !c.proto.is_async && !c.proto.is_generator,
            _ => false,
        },
        _ => false,
    }
}

fn thrower(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    if is_sloppy_function(rt, this) {
        return Ok(if args.is_empty() { Value::Null } else { Value::Undefined });
    }
    Err(rt.type_error("'caller', 'callee', and 'arguments' properties may not be accessed on strict mode functions or the arguments objects for calls to them"))
}

fn dynamic(rt: &mut Runtime, args: &[Value], is_async: bool, is_gen: bool) -> R {
    let ctor_name = match (is_async, is_gen) {
        (false, false) => "Function",
        (false, true) => "GeneratorFunction",
        (true, false) => "AsyncFunction",
        (true, true) => "AsyncGeneratorFunction",
    };
    let check_arg = |rt: &mut Runtime, a: &Value| -> Result<String, Value> {
        if let Some(s) = rt.code_for_eval(a)? {
            let s = rt.ensure_can_compile(s, true, ctor_name)?;
            return Ok(s.to_rust_string());
        }
        let s = rt.to_js_string(a)?;
        let s = rt.ensure_can_compile(s, false, ctor_name)?;
        Ok(s.to_rust_string())
    };
    let mut params = String::new();
    let n = args.len();
    if n == 0 && rt.ensure_can_compile.is_some() {
        let _ = rt.ensure_can_compile(JsStr::new(""), false, ctor_name)?;
    }
    for (i, a) in args.iter().enumerate() {
        if i + 1 == n {
            break;
        }
        if i > 0 {
            params.push(',');
        }
        params.push_str(&check_arg(rt, a)?);
    }
    let body = match args.last() {
        Some(b) => check_arg(rt, b)?,
        None => String::new(),
    };
    let f = rt.create_dynamic_function(&params, &body, is_async, is_gen)?;
    // Honour subclassing / new.target.prototype.
    if let (Value::Object(fo), Value::Object(_)) = (&f, &rt.new_target.clone()) {
        let default = rt.heap.get(*fo).proto.unwrap_or(rt.intr.function_proto);
        let p = rt.proto_for_new(default)?;
        rt.heap.set_proto(*fo, Some(p));
    }
    Ok(f)
}

fn function_ctor(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    dynamic(rt, args, false, false)
}
fn generator_function_ctor(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    dynamic(rt, args, false, true)
}
fn async_function_ctor(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    dynamic(rt, args, true, false)
}
fn async_generator_function_ctor(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    dynamic(rt, args, true, true)
}

// `call` and `apply` are normally inlined by the VM (Native::special); these run
// only when reached through paths that bypass it.
fn call(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let t = arg(args, 0);
    rt.call_value(this, &t, args.get(1..).unwrap_or(&[]))
}

fn apply(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let t = arg(args, 0);
    let list = arg(args, 1);
    let list = if list.is_nullish() { Vec::new() } else { rt.list_from_array_like(&list)? };
    rt.call_value(this, &t, &list)
}

fn bind(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let target = match this {
        Value::Object(o) if rt.is_callable(this) => *o,
        _ => return Err(rt.type_error("Bind must be called on a function")),
    };
    let bound_this = arg(args, 0);
    let bound_args: Vec<Value> = args.iter().skip(1).cloned().collect();
    let nargs = bound_args.len() as f64;
    let proto = rt.get_prototype_of(target)?;
    let b = rt.alloc(Object::new(proto, Kind::Bound(Box::new(Bound { target, this: bound_this, args: bound_args }))));
    let mut len = 0.0;
    if rt.has_own_property(target, PropKey::Atom(atoms::LENGTH))? {
        if let Value::Number(n) = rt.get_o(target, PropKey::Atom(atoms::LENGTH))? {
            len = if n == f64::INFINITY {
                n
            } else if n == f64::NEG_INFINITY {
                0.0
            } else {
                (n.trunc() - nargs).max(0.0)
            };
        }
    }
    rt.raw_set(b, PropKey::Atom(atoms::LENGTH), Value::Number(len), C);
    let name = match rt.get_o(target, PropKey::Atom(atoms::NAME))? {
        Value::String(s) => s,
        _ => JsStr::empty(),
    };
    let name = JsStr::concat(&JsStr::new("bound "), &name);
    rt.raw_set(b, PropKey::Atom(atoms::NAME), Value::String(name), C);
    Ok(Value::Object(b))
}

fn to_string(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    if let Value::Object(o) = this {
        match &rt.heap.get(*o).kind {
            Kind::Closure(c) => {
                let p = &c.proto;
                let s = p.src_start as usize;
                let e = (p.src_end as usize).min(p.source.text.len());
                // Functions of the JS prelude are built-ins: NativeFunction form.
                if s < e && !rt.is_native_source(&p.source.name) {
                    return Ok(Value::String(JsStr::from_slice(&p.source.text[s..e])));
                }
                let name = match rt.heap.get(*o).props.get(PropKey::Atom(atoms::NAME)) {
                    Some(Prop { slot: Slot::Data(Value::String(s)), .. }) => s.to_rust_string(),
                    _ => rt.interner.atom_string(p.name),
                };
                return Ok(Value::str(&format!("function {}() {{ [native code] }}", name)));
            }
            Kind::Native(_) | Kind::Bound(_) | Kind::Proxy(_) if rt.heap.get(*o).is_callable() => {
                let raw = match rt.heap.get(*o).props.get(PropKey::Atom(atoms::NAME)) {
                    Some(Prop { slot: Slot::Data(Value::String(s)), .. }) => s.to_rust_string(),
                    _ => String::new(),
                };
                // §20.2.3.5: output must conform to NativeFunction syntax
                // `function [get|set] [IdentifierName] () { [native code] }`.
                let ident = raw.strip_prefix("get ").or_else(|| raw.strip_prefix("set ")).unwrap_or(&raw);
                let valid = if ident.is_empty() {
                    raw.is_empty()
                } else {
                    let mut chars = ident.chars();
                    let first_ok = chars.next().is_some_and(|c| c.is_alphabetic() || c == '_' || c == '$');
                    first_ok && chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$')
                };
                let name = if valid { raw.as_str() } else { "" };
                return Ok(Value::str(&format!("function {}() {{ [native code] }}", name)));
            }
            _ => {}
        }
    }
    Err(rt.type_error("Function.prototype.toString requires that 'this' be a Function"))
}

fn has_instance(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    Ok(Value::Bool(rt.ordinary_has_instance(this, &arg(args, 0))?))
}
