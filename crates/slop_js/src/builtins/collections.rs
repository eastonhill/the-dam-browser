//! Map, Set, WeakMap, WeakSet (ECMA-262 §24). The weak collections hold their
//! keys strongly.

use super::R;
use crate::heap::*;
use crate::interner::{atoms, sym};
use crate::interp::Runtime;
use crate::ops::arg;
use crate::value::{ObjId, PropKey, Value};

#[derive(Copy, Clone, PartialEq, Eq)]
enum Which {
    Map,
    Set,
    WeakMap,
    WeakSet,
}

pub(crate) fn init(rt: &mut Runtime) {
    let op = rt.intr.object_proto;
    // Map
    let mp = rt.heap.alloc(Object::new(Some(op), Kind::Ordinary));
    rt.intr.map_proto = mp;
    let mc = rt.make_ctor("Map", 0, map_ctor, mp);
    rt.def_global("Map", Value::Object(mc));
    rt.def_getter_sym(mc, sym::SPECIES, "[Symbol.species]", super::promise::species);
    rt.def_fn(mc, "groupBy", 2, map_group_by);
    rt.def_fn(mp, "get", 1, map_get);
    rt.def_fn(mp, "set", 2, map_set);
    rt.def_fn(mp, "has", 1, map_has);
    rt.def_fn(mp, "delete", 1, map_delete);
    rt.def_fn(mp, "clear", 0, map_clear);
    rt.def_fn(mp, "forEach", 1, map_for_each);
    rt.def_fn(mp, "keys", 0, map_keys);
    rt.def_fn(mp, "values", 0, map_values);
    let e = rt.def_fn(mp, "entries", 0, map_entries);
    rt.intr.map_entries_fn = e;
    rt.raw_set(mp, PropKey::Sym(sym::ITERATOR), Value::Object(e), WC);
    rt.def_getter(mp, "size", map_size);
    rt.def_tag(mp, "Map");
    // Set
    let sp = rt.heap.alloc(Object::new(Some(op), Kind::Ordinary));
    rt.intr.set_proto = sp;
    let sc = rt.make_ctor("Set", 0, set_ctor, sp);
    rt.def_global("Set", Value::Object(sc));
    rt.def_getter_sym(sc, sym::SPECIES, "[Symbol.species]", super::promise::species);
    rt.def_fn(sp, "add", 1, set_add);
    rt.def_fn(sp, "has", 1, set_has);
    rt.def_fn(sp, "delete", 1, set_delete);
    rt.def_fn(sp, "clear", 0, set_clear);
    rt.def_fn(sp, "forEach", 1, set_for_each);
    rt.def_fn(sp, "entries", 0, set_entries);
    let v = rt.def_fn(sp, "values", 0, set_values);
    rt.intr.set_values_fn = v;
    rt.raw_set(sp, PropKey::Atom(atoms::KEYS), Value::Object(v), WC);
    rt.raw_set(sp, PropKey::Sym(sym::ITERATOR), Value::Object(v), WC);
    rt.def_getter(sp, "size", set_size);
    rt.def_fn(sp, "union", 1, set_union);
    rt.def_fn(sp, "intersection", 1, set_intersection);
    rt.def_fn(sp, "difference", 1, set_difference);
    rt.def_fn(sp, "symmetricDifference", 1, set_symmetric_difference);
    rt.def_fn(sp, "isSubsetOf", 1, set_is_subset_of);
    rt.def_fn(sp, "isSupersetOf", 1, set_is_superset_of);
    rt.def_fn(sp, "isDisjointFrom", 1, set_is_disjoint_from);
    rt.def_tag(sp, "Set");
    // WeakMap
    let wp = rt.heap.alloc(Object::new(Some(op), Kind::Ordinary));
    rt.intr.weakmap_proto = wp;
    let wc = rt.make_ctor("WeakMap", 0, weakmap_ctor, wp);
    rt.def_global("WeakMap", Value::Object(wc));
    rt.def_fn(wp, "get", 1, wm_get);
    rt.def_fn(wp, "set", 2, wm_set);
    rt.def_fn(wp, "has", 1, wm_has);
    rt.def_fn(wp, "delete", 1, wm_delete);
    rt.def_tag(wp, "WeakMap");
    // WeakSet
    let wsp = rt.heap.alloc(Object::new(Some(op), Kind::Ordinary));
    rt.intr.weakset_proto = wsp;
    let wsc = rt.make_ctor("WeakSet", 0, weakset_ctor, wsp);
    rt.def_global("WeakSet", Value::Object(wsc));
    rt.def_fn(wsp, "add", 1, ws_add);
    rt.def_fn(wsp, "has", 1, ws_has);
    rt.def_fn(wsp, "delete", 1, ws_delete);
    rt.def_tag(wsp, "WeakSet");
    // WeakRef / FinalizationRegistry: minimal strong stand-ins.
    let wrp = rt.heap.alloc(Object::new(Some(op), Kind::Ordinary));
    let wrc = rt.make_ctor("WeakRef", 1, weakref_ctor, wrp);
    rt.def_global("WeakRef", Value::Object(wrc));
    rt.def_fn(wrp, "deref", 0, weakref_deref);
    rt.def_tag(wrp, "WeakRef");
    // FinalizationRegistry: targets are held strongly, so callbacks never run;
    // registrations are kept only to answer `unregister`.
    let frp = rt.heap.alloc(Object::new(Some(op), Kind::Ordinary));
    let frc = rt.make_ctor("FinalizationRegistry", 1, finreg_ctor, frp);
    rt.def_global("FinalizationRegistry", Value::Object(frc));
    rt.def_fn(frp, "register", 2, finreg_register);
    rt.def_fn(frp, "unregister", 1, finreg_unregister);
    rt.def_tag(frp, "FinalizationRegistry");
}

