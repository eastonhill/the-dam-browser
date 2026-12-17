//! Proxy (ECMA-262 §10.5, §28.2). Traps are dispatched and their results are
//! checked against the target's invariants (non-configurable and
//! non-extensible targets cannot be misreported).

use super::R;
use crate::heap::*;
use crate::interner::atoms;
use crate::interp::{MAX_NATIVE_DEPTH, Runtime};
use crate::ops::{PropDesc, arg};
use crate::value::{Atom, ObjId, PropKey, Value};

pub(crate) fn init(rt: &mut Runtime) {
    let c = rt.new_native_full("Proxy", 2, NativeFn::Ptr(proxy_ctor), Ctor::Builtin, Vec::new());
    rt.def_global("Proxy", Value::Object(c));
    rt.def_fn(c, "revocable", 2, revocable);
}

fn create(rt: &mut Runtime, args: &[Value]) -> Result<ObjId, Value> {
    let (t, h) = match (arg(args, 0), arg(args, 1)) {
        (Value::Object(t), Value::Object(h)) => (t, h),
        _ => return Err(rt.type_error("Cannot create proxy with a non-object as target or handler")),
    };
    let callable = rt.heap.get(t).is_callable();
    let constructor = rt.is_constructor(&Value::Object(t));
    Ok(rt.alloc(Object::new(None, Kind::Proxy(Box::new(ProxyData { target: Some(t), handler: Some(h), callable, constructor })))))
}

fn proxy_ctor(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    if rt.new_target.is_undefined() {
        return Err(rt.type_error("Constructor Proxy requires 'new'"));
    }
    Ok(Value::Object(create(rt, args)?))
}

fn revoke(rt: &mut Runtime, _this: &Value, _args: &[Value]) -> R {
    if let Value::Object(p) = rt.native_slot(0) {
        if let Kind::Proxy(d) = &mut rt.heap.get_mut(p).kind {
            d.target = None;
            d.handler = None;
        }
    }
    rt.set_native_slot(0, Value::Null);
    Ok(Value::Undefined)
}

fn revocable(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let p = create(rt, args)?;
    let r = rt.new_native_with("", 0, revoke, vec![Value::Object(p)]);
    let o = rt.new_plain_object();
    rt.def_val(o, "proxy", Value::Object(p), WEC);
    rt.def_val(o, "revoke", Value::Object(r), WEC);
    Ok(Value::Object(o))
}

fn is_accessor(p: &Prop) -> bool {
    matches!(p.slot, Slot::Accessor { .. })
}

/// IsCompatiblePropertyDescriptor (§10.1.6.2): ValidateAndApplyPropertyDescriptor
/// with no object to apply to.
fn is_compatible(extensible: bool, d: &PropDesc, current: Option<&Prop>) -> bool {
    let cur = match current {
        None => return extensible,
        Some(c) => c,
    };
    if cur.configurable() {
        return true;
    }
    if d.configurable == Some(true) {
        return false;
    }
    if d.enumerable.is_some_and(|e| e != cur.enumerable()) {
        return false;
    }
    let generic = !d.is_accessor() && !d.is_data();
    if !generic && d.is_accessor() != is_accessor(cur) {
        return false;
    }
    let to_obj = |v: &Option<Value>| v.as_ref().and_then(|v| v.as_object());
    match &cur.slot {
        Slot::Accessor { get, set } => !(d.get.is_some() && to_obj(&d.get) != *get || d.set.is_some() && to_obj(&d.set) != *set),
        Slot::Data(cv) => {
            if cur.writable() {
                return true;
            }
            if d.writable == Some(true) {
                return false;
            }
            d.value.as_ref().is_none_or(|v| Runtime::same_value(v, cv))
        }
    }
}