fn data<'a>(rt: &'a mut Runtime, this: &Value, which: Which) -> Result<&'a mut MapData, Value> {
    let ok = match this {
        Value::Object(o) => matches!((&rt.heap.get(*o).kind, which), (Kind::Map(_), Which::Map) | (Kind::Set(_), Which::Set) | (Kind::WeakMap(_), Which::WeakMap) | (Kind::WeakSet(_), Which::WeakSet)),
        _ => false,
    };
    if !ok {
        return Err(rt.type_error("Method called on incompatible receiver"));
    }
    let o = this.as_object().unwrap_or_default();
    match &mut rt.heap.get_mut(o).kind {
        Kind::Map(m) | Kind::Set(m) | Kind::WeakMap(m) | Kind::WeakSet(m) => Ok(m),
        _ => Err(Value::Undefined),
    }
}

fn construct(rt: &mut Runtime, args: &[Value], which: Which) -> R {
    if rt.new_target.is_undefined() {
        return Err(rt.type_error("Constructor requires 'new'"));
    }
    let (default, kind) = match which {
        Which::Map => (rt.intr.map_proto, Kind::Map(Box::default())),
        Which::Set => (rt.intr.set_proto, Kind::Set(Box::default())),
        Which::WeakMap => (rt.intr.weakmap_proto, Kind::WeakMap(Box::default())),
        Which::WeakSet => (rt.intr.weakset_proto, Kind::WeakSet(Box::default())),
    };
    let proto = rt.proto_for_new(default)?;
    let o = rt.alloc(Object::new(Some(proto), kind));
    let ov = Value::Object(o);
    let iterable = arg(args, 0);
    if iterable.is_nullish() {
        return Ok(ov);
    }
    let is_map = matches!(which, Which::Map | Which::WeakMap);
    let adder_name = if is_map { atoms::SET } else { atoms::ADD };
    let adder = rt.get_o(o, PropKey::Atom(adder_name))?;
    if !rt.is_callable(&adder) {
        return Err(rt.type_error("adder is not a function"));
    }
    let rec = rt.get_iterator(&iterable)?;
    while let Some(item) = rt.iter_step(rec)? {
        let r = (|| -> Result<(), Value> {
            if is_map {
                let io = match &item {
                    Value::Object(io) => *io,
                    _ => return Err(rt.type_error("Iterator value is not an entry object")),
                };
                let k = rt.get_o(io, PropKey::Index(0))?;
                let v = rt.get_o(io, PropKey::Index(1))?;
                rt.call_value(&adder, &ov, &[k, v])?;
            } else {
                rt.call_value(&adder, &ov, &[item])?;
            }
            Ok(())
        })();
        if let Err(e) = r {
            let _ = rt.iter_close(rec);
            return Err(e);
        }
    }
    Ok(ov)
}