/// A completed property descriptor (§6.2.6.6) as a `Prop`.
fn complete(d: &PropDesc) -> Prop {
    let mut flags = 0;
    if d.enumerable == Some(true) {
        flags |= E;
    }
    if d.configurable == Some(true) {
        flags |= C;
    }
    let slot = if d.is_accessor() {
        Slot::Accessor { get: d.get.as_ref().and_then(|v| v.as_object()), set: d.set.as_ref().and_then(|v| v.as_object()) }
    } else {
        if d.writable == Some(true) {
            flags |= W;
        }
        Slot::Data(d.value.clone().unwrap_or(Value::Undefined))
    };
    Prop { slot, flags }
}

impl Runtime {
    /// (target, handler, trap) for a proxy operation.
    fn trap(&mut self, p: ObjId, name: Atom) -> Result<(ObjId, Value, Option<Value>), Value> {
        let (t, h) = match &self.heap.get(p).kind {
            Kind::Proxy(d) => (d.target, d.handler),
            _ => (None, None),
        };
        match (t, h) {
            (Some(t), Some(h)) => {
                let hv = Value::Object(h);
                // The handler may itself be a proxy (whose handler may be one...).
                let trap = self.deeper(|rt| rt.get_method(&hv, PropKey::Atom(name)))?;
                Ok((t, hv, trap))
            }
            _ => {
                let n = self.interner.atom_string(name);
                Err(self.type_error(&format!("Cannot perform '{}' on a proxy that has been revoked", n)))
            }
        }
    }