fn map_ctor(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    construct(rt, args, Which::Map)
}
fn set_ctor(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    construct(rt, args, Which::Set)
}
fn weakmap_ctor(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    construct(rt, args, Which::WeakMap)
}
fn weakset_ctor(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    construct(rt, args, Which::WeakSet)
}

pub(crate) fn map_get(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    Ok(data(rt, this, Which::Map)?.get(&arg(args, 0)).cloned().unwrap_or(Value::Undefined))
}
pub(crate) fn map_set(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    if data(rt, this, Which::Map)?.set(arg(args, 0), arg(args, 1)) {
        rt.charge(80);
    }
    Ok(this.clone())
}
pub(crate) fn map_has(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    Ok(Value::Bool(data(rt, this, Which::Map)?.has(&arg(args, 0))))
}
fn map_delete(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    Ok(Value::Bool(data(rt, this, Which::Map)?.delete(&arg(args, 0))))
}
fn map_clear(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    data(rt, this, Which::Map)?.clear();
    Ok(Value::Undefined)
}
fn map_size(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    Ok(Value::Number(data(rt, this, Which::Map)?.live as f64))
}

fn for_each(rt: &mut Runtime, this: &Value, args: &[Value], which: Which) -> R {
    data(rt, this, which)?;
    let f = arg(args, 0);
    if !rt.is_callable(&f) {
        return Err(rt.type_error("callback is not a function"));
    }
    let t = arg(args, 1);
    walk(rt, this.as_object().unwrap_or_default(), |rt, k, v| {
        let first = if which == Which::Set { k.clone() } else { v };
        rt.call_value(&f, &t, &[first, k, this.clone()])?;
        Ok(true)
    })?;
    Ok(Value::Undefined)
}

fn coll_data(rt: &mut Runtime, coll: ObjId) -> &mut MapData {
    match &mut rt.heap.get_mut(coll).kind {
        Kind::Map(m) | Kind::Set(m) => m,
        _ => unreachable!("coll_data on a non-Map/Set"),
    }
}

/// Calls `f` with each live entry of Map/Set `coll` in order, through a
/// cursor so that entries added meanwhile are visited and compaction keeps
/// the place; `f` returns false to stop. Returns whether the walk finished.
fn walk(rt: &mut Runtime, coll: ObjId, mut f: impl FnMut(&mut Runtime, Value, Value) -> Result<bool, Value>) -> Result<bool, Value> {
    let c = coll_data(rt, coll).open_cursor();
    let r = loop {
        let Some((k, v)) = coll_data(rt, coll).next_entry(c) else {
            break Ok(true);
        };
        rt.keep(&k);
        rt.keep(&v);
        match f(rt, k, v) {
            Ok(true) => {}
            other => break other,
        }
    };
    coll_data(rt, coll).close_cursor(c);
    r
}

fn map_for_each(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    for_each(rt, this, args, Which::Map)
}
fn set_for_each(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    for_each(rt, this, args, Which::Set)
}

fn make_iter(rt: &mut Runtime, this: &Value, which: Which, kind: IterKind) -> R {
    let cursor = data(rt, this, which)?.open_cursor();
    let obj: ObjId = this.as_object().unwrap_or_default();
    let (proto, state) = if which == Which::Map {
        (rt.intr.map_iter_proto, IterState::Map { obj, cursor, kind, done: false })
    } else {
        (rt.intr.set_iter_proto, IterState::Set { obj, cursor, kind, done: false })
    };
    Ok(Value::Object(rt.alloc(Object::new(Some(proto), Kind::Iter(Box::new(state))))))
}

fn map_keys(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    make_iter(rt, this, Which::Map, IterKind::Keys)
}
fn map_values(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    make_iter(rt, this, Which::Map, IterKind::Values)
}
fn map_entries(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    make_iter(rt, this, Which::Map, IterKind::Entries)
}

fn map_group_by(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let f = arg(args, 1);
    if !rt.is_callable(&f) {
        return Err(rt.type_error("callback is not a function"));
    }
    let p = rt.intr.map_proto;
    let out = rt.alloc(Object::new(Some(p), Kind::Map(Box::default())));
    let items = rt.iterate_to_vec(&arg(args, 0))?;
    for (i, it) in items.into_iter().enumerate() {
        let k = rt.call_value(&f, &Value::Undefined, &[it.clone(), Value::Number(i as f64)])?;
        let existing = match &rt.heap.get(out).kind {
            Kind::Map(m) => m.get(&k).cloned(),
            _ => None,
        };
        match existing {
            Some(Value::Object(a)) => {
                let len = rt.length_of(a)?;
                let ik = rt.index_key(len);
                rt.create_data_property(a, ik, it)?;
            }
            _ => {
                let a = rt.new_array_from(vec![it]);
                if let Kind::Map(m) = &mut rt.heap.get_mut(out).kind {
                    m.set(k, Value::Object(a));
                }
            }
        }
    }
    Ok(Value::Object(out))
}

pub(crate) fn set_add(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let k = arg(args, 0);
    if data(rt, this, Which::Set)?.add_if_absent(k) {
        rt.charge(80);
    }
    Ok(this.clone())
}
pub(crate) fn set_has(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    Ok(Value::Bool(data(rt, this, Which::Set)?.has(&arg(args, 0))))
}
fn set_delete(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    Ok(Value::Bool(data(rt, this, Which::Set)?.delete(&arg(args, 0))))
}
fn set_clear(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    data(rt, this, Which::Set)?.clear();
    Ok(Value::Undefined)
}
fn set_size(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    Ok(Value::Number(data(rt, this, Which::Set)?.live as f64))
}
fn set_values(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    make_iter(rt, this, Which::Set, IterKind::Values)
}
fn set_entries(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    make_iter(rt, this, Which::Set, IterKind::Entries)
}

fn weak_key(rt: &mut Runtime, k: &Value) -> Result<(), Value> {
    match k {
        Value::Object(_) => Ok(()),
        Value::Symbol(s) if !rt.interner.registry.values().any(|x| x == s) => Ok(()),
        _ => Err(rt.type_error("Invalid value used as weak map key")),
    }
}

fn wm_get(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    Ok(data(rt, this, Which::WeakMap)?.get(&arg(args, 0)).cloned().unwrap_or(Value::Undefined))
}
fn wm_set(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    data(rt, this, Which::WeakMap)?;
    weak_key(rt, &arg(args, 0))?;
    data(rt, this, Which::WeakMap)?.set(arg(args, 0), arg(args, 1));
    Ok(this.clone())
}
fn wm_has(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    Ok(Value::Bool(data(rt, this, Which::WeakMap)?.has(&arg(args, 0))))
}
fn wm_delete(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    Ok(Value::Bool(data(rt, this, Which::WeakMap)?.delete(&arg(args, 0))))
}
fn ws_add(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    data(rt, this, Which::WeakSet)?;
    weak_key(rt, &arg(args, 0))?;
    data(rt, this, Which::WeakSet)?.set(arg(args, 0), Value::Undefined);
    Ok(this.clone())
}
fn ws_has(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    Ok(Value::Bool(data(rt, this, Which::WeakSet)?.has(&arg(args, 0))))
}
fn ws_delete(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    Ok(Value::Bool(data(rt, this, Which::WeakSet)?.delete(&arg(args, 0))))
}

fn weakref_ctor(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    if rt.new_target.is_undefined() {
        return Err(rt.type_error("Constructor WeakRef requires 'new'"));
    }
    let t = arg(args, 0);
    if !t.is_object() {
        return Err(rt.type_error("WeakRef: target must be an object"));
    }
    let default = rt.get_str(rt.global, "WeakRef")?;
    let dp = match &default {
        Value::Object(c) => rt.get_o(*c, PropKey::Atom(atoms::PROTOTYPE))?.as_object().unwrap_or(rt.intr.object_proto),
        _ => rt.intr.object_proto,
    };
    let proto = rt.proto_for_new(dp)?;
    // AddToKeptObjects: the target lives at least until this job ends.
    if let Value::Object(target) = &t {
        rt.kept_alive.push(*target);
    }
    let o = rt.alloc(Object::new(Some(proto), Kind::WeakRef(t)));
    Ok(Value::Object(o))
}

fn weakref_deref(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    if let Value::Object(o) = this {
        if let Kind::WeakRef(v) = &rt.heap.get(*o).kind {
            let v = v.clone();
            if let Value::Object(target) = &v {
                rt.kept_alive.push(*target);
            }
            return Ok(v);
        }
    }
    Err(rt.type_error("WeakRef.prototype.deref called on incompatible receiver"))
}