    /// Runs `f` one proxy level deeper. Trap-less operations forward to the
    /// target and handler lookups may hit another proxy, both by native
    /// recursion that no call or `run` counts, so they share the native
    /// depth budget: a chain of a million proxies throws RangeError instead
    /// of overflowing the Rust stack.
    fn deeper<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T, Value>) -> Result<T, Value> {
        if self.native_depth >= MAX_NATIVE_DEPTH {
            return Err(self.range_error("Maximum call stack size exceeded"));
        }
        self.native_depth += 1;
        let r = f(self);
        self.native_depth -= 1;
        r
    }

    fn invariant(&mut self, trap: &str, msg: &str) -> Value {
        self.type_error(&format!("'{}' on proxy: {}", trap, msg))
    }

    pub(crate) fn proxy_get(&mut self, p: ObjId, k: PropKey, receiver: &Value) -> Result<Value, Value> {
        let (t, h, trap) = self.trap(p, atoms::GET)?;
        let f = match trap {
            None => return self.deeper(|rt| rt.get_prop(t, k, receiver)),
            Some(f) => f,
        };
        let kv = self.key_to_value(k);
        let v = self.call_value(&f, &h, &[Value::Object(t), kv, receiver.clone()])?;
        if let Some(td) = self.get_own_property(t, k)? {
            if !td.configurable() {
                match &td.slot {
                    Slot::Data(tv) if !td.writable() && !Self::same_value(&v, tv) => {
                        return Err(self.invariant("get", "the result must match a non-writable, non-configurable data property of the target"));
                    }
                    Slot::Accessor { get: None, .. } if !v.is_undefined() => {
                        return Err(self.invariant("get", "the result must be undefined for a non-configurable accessor without a getter"));
                    }
                    _ => {}
                }
            }
        }
        Ok(v)
    }

    pub(crate) fn proxy_set(&mut self, p: ObjId, k: PropKey, v: Value, receiver: &Value) -> Result<bool, Value> {
        let (t, h, trap) = self.trap(p, atoms::SET)?;
        let f = match trap {
            None => return self.deeper(|rt| rt.set_prop(t, k, v, receiver)),
            Some(f) => f,
        };
        let kv = self.key_to_value(k);
        let r = self.call_value(&f, &h, &[Value::Object(t), kv, v.clone(), receiver.clone()])?;
        if !self.to_boolean(&r) {
            return Ok(false);
        }
        if let Some(td) = self.get_own_property(t, k)? {
            if !td.configurable() {
                match &td.slot {
                    Slot::Data(tv) if !td.writable() && !Self::same_value(&v, tv) => {
                        return Err(self.invariant("set", "cannot change a non-writable, non-configurable data property of the target"));
                    }
                    Slot::Accessor { set: None, .. } => {
                        return Err(self.invariant("set", "the target has a non-configurable accessor without a setter"));
                    }
                    _ => {}
                }
            }
        }
        Ok(true)
    }

    pub(crate) fn proxy_has(&mut self, p: ObjId, k: PropKey) -> Result<bool, Value> {
        let (t, h, trap) = self.trap(p, atoms::HAS)?;
        let f = match trap {
            None => return self.deeper(|rt| rt.has_property(t, k)),
            Some(f) => f,
        };
        let kv = self.key_to_value(k);
        let r = self.call_value(&f, &h, &[Value::Object(t), kv])?;
        let r = self.to_boolean(&r);
        if !r {
            if let Some(td) = self.get_own_property(t, k)? {
                if !td.configurable() {
                    return Err(self.invariant("has", "cannot report a non-configurable property of the target as missing"));
                }
                if !self.is_extensible(t)? {
                    return Err(self.invariant("has", "cannot report an existing property of a non-extensible target as missing"));
                }
            }
        }
        Ok(r)
    }

    pub(crate) fn proxy_delete(&mut self, p: ObjId, k: PropKey) -> Result<bool, Value> {
        let (t, h, trap) = self.trap(p, atoms::DELETE_PROPERTY)?;
        let f = match trap {
            None => return self.deeper(|rt| rt.delete(t, k)),
            Some(f) => f,
        };
        let kv = self.key_to_value(k);
        let r = self.call_value(&f, &h, &[Value::Object(t), kv])?;
        if !self.to_boolean(&r) {
            return Ok(false);
        }
        if let Some(td) = self.get_own_property(t, k)? {
            if !td.configurable() {
                return Err(self.invariant("deleteProperty", "cannot delete a non-configurable property of the target"));
            }
            if !self.is_extensible(t)? {
                return Err(self.invariant("deleteProperty", "cannot delete a property of a non-extensible target"));
            }
        }
        Ok(true)
    }

    pub(crate) fn proxy_get_own_property(&mut self, p: ObjId, k: PropKey) -> Result<Option<Prop>, Value> {
        let (t, h, trap) = self.trap(p, atoms::GET_OWN_PROPERTY_DESCRIPTOR)?;
        let f = match trap {
            None => return self.deeper(|rt| rt.get_own_property(t, k)),
            Some(f) => f,
        };
        let kv = self.key_to_value(k);
        let r = self.call_value(&f, &h, &[Value::Object(t), kv])?;
        if !r.is_undefined() && !r.is_object() {
            return Err(self.type_error("getOwnPropertyDescriptor trap returned neither object nor undefined"));
        }
        let td = self.get_own_property(t, k)?;
        const T: &str = "getOwnPropertyDescriptor";
        if r.is_undefined() {
            if let Some(td) = td {
                if !td.configurable() {
                    return Err(self.invariant(T, "cannot report a non-configurable property of the target as missing"));
                }
                if !self.is_extensible(t)? {
                    return Err(self.invariant(T, "cannot report an existing property of a non-extensible target as missing"));
                }
            }
            return Ok(None);
        }
        let ext = self.is_extensible(t)?;
        let d = self.to_property_descriptor(&r)?;
        let result = complete(&d);
        if !is_compatible(ext, &d, td.as_ref()) {
            return Err(self.invariant(T, "the result is incompatible with the target's property"));
        }
        if !result.configurable() {
            match &td {
                Some(td) if !td.configurable() => {
                    if !is_accessor(&result) && !result.writable() && td.writable() {
                        return Err(self.invariant(T, "cannot report a writable property of the target as non-writable and non-configurable"));
                    }
                }
                _ => return Err(self.invariant(T, "cannot report a missing or configurable property of the target as non-configurable")),
            }
        }
        Ok(Some(result))
    }

    pub(crate) fn proxy_define(&mut self, p: ObjId, k: PropKey, d: &PropDesc) -> Result<bool, Value> {
        let (t, h, trap) = self.trap(p, atoms::DEFINE_PROPERTY)?;
        let f = match trap {
            None => return self.deeper(|rt| rt.define_own_property(t, k, d)),
            Some(f) => f,
        };
        let kv = self.key_to_value(k);
        let o = self.new_plain_object();
        let put = |rt: &mut Runtime, a: Atom, v: Option<Value>| {
            if let Some(v) = v {
                rt.raw_set(o, PropKey::Atom(a), v, WEC);
            }
        };
        put(self, atoms::VALUE, d.value.clone());
        put(self, atoms::WRITABLE, d.writable.map(Value::Bool));
        put(self, atoms::GET, d.get.clone());
        put(self, atoms::SET, d.set.clone());
        put(self, atoms::ENUMERABLE, d.enumerable.map(Value::Bool));
        put(self, atoms::CONFIGURABLE, d.configurable.map(Value::Bool));
        let r = self.call_value(&f, &h, &[Value::Object(t), kv, Value::Object(o)])?;
        if !self.to_boolean(&r) {
            return Ok(false);
        }
        let td = self.get_own_property(t, k)?;
        let ext = self.is_extensible(t)?;
        let setting_config_false = d.configurable == Some(false);
        const T: &str = "defineProperty";
        match &td {
            None => {
                if !ext {
                    return Err(self.invariant(T, "cannot add a property to a non-extensible target"));
                }
                if setting_config_false {
                    return Err(self.invariant(T, "cannot define a non-configurable property that the target does not have"));
                }
            }
            Some(td) => {
                if !is_compatible(ext, d, Some(td)) {
                    return Err(self.invariant(T, "the descriptor is incompatible with the target's property"));
                }
                if setting_config_false && td.configurable() {
                    return Err(self.invariant(T, "cannot define as non-configurable a configurable property of the target"));
                }
                if !is_accessor(td) && !td.configurable() && td.writable() && d.writable == Some(false) {
                    return Err(self.invariant(T, "cannot make a non-configurable writable property of the target non-writable"));
                }
            }
        }
        Ok(true)
    }

    pub(crate) fn proxy_own_keys(&mut self, p: ObjId) -> Result<Vec<PropKey>, Value> {
        let (t, h, trap) = self.trap(p, atoms::OWN_KEYS)?;
        let f = match trap {
            None => return self.deeper(|rt| rt.own_keys(t)),
            Some(f) => f,
        };
        let r = self.call_value(&f, &h, &[Value::Object(t)])?;
        if !r.is_object() {
            return Err(self.type_error("ownKeys trap result must be an object"));
        }
        let items = self.list_from_array_like(&r)?;
        let mut out = Vec::with_capacity(items.len());
        for it in items {
            if !matches!(it, Value::String(_) | Value::Symbol(_)) {
                return Err(self.type_error("ownKeys trap result must contain only strings and symbols"));
            }
            let k = self.to_property_key(&it)?;
            if out.contains(&k) {
                return Err(self.type_error("ownKeys trap result contains duplicate entries"));
            }
            out.push(k);
        }
        let ext = self.is_extensible(t)?;
        let target_keys = self.own_keys(t)?;
        let mut configurable = Vec::new();
        let mut nonconfigurable = Vec::new();
        for k in target_keys {
            match self.get_own_property(t, k)? {
                Some(d) if !d.configurable() => nonconfigurable.push(k),
                _ => configurable.push(k),
            }
        }
        if ext && nonconfigurable.is_empty() {
            return Ok(out);
        }
        let mut unchecked: Vec<Option<PropKey>> = out.iter().copied().map(Some).collect();
        let mut take = |k: PropKey| match unchecked.iter_mut().find(|u| **u == Some(k)) {
            Some(u) => {
                *u = None;
                true
            }
            None => false,
        };
        for k in nonconfigurable {
            if !take(k) {
                return Err(self.invariant("ownKeys", "the result must include every non-configurable key of the target"));
            }
        }
        if ext {
            return Ok(out);
        }
        for k in configurable {
            if !take(k) {
                return Err(self.invariant("ownKeys", "the result must include every key of a non-extensible target"));
            }
        }
        if unchecked.iter().any(|u| u.is_some()) {
            return Err(self.invariant("ownKeys", "the result cannot add keys to a non-extensible target"));
        }
        Ok(out)
    }

    pub(crate) fn proxy_get_prototype_of(&mut self, p: ObjId) -> Result<Option<ObjId>, Value> {
        let (t, h, trap) = self.trap(p, atoms::GET_PROTOTYPE_OF)?;
        let f = match trap {
            None => return self.deeper(|rt| rt.get_prototype_of(t)),
            Some(f) => f,
        };
        let proto = match self.call_value(&f, &h, &[Value::Object(t)])? {
            Value::Object(o) => Some(o),
            Value::Null => None,
            _ => return Err(self.type_error("getPrototypeOf trap returned neither object nor null")),
        };
        if !self.is_extensible(t)? && self.get_prototype_of(t)? != proto {
            return Err(self.invariant("getPrototypeOf", "the result must be the prototype of a non-extensible target"));
        }
        Ok(proto)
    }

    pub(crate) fn proxy_set_prototype_of(&mut self, p: ObjId, proto: Option<ObjId>) -> Result<bool, Value> {
        let (t, h, trap) = self.trap(p, atoms::SET_PROTOTYPE_OF)?;
        let f = match trap {
            None => return self.deeper(|rt| rt.set_prototype_of(t, proto)),
            Some(f) => f,
        };
        let pv = proto.map(Value::Object).unwrap_or(Value::Null);
        let r = self.call_value(&f, &h, &[Value::Object(t), pv])?;
        if !self.to_boolean(&r) {
            return Ok(false);
        }
        if !self.is_extensible(t)? && self.get_prototype_of(t)? != proto {
            return Err(self.invariant("setPrototypeOf", "cannot change the prototype of a non-extensible target"));
        }
        Ok(true)
    }

    pub(crate) fn proxy_is_extensible(&mut self, p: ObjId) -> Result<bool, Value> {
        let (t, h, trap) = self.trap(p, atoms::IS_EXTENSIBLE)?;
        let f = match trap {
            None => return self.deeper(|rt| rt.is_extensible(t)),
            Some(f) => f,
        };
        let r = self.call_value(&f, &h, &[Value::Object(t)])?;
        let r = self.to_boolean(&r);
        if r != self.is_extensible(t)? {
            return Err(self.invariant("isExtensible", "the result must match the target's extensibility"));
        }
        Ok(r)
    }

    pub(crate) fn proxy_prevent_extensions(&mut self, p: ObjId) -> Result<bool, Value> {
        let (t, h, trap) = self.trap(p, atoms::PREVENT_EXTENSIONS)?;
        let f = match trap {
            None => return self.deeper(|rt| rt.prevent_extensions(t)),
            Some(f) => f,
        };
        let r = self.call_value(&f, &h, &[Value::Object(t)])?;
        let r = self.to_boolean(&r);
        if r && self.is_extensible(t)? {
            return Err(self.invariant("preventExtensions", "cannot report success while the target is still extensible"));
        }
        Ok(r)
    }

    pub(crate) fn proxy_call(&mut self, p: ObjId, this: Value, args: Vec<Value>) -> Result<Value, Value> {
        let (t, h, trap) = self.trap(p, atoms::APPLY)?;
        match trap {
            None => self.deeper(|rt| rt.call_value(&Value::Object(t), &this, &args)),
            Some(f) => {
                let a = self.new_array_from(args);
                self.call_value(&f, &h, &[Value::Object(t), this, Value::Object(a)])
            }
        }
    }

    pub(crate) fn proxy_construct(&mut self, p: ObjId, args: Vec<Value>, new_target: Value) -> Result<Value, Value> {
        let (t, h, trap) = self.trap(p, atoms::CONSTRUCT)?;
        match trap {
            None => self.deeper(|rt| rt.construct_value(&Value::Object(t), &args, Some(&new_target))),
            Some(f) => {
                let a = self.new_array_from(args);
                let r = self.call_value(&f, &h, &[Value::Object(t), Value::Object(a), new_target])?;
                if !r.is_object() {
                    return Err(self.type_error("proxy [[Construct]] must return an object"));
                }
                Ok(r)
            }
        }
    }
}