fn finreg_ctor(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    if rt.new_target.is_undefined() {
        return Err(rt.type_error("Constructor FinalizationRegistry requires 'new'"));
    }
    if !rt.is_callable(&arg(args, 0)) {
        return Err(rt.type_error("FinalizationRegistry: cleanup must be callable"));
    }
    let default = rt.get_str(rt.global, "FinalizationRegistry")?;
    let dp = match &default {
        Value::Object(c) => rt.get_o(*c, PropKey::Atom(atoms::PROTOTYPE))?.as_object().unwrap_or(rt.intr.object_proto),
        _ => rt.intr.object_proto,
    };
    let proto = rt.proto_for_new(dp)?;
    // Unregister tokens (with their registration counts) live in a WeakMap-like table.
    Ok(Value::Object(rt.alloc(Object::new(Some(proto), Kind::WeakMap(Box::default())))))
}

fn finreg_this(rt: &mut Runtime, this: &Value) -> Result<ObjId, Value> {
    if let Value::Object(o) = this {
        let o = *o;
        let tagged = matches!(rt.heap.get(o).kind, Kind::WeakMap(_)) && {
            let t = rt.get_o(o, PropKey::Sym(sym::TO_STRING_TAG))?;
            matches!(t, Value::String(s) if s.to_rust_string() == "FinalizationRegistry")
        };
        if tagged {
            return Ok(o);
        }
    }
    Err(rt.type_error("Method called on incompatible receiver"))
}

fn can_be_held_weakly(rt: &Runtime, v: &Value) -> bool {
    match v {
        Value::Object(_) => true,
        Value::Symbol(s) => !rt.interner.registry.values().any(|x| x == s),
        _ => false,
    }
}

fn finreg_register(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let o = finreg_this(rt, this)?;
    let (target, held, token) = (arg(args, 0), arg(args, 1), arg(args, 2));
    if !can_be_held_weakly(rt, &target) {
        return Err(rt.type_error("FinalizationRegistry.prototype.register: invalid target"));
    }
    if Runtime::same_value(&target, &held) {
        return Err(rt.type_error("FinalizationRegistry.prototype.register: target and holdings must not be same"));
    }
    if !token.is_undefined() {
        if !can_be_held_weakly(rt, &token) {
            return Err(rt.type_error("FinalizationRegistry.prototype.register: invalid unregister token"));
        }
        if let Kind::WeakMap(m) = &mut rt.heap.get_mut(o).kind {
            let n = m.get(&token).and_then(|v| v.as_number()).unwrap_or(0.0);
            m.set(token, Value::Number(n + 1.0));
        }
    }
    Ok(Value::Undefined)
}

fn finreg_unregister(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let o = finreg_this(rt, this)?;
    let token = arg(args, 0);
    if !can_be_held_weakly(rt, &token) {
        return Err(rt.type_error("FinalizationRegistry.prototype.unregister: invalid unregister token"));
    }
    match &mut rt.heap.get_mut(o).kind {
        Kind::WeakMap(m) => Ok(Value::Bool(m.delete(&token))),
        _ => Ok(Value::Bool(false)),
    }
}

// ---- Set methods (ES2025 §24.2.4: union, intersection, ...) ----

/// The "set record" of GetSetRecord (§24.2.1.2).
struct SetRec {
    obj: Value,
    size: f64,
    has: Value,
    keys: Value,
}

fn get_set_record(rt: &mut Runtime, v: &Value) -> Result<SetRec, Value> {
    let o = match v {
        Value::Object(o) => *o,
        _ => return Err(rt.type_error("The argument must be a set-like object")),
    };
    let raw = rt.get_str(o, "size")?;
    let n = rt.to_num(&raw)?;
    if n.is_nan() {
        return Err(rt.type_error("The 'size' property of a set-like object must be a number"));
    }
    let size = n.trunc() + 0.0;
    if size < 0.0 {
        return Err(rt.range_error("The 'size' property of a set-like object must not be negative"));
    }
    let has = rt.get_str(o, "has")?;
    if !rt.is_callable(&has) {
        return Err(rt.type_error("The 'has' property of a set-like object must be a function"));
    }
    let keys = rt.get_str(o, "keys")?;
    if !rt.is_callable(&keys) {
        return Err(rt.type_error("The 'keys' property of a set-like object must be a function"));
    }
    Ok(SetRec { obj: v.clone(), size, has, keys })
}

/// GetIteratorFromMethod on `keys`, as an iterator record.
fn keys_iter(rt: &mut Runtime, r: &SetRec) -> Result<ObjId, Value> {
    let it = rt.call_value(&r.keys, &r.obj, &[])?;
    let io = match &it {
        Value::Object(o) => *o,
        _ => return Err(rt.type_error("keys() did not return an object")),
    };
    let next = rt.get_o(io, PropKey::Atom(atoms::NEXT))?;
    if !rt.is_callable(&next) {
        return Err(rt.type_error("The iterator's 'next' is not a function"));
    }
    Ok(rt.alloc(Object::new(None, Kind::IterRecord(Box::new(IterRecord { iter: it, next, done: false, array: None })))))
}

fn other_has(rt: &mut Runtime, r: &SetRec, e: &Value) -> Result<bool, Value> {
    let v = rt.call_value(&r.has, &r.obj, std::slice::from_ref(e))?;
    Ok(rt.to_boolean(&v))
}

fn canon(v: Value) -> Value {
    match v {
        Value::Number(n) if n == 0.0 => Value::Number(0.0),
        v => v,
    }
}

fn set_data(rt: &mut Runtime, set: ObjId) -> &mut MapData {
    match &mut rt.heap.get_mut(set).kind {
        Kind::Set(m) => m,
        _ => unreachable!("set_data on a non-Set"),
    }
}

fn set_has_key(rt: &mut Runtime, set: ObjId, k: &Value) -> bool {
    match &rt.heap.get(set).kind {
        Kind::Set(m) => m.has(k),
        _ => false,
    }
}

/// A new %Set% holding a copy of `this`'s elements.
fn copy_set(rt: &mut Runtime, this: ObjId) -> ObjId {
    let mut d = MapData::default();
    if let Kind::Set(m) = &rt.heap.get(this).kind {
        for e in &m.entries {
            if !e.key.is_empty() {
                d.set_key(e.key.clone(), Value::Undefined);
            }
        }
    }
    let p = rt.intr.set_proto;
    rt.alloc(Object::new(Some(p), Kind::Set(Box::new(d))))
}

fn set_this(rt: &mut Runtime, this: &Value) -> Result<(ObjId, f64), Value> {
    let n = data(rt, this, Which::Set)?.live as f64;
    Ok((this.as_object().unwrap_or_default(), n))
}

fn add_new(rt: &mut Runtime, set: ObjId, v: Value) {
    let d = set_data(rt, set);
    if !d.has(&v) {
        d.set(v, Value::Undefined);
    }
}

fn set_union(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let (o, _) = set_this(rt, this)?;
    let other = get_set_record(rt, &arg(args, 0))?;
    let rec = keys_iter(rt, &other)?;
    let out = copy_set(rt, o);
    while let Some(v) = rt.iter_step(rec)? {
        add_new(rt, out, canon(v));
    }
    Ok(Value::Object(out))
}

fn set_intersection(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let (o, size) = set_this(rt, this)?;
    let other = get_set_record(rt, &arg(args, 0))?;
    let p = rt.intr.set_proto;
    let out = rt.alloc(Object::new(Some(p), Kind::Set(Box::default())));
    if size <= other.size {
        walk(rt, o, |rt, e, _| {
            if other_has(rt, &other, &e)? {
                add_new(rt, out, e);
            }
            Ok(true)
        })?;
    } else {
        let rec = keys_iter(rt, &other)?;
        while let Some(v) = rt.iter_step(rec)? {
            let v = canon(v);
            if set_has_key(rt, o, &v) {
                add_new(rt, out, v);
            }
        }
    }
    Ok(Value::Object(out))
}

fn set_difference(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let (o, size) = set_this(rt, this)?;
    let other = get_set_record(rt, &arg(args, 0))?;
    let out = copy_set(rt, o);
    if size <= other.size {
        walk(rt, out, |rt, e, _| {
            if other_has(rt, &other, &e)? {
                set_data(rt, out).delete(&e);
            }
            Ok(true)
        })?;
    } else {
        let rec = keys_iter(rt, &other)?;
        while let Some(v) = rt.iter_step(rec)? {
            set_data(rt, out).delete(&v);
        }
    }
    Ok(Value::Object(out))
}

fn set_symmetric_difference(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let (o, _) = set_this(rt, this)?;
    let other = get_set_record(rt, &arg(args, 0))?;
    let rec = keys_iter(rt, &other)?;
    let out = copy_set(rt, o);
    while let Some(v) = rt.iter_step(rec)? {
        let v = canon(v);
        if set_has_key(rt, o, &v) {
            set_data(rt, out).delete(&v);
        } else {
            add_new(rt, out, v);
        }
    }
    Ok(Value::Object(out))
}

fn set_is_subset_of(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let (o, size) = set_this(rt, this)?;
    let other = get_set_record(rt, &arg(args, 0))?;
    if size > other.size {
        return Ok(Value::Bool(false));
    }
    let all = walk(rt, o, |rt, e, _| other_has(rt, &other, &e))?;
    Ok(Value::Bool(all))
}

fn set_is_superset_of(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let (o, size) = set_this(rt, this)?;
    let other = get_set_record(rt, &arg(args, 0))?;
    if size < other.size {
        return Ok(Value::Bool(false));
    }
    let rec = keys_iter(rt, &other)?;
    while let Some(v) = rt.iter_step(rec)? {
        if !set_has_key(rt, o, &v) {
            rt.iter_close(rec)?;
            return Ok(Value::Bool(false));
        }
    }
    Ok(Value::Bool(true))
}

fn set_is_disjoint_from(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let (o, size) = set_this(rt, this)?;
    let other = get_set_record(rt, &arg(args, 0))?;
    if size <= other.size {
        let disjoint = walk(rt, o, |rt, e, _| Ok(!other_has(rt, &other, &e)?))?;
        if !disjoint {
            return Ok(Value::Bool(false));
        }
    } else {
        let rec = keys_iter(rt, &other)?;
        while let Some(v) = rt.iter_step(rec)? {
            if set_has_key(rt, o, &v) {
                rt.iter_close(rec)?;
                return Ok(Value::Bool(false));
            }
        }
    }
    Ok(Value::Bool(true))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map_of<'a>(rt: &'a Runtime, v: &Value) -> &'a MapData {
        match &rt.heap.get(v.as_object().unwrap()).kind {
            Kind::Map(m) | Kind::Set(m) | Kind::WeakMap(m) | Kind::WeakSet(m) => m,
            _ => panic!("not a collection"),
        }
    }

    #[test]
    fn churned_collections_stay_small() {
        let mut rt = Runtime::new();
        // LRU eviction through abandoned `keys()` iterators: their cursors
        // are closed when the GC frees them.
        let m = rt
            .eval("var m = new Map(); for (var i = 0; i < 50000; i++) { m.set(i, i); if (m.size > 10) m.delete(m.keys().next().value) } m", "t.js")
            .unwrap();
        rt.gc();
        assert_eq!(map_of(&rt, &m).live, 10);
        assert!(map_of(&rt, &m).entries.len() < 1000, "entries grew to {}", map_of(&rt, &m).entries.len());
        assert_eq!(map_of(&rt, &m).open_cursors(), 0);
        // A Set used as a work queue.
        let s = rt.eval("var s = new Set([0]); for (var i = 1; i < 50000; i++) { s.add(i); s.delete(i - 1) } s", "t.js").unwrap();
        assert_eq!(map_of(&rt, &s).live, 1);
        assert!(map_of(&rt, &s).entries.len() < 20);
        // A WeakMap whose keys die: the GC deletes them, which compacts.
        let w = rt.eval("var w = new WeakMap(); for (var i = 0; i < 50000; i++) w.set({}, i); w", "t.js").unwrap();
        rt.gc();
        assert!(map_of(&rt, &w).entries.len() < 20, "weak entries {}", map_of(&rt, &w).entries.len());
        // clear() frees the vector too.
        let c = rt.eval("var c = new Map(); for (var i = 0; i < 1000; i++) c.set(i, i); c.clear(); c", "t.js").unwrap();
        assert_eq!(map_of(&rt, &c).entries.capacity(), 0);
    }
}
