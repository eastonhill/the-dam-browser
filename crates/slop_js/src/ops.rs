//! Abstract operations of ECMA-262 §7: type conversion, comparison and the
//! object internal methods ([[Get]], [[Set]], [[DefineOwnProperty]], ...),
//! including the exotic behaviour of arrays, strings, typed arrays, proxies and
//! host objects.

use crate::bigint::BigInt;
use crate::heap::*;
use crate::interner::{atoms, sym};
use crate::interp::{ErrKind, Runtime};
use crate::numconv;
use crate::value::{JsStr, ObjId, PropKey, PropertyKey, Value};

#[derive(Default, Clone)]
pub struct PropDesc {
    pub value: Option<Value>,
    pub get: Option<Value>,
    pub set: Option<Value>,
    pub writable: Option<bool>,
    pub enumerable: Option<bool>,
    pub configurable: Option<bool>,
}

impl PropDesc {
    pub fn data(v: Value, flags: u8) -> PropDesc {
        PropDesc { value: Some(v), get: None, set: None, writable: Some(flags & W != 0), enumerable: Some(flags & E != 0), configurable: Some(flags & C != 0) }
    }
    pub fn is_accessor(&self) -> bool {
        self.get.is_some() || self.set.is_some()
    }
    pub fn is_data(&self) -> bool {
        self.value.is_some() || self.writable.is_some()
    }
}

#[derive(Copy, Clone, PartialEq, Eq)]
pub enum Hint {
    Default,
    Number,
    String,
}

pub fn arg(args: &[Value], i: usize) -> Value {
    args.get(i).cloned().unwrap_or(Value::Undefined)
}

impl Runtime {
    // ---- keys ----

    pub fn key_to_value(&self, k: PropKey) -> Value {
        match k {
            PropKey::Index(i) => Value::String(JsStr::new(&i.to_string())),
            PropKey::Atom(a) => Value::String(self.interner.get(a).clone()),
            PropKey::Sym(s) => Value::Symbol(s),
        }
    }
    pub fn key_to_public(&self, k: PropKey) -> PropertyKey {
        match k {
            PropKey::Index(i) => PropertyKey::Index(i),
            PropKey::Atom(a) => PropertyKey::String(self.interner.get(a).clone()),
            PropKey::Sym(s) => PropertyKey::Symbol(s),
        }
    }
    pub fn public_to_key(&mut self, k: &PropertyKey) -> PropKey {
        match k {
            PropertyKey::Index(i) => {
                if *i == u32::MAX {
                    self.interner.key_str("4294967295")
                } else {
                    PropKey::Index(*i)
                }
            }
            PropertyKey::String(s) => self.interner.key(s),
            PropertyKey::Symbol(s) => PropKey::Sym(*s),
        }
    }
    pub fn key(&mut self, s: &str) -> PropKey {
        self.interner.key_str(s)
    }
    /// ToPropertyKey (§7.1.19).
    pub fn to_property_key(&mut self, v: &Value) -> Result<PropKey, Value> {
        match v {
            Value::Number(n) => {
                let i = *n as u32;
                if i as f64 == *n && i != u32::MAX && !(*n == 0.0 && n.is_sign_negative()) {
                    return Ok(PropKey::Index(i));
                }
                if *n == 0.0 {
                    return Ok(PropKey::Index(0));
                }
                let s = numconv::num_to_string(*n);
                Ok(self.interner.key_str(&s))
            }
            Value::String(s) => Ok(self.interner.key(s)),
            Value::Symbol(s) => Ok(PropKey::Sym(*s)),
            Value::Object(_) => {
                let p = self.to_primitive(v, Hint::String)?;
                match p {
                    Value::Symbol(s) => Ok(PropKey::Sym(s)),
                    other => {
                        let s = self.to_js_string(&other)?;
                        Ok(self.interner.key(&s))
                    }
                }
            }
            other => {
                let s = self.to_js_string(other)?;
                Ok(self.interner.key(&s))
            }
        }
    }

    // ---- conversions ----

    pub fn to_boolean(&self, v: &Value) -> bool {
        match v {
            Value::Undefined | Value::Null => false,
            Value::Bool(b) => *b,
            Value::Number(n) => !(*n == 0.0 || n.is_nan()),
            Value::String(s) => !s.is_empty(),
            Value::BigInt(b) => !b.is_zero(),
            Value::Symbol(_) => true,
            Value::Object(o) => self.html_dda != Some(*o),
        }
    }

    /// ToPrimitive (§7.1.1).
    pub fn to_primitive(&mut self, v: &Value, hint: Hint) -> Result<Value, Value> {
        let o = match v {
            Value::Object(o) => *o,
            _ => return Ok(v.clone()),
        };
        let exotic = self.get_method(v, PropKey::Sym(sym::TO_PRIMITIVE))?;
        if let Some(f) = exotic {
            let h = match hint {
                Hint::Default => "default",
                Hint::Number => "number",
                Hint::String => "string",
            };
            let r = self.call_value(&f, v, &[Value::str(h)])?;
            if r.is_object() {
                return Err(self.type_error("Cannot convert object to primitive value"));
            }
            return Ok(r);
        }
        let order = if hint == Hint::String { [atoms::TO_STRING, atoms::VALUE_OF] } else { [atoms::VALUE_OF, atoms::TO_STRING] };
        for name in order {
            let m = self.get_prop(o, PropKey::Atom(name), v)?;
            if self.is_callable(&m) {
                let r = self.call_value(&m, v, &[])?;
                if !r.is_object() {
                    return Ok(r);
                }
            }
        }
        Err(self.type_error("Cannot convert object to primitive value"))
    }

    pub fn to_num(&mut self, v: &Value) -> Result<f64, Value> {
        match v {
            Value::Number(n) => Ok(*n),
            Value::Undefined => Ok(f64::NAN),
            Value::Null => Ok(0.0),
            Value::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
            Value::String(s) => Ok(numconv::str_to_number(s.as_slice())),
            Value::Symbol(_) => Err(self.type_error("Cannot convert a Symbol value to a number")),
            Value::BigInt(_) => Err(self.type_error("Cannot convert a BigInt value to a number")),
            Value::Object(_) => {
                let p = self.to_primitive(v, Hint::Number)?;
                self.to_num(&p)
            }
        }
    }

    /// ToNumeric (§7.1.3): a Number or a BigInt.
    pub fn to_numeric(&mut self, v: &Value) -> Result<Value, Value> {
        match v {
            Value::Number(_) | Value::BigInt(_) => Ok(v.clone()),
            Value::Object(_) => {
                let p = self.to_primitive(v, Hint::Number)?;
                if let Value::BigInt(_) = p {
                    return Ok(p);
                }
                Ok(Value::Number(self.to_num(&p)?))
            }
            _ => Ok(Value::Number(self.to_num(v)?)),
        }
    }

    /// ToBigInt (§7.1.13).
    pub fn to_bigint(&mut self, v: &Value) -> Result<std::rc::Rc<BigInt>, Value> {
        let p = self.to_primitive(v, Hint::Number)?;
        match &p {
            Value::BigInt(b) => Ok(b.clone()),
            Value::Bool(b) => Ok(std::rc::Rc::new(BigInt::from_u64(*b as u64))),
            Value::String(s) => {
                let t = s.to_rust_string();
                match BigInt::parse_str(&t) {
                    Some(b) => Ok(std::rc::Rc::new(b)),
                    None => Err(self.syntax_error(&format!("Cannot convert {} to a BigInt", t))),
                }
            }
            _ => {
                let d = self.describe(&p);
                Err(self.type_error(&format!("Cannot convert {} to a BigInt", d)))
            }
        }
    }

    pub fn to_js_string(&mut self, v: &Value) -> Result<JsStr, Value> {
        match v {
            Value::String(s) => Ok(s.clone()),
            Value::Number(n) => Ok(self.num_str(*n)),
            Value::Undefined => Ok(self.interner.get(atoms::UNDEFINED).clone()),
            Value::Null => Ok(self.interner.get(atoms::NULL).clone()),
            Value::Bool(b) => Ok(self.interner.get(if *b { atoms::TRUE } else { atoms::FALSE }).clone()),
            Value::Symbol(_) => Err(self.type_error("Cannot convert a Symbol value to a string")),
            Value::BigInt(b) => Ok(JsStr::new(&b.to_string_radix(10))),
            Value::Object(_) => {
                let p = self.to_primitive(v, Hint::String)?;
                self.to_js_string(&p)
            }
        }
    }

    pub fn num_str(&mut self, n: f64) -> JsStr {
        // Small non-negative integers are extremely common (array indices).
        if n >= 0.0 && n < 256.0 && n.fract() == 0.0 {
            let i = n as usize;
            if let Some(s) = self.small_ints.get(i) {
                return s.clone();
            }
        }
        if let Some((buf, i)) = numconv::int_units(n) {
            return JsStr::from_slice(&buf[i..]);
        }
        JsStr::new(&numconv::num_to_string(n))
    }

    pub fn to_object(&mut self, v: &Value) -> Result<ObjId, Value> {
        match v {
            Value::Object(o) => Ok(*o),
            Value::Undefined | Value::Null => Err(self.type_error("Cannot convert undefined or null to object")),
            Value::Bool(b) => Ok(self.alloc(Object::new(Some(self.intr.boolean_proto), Kind::Boolean(*b)))),
            Value::Number(n) => Ok(self.alloc(Object::new(Some(self.intr.number_proto), Kind::Number(*n)))),
            Value::String(s) => Ok(self.alloc(Object::new(Some(self.intr.string_proto), Kind::String(s.clone())))),
            Value::Symbol(s) => Ok(self.alloc(Object::new(Some(self.intr.symbol_proto), Kind::Symbol(*s)))),
            Value::BigInt(b) => Ok(self.alloc(Object::new(Some(self.intr.bigint_proto), Kind::BigInt(b.clone())))),
        }
    }

    /// The prototype used for property lookup on a primitive.
    pub fn proto_of_primitive(&self, v: &Value) -> Option<ObjId> {
        match v {
            Value::Bool(_) => Some(self.intr.boolean_proto),
            Value::Number(_) => Some(self.intr.number_proto),
            Value::String(_) => Some(self.intr.string_proto),
            Value::Symbol(_) => Some(self.intr.symbol_proto),
            Value::BigInt(_) => Some(self.intr.bigint_proto),
            _ => None,
        }
    }

    pub fn to_integer_or_inf(&mut self, v: &Value) -> Result<f64, Value> {
        let n = self.to_num(v)?;
        Ok(if n.is_nan() { 0.0 } else { n.trunc() + 0.0 })
    }
    pub fn to_length(&mut self, v: &Value) -> Result<f64, Value> {
        let n = self.to_integer_or_inf(v)?;
        Ok(n.clamp(0.0, 9007199254740991.0))
    }
    pub fn to_int32(&mut self, v: &Value) -> Result<i32, Value> {
        if let Value::Number(n) = v {
            return Ok(numconv::to_int32(*n));
        }
        Ok(numconv::to_int32(self.to_num(v)?))
    }
    pub fn to_uint32(&mut self, v: &Value) -> Result<u32, Value> {
        if let Value::Number(n) = v {
            return Ok(numconv::to_uint32(*n));
        }
        Ok(numconv::to_uint32(self.to_num(v)?))
    }
    /// ToIndex (§7.1.22).
    pub fn to_index(&mut self, v: &Value) -> Result<usize, Value> {
        if v.is_undefined() {
            return Ok(0);
        }
        let n = self.to_integer_or_inf(v)?;
        if !(0.0..=9007199254740991.0).contains(&n) {
            return Err(self.range_error("Invalid index"));
        }
        Ok(n as usize)
    }
    /// Relative index argument (slice, at, ...) clamped to [0, len].
    pub fn rel_index(&mut self, v: &Value, len: f64, default: f64) -> Result<f64, Value> {
        if v.is_undefined() {
            return Ok(default);
        }
        let n = self.to_integer_or_inf(v)?;
        Ok(if n < 0.0 { (len + n).max(0.0) } else { n.min(len) })
    }

    pub fn type_of(&self, v: &Value) -> &'static str {
        match v {
            Value::Undefined => "undefined",
            Value::Null => "object",
            Value::Bool(_) => "boolean",
            Value::Number(_) => "number",
            Value::String(_) => "string",
            Value::Symbol(_) => "symbol",
            Value::BigInt(_) => "bigint",
            Value::Object(o) if self.html_dda == Some(*o) => "undefined",
            Value::Object(o) => {
                if self.heap.get(*o).is_callable() {
                    "function"
                } else {
                    "object"
                }
            }
        }
    }

    pub fn is_callable(&self, v: &Value) -> bool {
        match v {
            Value::Object(o) => self.heap.get(*o).is_callable(),
            _ => false,
        }
    }

    pub fn is_constructor(&self, v: &Value) -> bool {
        match v {
            Value::Object(o) => match &self.heap.get(*o).kind {
                Kind::Closure(c) => {
                    let p = &c.proto;
                    p.is_class_ctor() || (p.kind == crate::ast::FuncKind::Normal && !p.is_async && !p.is_generator)
                }
                Kind::Native(n) => n.ctor != Ctor::None,
                Kind::Bound(b) => self.is_constructor(&Value::Object(b.target)),
                Kind::Proxy(p) => p.constructor,
                _ => false,
            },
            _ => false,
        }
    }

    pub fn is_array(&mut self, v: &Value) -> Result<bool, Value> {
        let mut cur = match v {
            Value::Object(o) => *o,
            _ => return Ok(false),
        };
        loop {
            match &self.heap.get(cur).kind {
                Kind::Array(_) => return Ok(true),
                Kind::Proxy(p) => match p.target {
                    Some(t) => cur = t,
                    None => return Err(self.type_error("Cannot perform 'IsArray' on a proxy that has been revoked")),
                },
                _ => return Ok(false),
            }
        }
    }

    // ---- comparison ----

    pub fn strict_equals(a: &Value, b: &Value) -> bool {
        match (a, b) {
            (Value::Number(x), Value::Number(y)) => x == y,
            (Value::String(x), Value::String(y)) => x == y,
            (Value::Undefined, Value::Undefined) | (Value::Null, Value::Null) => true,
            (Value::Bool(x), Value::Bool(y)) => x == y,
            (Value::Symbol(x), Value::Symbol(y)) => x == y,
            (Value::Object(x), Value::Object(y)) => x == y,
            (Value::BigInt(x), Value::BigInt(y)) => x == y,
            _ => false,
        }
    }
    pub fn same_value(a: &Value, b: &Value) -> bool {
        match (a, b) {
            (Value::Number(x), Value::Number(y)) => (x.is_nan() && y.is_nan()) || (x == y && x.is_sign_negative() == y.is_sign_negative()),
            _ => Self::strict_equals(a, b),
        }
    }
    pub fn same_value_zero(a: &Value, b: &Value) -> bool {
        match (a, b) {
            (Value::Number(x), Value::Number(y)) => (x.is_nan() && y.is_nan()) || x == y,
            _ => Self::strict_equals(a, b),
        }
    }
    /// IsLooselyEqual (§7.2.14).
    pub fn loose_equals(&mut self, a: &Value, b: &Value) -> Result<bool, Value> {
        match (a, b) {
            (Value::Undefined | Value::Null, Value::Undefined | Value::Null) => Ok(true),
            (Value::Number(_), Value::Number(_))
            | (Value::String(_), Value::String(_))
            | (Value::Bool(_), Value::Bool(_))
            | (Value::Symbol(_), Value::Symbol(_))
            | (Value::BigInt(_), Value::BigInt(_))
            | (Value::Object(_), Value::Object(_)) => Ok(Self::strict_equals(a, b)),
            (Value::Undefined | Value::Null, Value::Object(o)) | (Value::Object(o), Value::Undefined | Value::Null) => Ok(self.html_dda == Some(*o)),
            (Value::Undefined | Value::Null, _) | (_, Value::Undefined | Value::Null) => Ok(false),
            (Value::Number(x), Value::String(s)) => Ok(*x == numconv::str_to_number(s.as_slice())),
            (Value::String(s), Value::Number(y)) => Ok(numconv::str_to_number(s.as_slice()) == *y),
            (Value::BigInt(x), Value::String(s)) | (Value::String(s), Value::BigInt(x)) => Ok(BigInt::parse_str(&s.to_rust_string()).is_some_and(|y| **x == y)),
            (Value::BigInt(x), Value::Number(n)) | (Value::Number(n), Value::BigInt(x)) => Ok(x.cmp_f64(*n) == Some(std::cmp::Ordering::Equal)),
            (Value::Bool(x), _) => {
                let n = Value::Number(if *x { 1.0 } else { 0.0 });
                self.loose_equals(&n, b)
            }
            (_, Value::Bool(y)) => {
                let n = Value::Number(if *y { 1.0 } else { 0.0 });
                self.loose_equals(a, &n)
            }
            (Value::Object(_), _) => {
                let p = self.to_primitive(a, Hint::Default)?;
                self.loose_equals(&p, b)
            }
            (_, Value::Object(_)) => {
                let p = self.to_primitive(b, Hint::Default)?;
                self.loose_equals(a, &p)
            }
            _ => Ok(false),
        }
    }

    /// a < b (§7.2.13); `None` when either operand is NaN.
    pub fn less_than(&mut self, a: &Value, b: &Value, left_first: bool) -> Result<Option<bool>, Value> {
        if let (Value::Number(x), Value::Number(y)) = (a, b) {
            return Ok(x.partial_cmp(y).map(|o| o == std::cmp::Ordering::Less));
        }
        let (pa, pb) = if left_first {
            let pa = self.to_primitive(a, Hint::Number)?;
            let pb = self.to_primitive(b, Hint::Number)?;
            (pa, pb)
        } else {
            let pb = self.to_primitive(b, Hint::Number)?;
            let pa = self.to_primitive(a, Hint::Number)?;
            (pa, pb)
        };
        if let (Value::String(x), Value::String(y)) = (&pa, &pb) {
            return Ok(Some(x.as_slice() < y.as_slice()));
        }
        use std::cmp::Ordering;
        match (&pa, &pb) {
            (Value::BigInt(x), Value::String(s)) => return Ok(BigInt::parse_str(&s.to_rust_string()).map(|y| x.cmp_big(&y) == Ordering::Less)),
            (Value::String(s), Value::BigInt(y)) => return Ok(BigInt::parse_str(&s.to_rust_string()).map(|x| x.cmp_big(y) == Ordering::Less)),
            _ => {}
        }
        let x = self.to_numeric(&pa)?;
        let y = self.to_numeric(&pb)?;
        Ok(match (&x, &y) {
            (Value::BigInt(a), Value::BigInt(b)) => Some(a.cmp_big(b) == Ordering::Less),
            (Value::BigInt(a), Value::Number(n)) => a.cmp_f64(*n).map(|o| o == Ordering::Less),
            (Value::Number(n), Value::BigInt(b)) => b.cmp_f64(*n).map(|o| o == Ordering::Greater),
            (Value::Number(a), Value::Number(b)) => a.partial_cmp(b).map(|o| o == Ordering::Less),
            _ => None,
        })
    }

    /// InstanceofOperator (§13.10.2).
    pub fn instance_of(&mut self, v: &Value, target: &Value) -> Result<bool, Value> {
        if !target.is_object() {
            return Err(self.type_error("Right-hand side of 'instanceof' is not callable"));
        }
        let m = self.get_method(target, PropKey::Sym(sym::HAS_INSTANCE))?;
        if let Some(m) = m {
            // The default Function.prototype[@@hasInstance] is the common case.
            if let Value::Object(mo) = &m {
                if *mo == self.intr.has_instance {
                    return self.ordinary_has_instance(target, v);
                }
            }
            let r = self.call_value(&m, target, std::slice::from_ref(v))?;
            return Ok(self.to_boolean(&r));
        }
        if !self.is_callable(target) {
            return Err(self.type_error("Right-hand side of 'instanceof' is not callable"));
        }
        self.ordinary_has_instance(target, v)
    }

    pub fn ordinary_has_instance(&mut self, c: &Value, v: &Value) -> Result<bool, Value> {
        let co = match c {
            Value::Object(o) if self.is_callable(c) => *o,
            _ => return Ok(false),
        };
        if let Kind::Bound(b) = &self.heap.get(co).kind {
            let t = Value::Object(b.target);
            return self.instance_of(v, &t);
        }
        let mut o = match v {
            Value::Object(o) => *o,
            _ => return Ok(false),
        };
        let p = self.get_prop(co, PropKey::Atom(atoms::PROTOTYPE), c)?;
        let p = match p {
            Value::Object(p) => p,
            _ => return Err(self.type_error("Function has non-object prototype in instanceof check")),
        };
        let mut guard = 0;
        loop {
            match self.get_prototype_of(o)? {
                Some(x) => {
                    if x == p {
                        return Ok(true);
                    }
                    o = x;
                }
                None => return Ok(false),
            }
            guard += 1;
            if guard > 1_000_000 {
                return Ok(false);
            }
        }
    }

    // ---- property access ----

    /// GetMethod (§7.3.11).
    pub fn get_method(&mut self, v: &Value, k: PropKey) -> Result<Option<Value>, Value> {
        let f = self.get_v(v, k)?;
        if f.is_nullish() {
            return Ok(None);
        }
        if !self.is_callable(&f) {
            let name = self.interner.key_to_str(k);
            return Err(self.type_error(&format!("{} is not a function", name)));
        }
        Ok(Some(f))
    }

    /// GetV: property of any value (primitives use their wrapper prototype).
    pub fn get_v(&mut self, base: &Value, k: PropKey) -> Result<Value, Value> {
        match base {
            Value::Object(o) => self.get_prop(*o, k, base),
            Value::String(s) => {
                match k {
                    PropKey::Index(i) => {
                        if let Some(u) = s.as_slice().get(i as usize) {
                            return Ok(self.char_str(*u));
                        }
                    }
                    PropKey::Atom(a) if a == atoms::LENGTH => return Ok(Value::Number(s.len() as f64)),
                    _ => {}
                }
                self.get_prop(self.intr.string_proto, k, base)
            }
            Value::Undefined | Value::Null => {
                let name = self.interner.key_to_str(k);
                let what = if base.is_null() { "null" } else { "undefined" };
                Err(self.type_error(&format!("Cannot read properties of {} (reading '{}')", what, name)))
            }
            _ => match self.proto_of_primitive(base) {
                Some(p) => self.get_prop(p, k, base),
                None => Ok(Value::Undefined),
            },
        }
    }

    /// One-code-unit string (cached for Latin-1).
    pub fn char_str(&mut self, u: u16) -> Value {
        if (u as usize) < self.char_strs.len() {
            return Value::String(self.char_strs[u as usize].clone());
        }
        Value::String(JsStr::from_units(vec![u]))
    }

    fn hook_key(&self, k: PropKey) -> Option<PropertyKey> {
        match k {
            PropKey::Sym(_) => None,
            _ => Some(self.key_to_public(k)),
        }
    }

    /// Lazily populates `length` and `name` on a freshly created closure.
    #[inline]
    pub fn materialize_fn_props(&mut self, o: ObjId) {
        let info = match &mut self.heap.get_mut(o).kind {
            Kind::Closure(c) if c.lazy_fn_props => {
                c.lazy_fn_props = false;
                Some((c.proto.length, c.proto.name))
            }
            _ => None,
        };
        if let Some((length, name_atom)) = info {
            let name = Value::String(self.interner.get(name_atom).clone());
            if self.heap.get(o).props.is_empty() {
                let shape = self.fn_shape.get_or_insert_with(|| Shape::of(&[PropKey::Atom(atoms::LENGTH), PropKey::Atom(atoms::NAME)])).clone();
                self.heap.get_mut(o).props.init_shaped2(shape, Prop::data(Value::Number(length as f64), C), Prop::data(name, C));
            } else {
                let obj = self.heap.get_mut(o);
                obj.props.insert(PropKey::Atom(atoms::LENGTH), Prop::data(Value::Number(length as f64), C));
                obj.props.insert(PropKey::Atom(atoms::NAME), Prop::data(name, C));
            }
            self.heap.maybe_bump_proto_epoch(o);
        }
    }

    /// Lazily creates the `length`/`name` and `prototype` properties of an ordinary function.
    pub fn materialize(&mut self, o: ObjId) {
        self.materialize_fn_props(o);
        let lazy = matches!(&self.heap.get(o).kind, Kind::Closure(c) if c.lazy_proto);
        if !lazy {
            return;
        }
        if let Kind::Closure(c) = &mut self.heap.get_mut(o).kind {
            c.lazy_proto = false;
        }
        let proto = self.new_plain_object();
        self.heap.get_mut(proto).props.insert(PropKey::Atom(atoms::CONSTRUCTOR), Prop::data(Value::Object(o), WC));
        self.heap.get_mut(o).props.insert(PropKey::Atom(atoms::PROTOTYPE), Prop::data(Value::Object(proto), W));
        self.heap.maybe_bump_proto_epoch(o);
    }

    /// [[Get]] (§10.1.8) with exotic objects handled inline.
    pub fn get_prop(&mut self, o: ObjId, k: PropKey, receiver: &Value) -> Result<Value, Value> {
        let mut cur = o;
        let mut guard = 0u32;
        loop {
            let obj = self.heap.get(cur);
            match &obj.kind {
                Kind::Array(a) => match k {
                    PropKey::Index(i) => {
                        if let Some(Some(v)) = a.elems.get(i as usize) {
                            let v = v.clone();
                            self.keep(&v);
                            return Ok(v);
                        }
                    }
                    PropKey::Atom(x) if x == atoms::LENGTH => return Ok(Value::Number(a.len as f64)),
                    _ => {}
                },
                Kind::String(s) => match k {
                    PropKey::Index(i) => {
                        if let Some(u) = s.as_slice().get(i as usize) {
                            let u = *u;
                            return Ok(self.char_str(u));
                        }
                    }
                    PropKey::Atom(x) if x == atoms::LENGTH => return Ok(Value::Number(s.len() as f64)),
                    _ => {}
                },
                Kind::TypedArray(_) => {
                    if let Some(i) = self.typed_numeric_key(cur, k) {
                        return Ok(i.and_then(|i| self.typed_get(cur, i)).unwrap_or(Value::Undefined));
                    }
                }
                Kind::Arguments(Some(_)) => {
                    if let Some(v) = self.args_map_get(cur, k) {
                        return Ok(v);
                    }
                }
                Kind::Proxy(_) => return self.proxy_get(cur, k, receiver),
                Kind::Closure(c) => {
                    if c.lazy_proto && k == PropKey::Atom(atoms::PROTOTYPE) {
                        self.materialize(cur);
                        continue;
                    }
                    if c.lazy_fn_props && (k == PropKey::Atom(atoms::LENGTH) || k == PropKey::Atom(atoms::NAME)) {
                        self.materialize_fn_props(cur);
                        continue;
                    }
                }
                _ => {}
            }
            if let Some(h) = &obj.host {
                if let Some(hooks) = &h.hooks {
                    if let Some(pk) = self.hook_key(k) {
                        let hooks = hooks.clone();
                        let this = Value::Object(cur);
                        if let Some(v) = hooks.get(self, &this, &pk)? {
                            self.keep(&v);
                            return Ok(v);
                        }
                    }
                }
            }
            let obj = self.heap.get(cur);
            if let Some(p) = obj.props.get(k) {
                match &p.slot {
                    Slot::Data(v) => {
                        let v = v.clone();
                        self.keep(&v);
                        return Ok(v);
                    }
                    Slot::Accessor { get, .. } => {
                        return match *get {
                            Some(g) => self.call_value(&Value::Object(g), receiver, &[]),
                            None => Ok(Value::Undefined),
                        };
                    }
                }
            }
            match obj.proto {
                Some(p) => cur = p,
                None => return Ok(Value::Undefined),
            }
            guard += 1;
            if guard > 100_000 {
                return Err(self.range_error("Prototype chain too long"));
            }
        }
    }

    /// Convenience: `obj[k]` with the object as receiver.
    pub fn get_o(&mut self, o: ObjId, k: PropKey) -> Result<Value, Value> {
        self.get_prop(o, k, &Value::Object(o))
    }
    pub fn get_str(&mut self, o: ObjId, name: &str) -> Result<Value, Value> {
        let k = self.key(name);
        self.get_prop(o, k, &Value::Object(o))
    }

    /// [[GetOwnProperty]].
    pub fn get_own_property(&mut self, o: ObjId, k: PropKey) -> Result<Option<Prop>, Value> {
        if k == PropKey::Atom(atoms::PROTOTYPE) {
            self.materialize(o);
        } else if k == PropKey::Atom(atoms::LENGTH) || k == PropKey::Atom(atoms::NAME) {
            self.materialize_fn_props(o);
        }
        let obj = self.heap.get(o);
        match &obj.kind {
            Kind::Array(a) => match k {
                PropKey::Index(i) => {
                    if (i as usize) < a.elems.len() {
                        return Ok(a.elems[i as usize].clone().map(|v| Prop::data(v, WEC)));
                    }
                }
                PropKey::Atom(x) if x == atoms::LENGTH => {
                    return Ok(Some(Prop::data(Value::Number(a.len as f64), if a.len_writable { W } else { 0 })));
                }
                _ => {}
            },
            Kind::String(s) => match k {
                PropKey::Index(i) => {
                    if let Some(u) = s.as_slice().get(i as usize) {
                        let u = *u;
                        let v = self.char_str(u);
                        return Ok(Some(Prop::data(v, E)));
                    }
                }
                PropKey::Atom(x) if x == atoms::LENGTH => return Ok(Some(Prop::data(Value::Number(s.len() as f64), 0))),
                _ => {}
            },
            Kind::TypedArray(_) => {
                if let Some(i) = self.typed_numeric_key(o, k) {
                    return Ok(i.and_then(|i| self.typed_get(o, i)).map(|v| Prop::data(v, WEC)));
                }
            }
            Kind::Arguments(Some(_)) => {
                if let Some(v) = self.args_map_get(o, k) {
                    // A mapped index is always an own data property.
                    let mut p = self.heap.get(o).props.get(k).cloned();
                    if let Some(Prop { slot: Slot::Data(d), .. }) = &mut p {
                        *d = v;
                    }
                    return Ok(p);
                }
            }
            Kind::Proxy(_) => return self.proxy_get_own_property(o, k),
            _ => {}
        }
        if let Some(h) = &obj.host {
            if let Some(hooks) = &h.hooks {
                if let Some(pk) = self.hook_key(k) {
                    let hooks = hooks.clone();
                    let this = Value::Object(o);
                    if hooks.has(self, &this, &pk) {
                        if let Some(v) = hooks.get(self, &this, &pk)? {
                            let flags = if hooks.configurable() { WEC } else { W | E };
                            return Ok(Some(Prop::data(v, flags)));
                        }
                    }
                }
            }
        }
        Ok(self.heap.get(o).props.get(k).cloned())
    }

    /// [[HasProperty]].
    pub fn has_property(&mut self, o: ObjId, k: PropKey) -> Result<bool, Value> {
        let mut cur = o;
        let mut guard = 0;
        loop {
            if let Kind::Proxy(_) = &self.heap.get(cur).kind {
                return self.proxy_has(cur, k);
            }
            // Asking the hooks first spares a `get` (which may throw, as a
            // namespace's uninitialised binding does).
            let hooks = self.heap.get(cur).host.as_ref().and_then(|h| h.hooks.clone());
            if let (Some(hooks), Some(pk)) = (hooks, self.hook_key(k)) {
                if hooks.has(self, &Value::Object(cur), &pk) {
                    return Ok(true);
                }
            }
            // A typed array answers numeric keys itself (§10.4.5.2).
            if let Some(i) = self.typed_numeric_key(cur, k) {
                return Ok(i.is_some());
            }
            if self.get_own_property(cur, k)?.is_some() {
                return Ok(true);
            }
            match self.heap.get(cur).proto {
                Some(p) => cur = p,
                None => return Ok(false),
            }
            guard += 1;
            if guard > 100_000 {
                return Ok(false);
            }
        }
    }

    pub fn has_own_property(&mut self, o: ObjId, k: PropKey) -> Result<bool, Value> {
        Ok(self.get_own_property(o, k)?.is_some())
    }

    /// Unchecked definition of a data property (built-in set-up and fresh objects).
    pub fn raw_set(&mut self, o: ObjId, k: PropKey, v: Value, flags: u8) {
        self.materialize_fn_props(o);
        self.heap.get_mut(o).props.insert(k, Prop::data(v, flags));
        self.heap.maybe_bump_proto_epoch(o);
    }

    /// Appends to / stores into the dense part of an array if possible.
    fn array_fast_store(&mut self, o: ObjId, i: u32, v: &Value) -> bool {
        match self.array_fast_store_inner(o, i, v) {
            Some(grown) => {
                if grown > 0 {
                    self.charge(grown * 16);
                }
                true
            }
            None => false,
        }
    }

    /// `Some(n)`: stored, growing the dense part by `n` elements.
    fn array_fast_store_inner(&mut self, o: ObjId, i: u32, v: &Value) -> Option<usize> {
        let obj = self.heap.get_mut(o);
        let ext = obj.extensible;
        if let Kind::Array(a) = &mut obj.kind {
            let n = a.elems.len();
            let iu = i as usize;
            if iu < n {
                if a.elems[iu].is_some() || ext {
                    a.elems[iu] = Some(v.clone());
                    return Some(0);
                }
                return None;
            }
            if !ext || a.sparse > 0 || (i >= a.len && !a.len_writable) {
                return None;
            }
            if iu <= n + 1024 || iu < a.len as usize && iu < n * 2 + 1024 {
                while a.elems.len() < iu {
                    a.elems.push(None);
                }
                a.elems.push(Some(v.clone()));
                if i >= a.len {
                    a.len = i + 1;
                }
                return Some(iu + 1 - n);
            }
        }
        None
    }

    /// Moves all dense elements of an array into the property map.
    fn array_make_sparse(&mut self, o: ObjId) {
        let mut inserted = false;
        let obj = self.heap.get_mut(o);
        if let Kind::Array(a) = &mut obj.kind {
            let elems = std::mem::take(&mut a.elems);
            let mut n = 0;
            for (i, e) in elems.into_iter().enumerate() {
                if let Some(v) = e {
                    obj.props.insert(PropKey::Index(i as u32), Prop::data(v, WEC));
                    n += 1;
                }
            }
            if let Kind::Array(a) = &mut obj.kind {
                a.sparse += n;
            }
            inserted = n > 0;
        }
        if inserted {
            self.heap.maybe_bump_proto_epoch(o);
        }
    }

    /// ArraySetLength (§10.4.2.4), after the new length has been validated.
    pub fn array_set_length(&mut self, o: ObjId, new_len: u32) -> bool {
        let obj = self.heap.get_mut(o);
        let mut ok = true;
        if let Kind::Array(a) = &mut obj.kind {
            if new_len == a.len {
                return true;
            }
            if !a.len_writable {
                return false;
            }
            if new_len < a.len {
                if (new_len as usize) < a.elems.len() {
                    a.elems.truncate(new_len as usize);
                }
                if a.sparse > 0 {
                    let mut doomed: Vec<u32> = obj.props.iter().filter_map(|(k, _)| if let PropKey::Index(i) = k { if i >= new_len { Some(i) } else { None } } else { None }).collect();
                    doomed.sort_unstable_by(|a, b| b.cmp(a));
                    let mut final_len = new_len;
                    let mut removed = 0;
                    for i in doomed {
                        let conf = obj.props.get(PropKey::Index(i)).map(|p| p.configurable()).unwrap_or(true);
                        if !conf {
                            final_len = i + 1;
                            ok = false;
                            break;
                        }
                        obj.props.remove(PropKey::Index(i));
                        removed += 1;
                    }
                    if let Kind::Array(a) = &mut obj.kind {
                        a.sparse -= removed;
                        a.len = final_len;
                    }
                    if removed > 0 {
                        self.heap.maybe_bump_proto_epoch(o);
                    }
                    return ok;
                }
            }
            a.len = new_len;
        }
        ok
    }

    /// [[Set]] (§10.1.9). Returns false when the assignment was rejected.
    pub fn set_prop(&mut self, o: ObjId, k: PropKey, v: Value, receiver: &Value) -> Result<bool, Value> {
        if self.terminated {
            return Err(Value::Undefined);
        }
        let same = matches!(receiver, Value::Object(r) if *r == o);
        if same {
            // A mapped arguments index writes through to its parameter, then
            // continues as an ordinary set (§10.4.4.4).
            self.args_map_set(o, k, &v);
        }
        // Fast paths on the receiver itself.
        if same {
            let obj = self.heap.get_mut(o);
            match &mut obj.kind {
                Kind::Array(a) => match k {
                    PropKey::Index(i) => {
                        if let Some(Some(slot)) = a.elems.get_mut(i as usize) {
                            *slot = v;
                            return Ok(true);
                        }
                    }
                    PropKey::Atom(x) if x == atoms::LENGTH => {
                        // OrdinarySet: a non-writable length rejects every
                        // write, even of the same value, before coercion.
                        if !a.len_writable {
                            return Ok(false);
                        }
                        if !v.is_object() {
                            let n = self.to_num(&v)?;
                            let len = numconv::to_uint32(n);
                            if len as f64 != n {
                                return Err(self.range_error("Invalid array length"));
                            }
                            return Ok(self.array_set_length(o, len));
                        }
                        // An object value is coerced twice and may change the
                        // array meanwhile: take the full ArraySetLength path.
                        let d = PropDesc { value: Some(v), get: None, set: None, writable: None, enumerable: None, configurable: None };
                        return self.define_own_property(o, k, &d);
                    }
                    _ => {}
                },
                Kind::TypedArray(_) => {
                    if self.typed_numeric_key(o, k).is_some() {
                        // TypedArraySetElement: convert, then write if the index is valid.
                        let n = self.typed_coerce(o, &v)?;
                        if let Some(Some(i)) = self.typed_numeric_key(o, k) {
                            self.typed_set(o, i, &n);
                        }
                        return Ok(true);
                    }
                }
                Kind::Proxy(_) => return self.proxy_set(o, k, v, receiver),
                _ => {
                    if !obj.has_host_hooks {
                        let is_proto = obj.is_proto;
                        if let Some(p) = obj.props.get_mut(k) {
                            if let Slot::Data(slot) = &mut p.slot {
                                if p.flags & W != 0 {
                                    *slot = v;
                                    if is_proto {
                                        self.heap.bump_proto_epoch();
                                    }
                                    return Ok(true);
                                }
                                return Ok(false);
                            }
                        }
                    }
                }
            }
        }
        // General case: find the property along the prototype chain.
        let mut cur = o;
        let mut guard = 0;
        loop {
            if let Kind::Proxy(_) = &self.heap.get(cur).kind {
                return self.proxy_set(cur, k, v, receiver);
            }
            if let Some(h) = &self.heap.get(cur).host {
                if let Some(hooks) = &h.hooks {
                    if hooks.reject_all_sets() {
                        return Ok(false);
                    }
                    if let Some(pk) = self.hook_key(k) {
                        let hooks = hooks.clone();
                        let this = Value::Object(cur);
                        if hooks.set(self, &this, &pk, &v)? {
                            return Ok(true);
                        }
                    }
                }
            }
            // A typed array's [[Set]] (§10.4.5.5) for a numeric key.
            if let Some(i) = self.typed_numeric_key(cur, k) {
                if matches!(receiver, Value::Object(r) if *r == cur) {
                    let n = self.typed_coerce(cur, &v)?;
                    if let Some(Some(i)) = self.typed_numeric_key(cur, k) {
                        self.typed_set(cur, i, &n);
                    }
                    return Ok(true);
                }
                if i.is_none() {
                    return Ok(true);
                }
                // A valid index on another receiver: OrdinarySet finds a
                // writable data property and defines it on the receiver.
                break;
            }
            if let Some(p) = self.get_own_property(cur, k)? {
                match p.slot {
                    Slot::Data(_) => {
                        if !p.writable() {
                            return Ok(false);
                        }
                        break;
                    }
                    Slot::Accessor { set, .. } => {
                        return match set {
                            Some(s) => {
                                self.call_value(&Value::Object(s), receiver, &[v])?;
                                Ok(true)
                            }
                            None => Ok(false),
                        };
                    }
                }
            }
            match self.heap.get(cur).proto {
                Some(p) => cur = p,
                None => break,
            }
            guard += 1;
            if guard > 100_000 {
                break;
            }
        }
        // Define on the receiver.
        let r = match receiver {
            Value::Object(r) => *r,
            _ => return Ok(false),
        };
        if let PropKey::Index(i) = k {
            if matches!(self.heap.get(r).kind, Kind::Array(_)) && self.array_fast_store(r, i, &v) {
                return Ok(true);
            }
        }
        match self.get_own_property(r, k)? {
            Some(p) => {
                if matches!(p.slot, Slot::Accessor { .. }) || !p.writable() {
                    return Ok(false);
                }
                let d = PropDesc { value: Some(v), ..Default::default() };
                self.define_own_property(r, k, &d)
            }
            None => self.define_own_property(r, k, &PropDesc::data(v, WEC)),
        }
    }

    /// `obj[k] = v` with TypeError on failure (strict-mode semantics).
    pub fn set_o(&mut self, o: ObjId, k: PropKey, v: Value) -> Result<(), Value> {
        if !self.set_prop(o, k, v, &Value::Object(o))? {
            let name = self.interner.key_to_str(k);
            return Err(self.type_error(&format!("Cannot assign to read only property '{}' of object", name)));
        }
        Ok(())
    }

    /// Assignment to a property of any base value (PutValue on a property reference).
    pub fn set_v(&mut self, base: &Value, k: PropKey, v: Value, strict: bool) -> Result<(), Value> {
        let ok = match base {
            Value::Object(o) => self.set_prop(*o, k, v, base)?,
            Value::Undefined | Value::Null => {
                let name = self.interner.key_to_str(k);
                let what = if base.is_null() { "null" } else { "undefined" };
                return Err(self.type_error(&format!("Cannot set properties of {} (setting '{}')", what, name)));
            }
            _ => match self.proto_of_primitive(base) {
                Some(p) => {
                    // Only setters on the prototype chain can observe this.
                    let mut cur = Some(p);
                    let mut done = false;
                    while let Some(c) = cur {
                        if let Kind::Proxy(_) = &self.heap.get(c).kind {
                            done = self.proxy_set(c, k, v, base)?;
                            break;
                        }
                        if let Some(pr) = self.get_own_property(c, k)? {
                            if let Slot::Accessor { set: Some(s), .. } = pr.slot {
                                self.call_value(&Value::Object(s), base, &[v.clone()])?;
                                done = true;
                            }
                            break;
                        }
                        cur = self.heap.get(c).proto;
                    }
                    done
                }
                None => false,
            },
        };
        if !ok && strict {
            let name = self.interner.key_to_str(k);
            return Err(self.type_error(&format!("Cannot assign to read only property '{}'", name)));
        }
        Ok(())
    }

    /// CreateDataProperty (§7.3.5).
    pub fn create_data_property(&mut self, o: ObjId, k: PropKey, v: Value) -> Result<bool, Value> {
        if self.terminated {
            return Err(Value::Undefined);
        }
        if let PropKey::Index(i) = k {
            if matches!(self.heap.get(o).kind, Kind::Array(_)) && self.array_fast_store(o, i, &v) {
                return Ok(true);
            }
        }
        {
            let obj = self.heap.get_mut(o);
            if matches!(obj.kind, Kind::Ordinary) && !obj.has_host_hooks && obj.extensible {
                match obj.props.get_mut(k) {
                    None => {
                        let is_proto = obj.is_proto;
                        obj.props.insert(k, Prop::data(v, WEC));
                        self.heap.bytes += 56;
                        if is_proto {
                            self.heap.bump_proto_epoch();
                        }
                        return Ok(true);
                    }
                    Some(p) => {
                        if p.flags == WEC {
                            let is_proto = obj.is_proto;
                            p.slot = Slot::Data(v);
                            if is_proto {
                                self.heap.bump_proto_epoch();
                            }
                            return Ok(true);
                        }
                    }
                }
            }
        }
        self.define_own_property(o, k, &PropDesc::data(v, WEC))
    }
    pub fn create_data_property_or_throw(&mut self, o: ObjId, k: PropKey, v: Value) -> Result<(), Value> {
        if !self.create_data_property(o, k, v)? {
            let name = self.interner.key_to_str(k);
            return Err(self.type_error(&format!("Cannot define property {}, object is not extensible", name)));
        }
        Ok(())
    }
    pub fn define_or_throw(&mut self, o: ObjId, k: PropKey, d: &PropDesc) -> Result<(), Value> {
        if !self.define_own_property(o, k, d)? {
            let name = self.interner.key_to_str(k);
            return Err(self.type_error(&format!("Cannot redefine property: {}", name)));
        }
        Ok(())
    }

    /// [[DefineOwnProperty]] (§10.1.6) incl. array/string/typed-array exotics.
    pub fn define_own_property(&mut self, o: ObjId, k: PropKey, d: &PropDesc) -> Result<bool, Value> {
        if k == PropKey::Atom(atoms::PROTOTYPE) {
            self.materialize(o);
        } else {
            self.materialize_fn_props(o);
        }
        match &self.heap.get(o).kind {
            Kind::Proxy(_) => return self.proxy_define(o, k, d),
            Kind::Arguments(Some(_)) => {
                if let Some(cur) = self.args_map_get(o, k) {
                    // §10.4.4.2: freezing a mapped index keeps its current value.
                    let mut nd = d.clone();
                    if d.is_data() && d.value.is_none() && d.writable == Some(false) {
                        nd.value = Some(cur);
                    }
                    if !self.ordinary_define(o, k, &nd)? {
                        return Ok(false);
                    }
                    if d.is_accessor() {
                        self.args_unmap(o, k);
                    } else {
                        if let Some(v) = &d.value {
                            self.args_map_set(o, k, v);
                        }
                        if d.writable == Some(false) {
                            self.args_unmap(o, k);
                        }
                    }
                    return Ok(true);
                }
            }
            Kind::Array(a) => {
                if k == PropKey::Atom(atoms::LENGTH) {
                    // ArraySetLength (§10.4.2.4): ToUint32 and ToNumber of the
                    // value come first, then the (re-read) current length is
                    // validated against the descriptor.
                    let new_len = match &d.value {
                        Some(v) => {
                            let len = numconv::to_uint32(self.to_num(v)?);
                            let n = self.to_num(v)?;
                            if len as f64 != n {
                                return Err(self.range_error("Invalid array length"));
                            }
                            Some(len)
                        }
                        None => None,
                    };
                    let (old_len, old_w) = match &self.heap.get(o).kind {
                        Kind::Array(a) => (a.len, a.len_writable),
                        _ => return Ok(false),
                    };
                    if d.is_accessor() || d.configurable == Some(true) || d.enumerable == Some(true) {
                        return Ok(false);
                    }
                    if d.writable == Some(true) && !old_w {
                        return Ok(false);
                    }
                    if let Some(len) = new_len {
                        if len != old_len && !old_w {
                            return Ok(false);
                        }
                        if !self.array_set_length(o, len) {
                            if d.writable == Some(false) {
                                if let Kind::Array(a) = &mut self.heap.get_mut(o).kind {
                                    a.len_writable = false;
                                }
                            }
                            return Ok(false);
                        }
                    }
                    if d.writable == Some(false) {
                        if let Kind::Array(a) = &mut self.heap.get_mut(o).kind {
                            a.len_writable = false;
                        }
                    }
                    return Ok(true);
                }
                if let PropKey::Index(i) = k {
                    let plain = !d.is_accessor() && d.writable != Some(false) && d.enumerable != Some(false) && d.configurable != Some(false);
                    let (alen, alw, elems_empty) = (a.len, a.len_writable, a.elems.is_empty());
                    let in_dense = (i as usize) < a.elems.len();
                    let exists = in_dense && a.elems[i as usize].is_some();
                    if plain && exists {
                        if let Some(v) = &d.value {
                            let v = v.clone();
                            if let Kind::Array(a) = &mut self.heap.get_mut(o).kind {
                                a.elems[i as usize] = Some(v);
                            }
                        }
                        return Ok(true);
                    }
                    let full = d.writable == Some(true) && d.enumerable == Some(true) && d.configurable == Some(true) && d.value.is_some();
                    if full && !exists {
                        if let Some(v) = &d.value {
                            let v = v.clone();
                            if self.array_fast_store(o, i, &v) {
                                return Ok(true);
                            }
                        }
                    }
                    if i >= alen && !alw {
                        return Ok(false);
                    }
                    // General path through the property map.
                    if !elems_empty {
                        self.array_make_sparse(o);
                    }
                    let had = self.heap.get(o).props.contains(k);
                    let ok = self.ordinary_define(o, k, d)?;
                    if ok {
                        if let Kind::Array(a) = &mut self.heap.get_mut(o).kind {
                            if !had {
                                a.sparse += 1;
                            }
                            if i >= a.len {
                                a.len = i + 1;
                            }
                        }
                    }
                    return Ok(ok);
                }
            }
            Kind::String(s) => {
                let len = s.len();
                let hit = match k {
                    PropKey::Index(i) => (i as usize) < len,
                    PropKey::Atom(x) => x == atoms::LENGTH,
                    _ => false,
                };
                if hit {
                    // Non-configurable, non-writable: only a compatible redefinition succeeds.
                    let cur = self.get_own_property(o, k)?;
                    if let Some(cur) = cur {
                        if d.is_accessor() || d.configurable == Some(true) || d.writable == Some(true) || d.enumerable.map(|e| e != cur.enumerable()).unwrap_or(false) {
                            return Ok(false);
                        }
                        if let (Some(v), Slot::Data(cv)) = (&d.value, &cur.slot) {
                            return Ok(Self::same_value(v, cv));
                        }
                        return Ok(true);
                    }
                }
            }
            Kind::TypedArray(_) => {
                if let Some(i) = self.typed_numeric_key(o, k) {
                    if i.is_none() || d.is_accessor() || d.configurable == Some(false) || d.enumerable == Some(false) || d.writable == Some(false) {
                        return Ok(false);
                    }
                    if let Some(v) = &d.value {
                        // TypedArraySetElement.
                        let n = self.typed_coerce(o, v)?;
                        if let Some(Some(i)) = self.typed_numeric_key(o, k) {
                            self.typed_set(o, i, &n);
                        }
                    }
                    return Ok(true);
                }
            }
            _ => {}
        }
        if let Some(hooks) = self.heap.get(o).host.as_ref().and_then(|h| h.hooks.clone()) {
            if !hooks.configurable() {
                // Module namespace exotic [[DefineOwnProperty]] (§10.4.6.6).
                if !matches!(k, PropKey::Sym(_)) {
                    let Some(pk) = self.hook_key(k) else {
                        return Ok(false);
                    };
                    let this = Value::Object(o);
                    let Some(cur_val) = hooks.get(self, &this, &pk)? else {
                        return Ok(false);
                    };
                    if d.configurable == Some(true)
                        || d.enumerable == Some(false)
                        || d.is_accessor()
                        || d.writable == Some(false)
                    {
                        return Ok(false);
                    }
                    if let Some(v) = &d.value {
                        return Ok(Self::same_value(v, &cur_val));
                    }
                    return Ok(true);
                }
            } else if let Some(v) = &d.value {
                if let Some(pk) = self.hook_key(k) {
                    let this = Value::Object(o);
                    let v = v.clone();
                    if hooks.set(self, &this, &pk, &v)? {
                        return Ok(true);
                    }
                }
            }
        }
        self.ordinary_define(o, k, d)
    }

    /// ValidateAndApplyPropertyDescriptor (§10.1.6.3) on the property map.
    fn ordinary_define(&mut self, o: ObjId, k: PropKey, d: &PropDesc) -> Result<bool, Value> {
        if self.terminated {
            return Err(Value::Undefined);
        }
        self.heap.bytes += 56;
        let obj = self.heap.get_mut(o);
        let is_proto = obj.is_proto;
        let to_obj = |v: &Option<Value>| -> Option<ObjId> { v.as_ref().and_then(|v| v.as_object()) };
        let cur = match obj.props.get_mut(k) {
            None => {
                if !obj.extensible {
                    return Ok(false);
                }
                let mut flags = 0;
                if d.enumerable == Some(true) {
                    flags |= E;
                }
                if d.configurable == Some(true) {
                    flags |= C;
                }
                let slot = if d.is_accessor() {
                    Slot::Accessor { get: to_obj(&d.get), set: to_obj(&d.set) }
                } else {
                    if d.writable == Some(true) {
                        flags |= W;
                    }
                    Slot::Data(d.value.clone().unwrap_or(Value::Undefined))
                };
                obj.props.insert(k, Prop { slot, flags });
                if is_proto {
                    self.heap.bump_proto_epoch();
                }
                return Ok(true);
            }
            Some(p) => p,
        };
        if !cur.configurable() {
            if d.configurable == Some(true) {
                return Ok(false);
            }
            if let Some(e) = d.enumerable {
                if e != cur.enumerable() {
                    return Ok(false);
                }
            }
            match &cur.slot {
                Slot::Data(cv) => {
                    if d.is_accessor() {
                        return Ok(false);
                    }
                    if !cur.writable() {
                        if d.writable == Some(true) {
                            return Ok(false);
                        }
                        if let Some(v) = &d.value {
                            if !Self::same_value(v, cv) {
                                return Ok(false);
                            }
                        }
                    }
                }
                Slot::Accessor { get, set } => {
                    if d.is_data() {
                        return Ok(false);
                    }
                    if d.get.is_some() && to_obj(&d.get) != *get {
                        return Ok(false);
                    }
                    if d.set.is_some() && to_obj(&d.set) != *set {
                        return Ok(false);
                    }
                }
            }
        }
        // Apply.
        if let Some(e) = d.enumerable {
            cur.flags = (cur.flags & !E) | if e { E } else { 0 };
        }
        if let Some(c) = d.configurable {
            cur.flags = (cur.flags & !C) | if c { C } else { 0 };
        }
        if d.is_accessor() {
            let (mut g, mut s) = match &cur.slot {
                Slot::Accessor { get, set } => (*get, *set),
                Slot::Data(_) => (None, None),
            };
            if d.get.is_some() {
                g = to_obj(&d.get);
            }
            if d.set.is_some() {
                s = to_obj(&d.set);
            }
            cur.slot = Slot::Accessor { get: g, set: s };
            cur.flags &= !W;
        } else if d.is_data() {
            if let Slot::Accessor { .. } = cur.slot {
                cur.slot = Slot::Data(Value::Undefined);
                cur.flags &= !W;
            }
            if let Some(v) = &d.value {
                cur.slot = Slot::Data(v.clone());
            }
            if let Some(w) = d.writable {
                cur.flags = (cur.flags & !W) | if w { W } else { 0 };
            }
        }
        let became_non_plain = !cur.is_writable_data();
        if became_non_plain {
            obj.props.mark_non_plain();
        }
        if is_proto {
            self.heap.bump_proto_epoch();
        }
        Ok(true)
    }

    /// [[Delete]].
    pub fn delete(&mut self, o: ObjId, k: PropKey) -> Result<bool, Value> {
        if k == PropKey::Atom(atoms::PROTOTYPE) {
            self.materialize(o);
        } else if k == PropKey::Atom(atoms::LENGTH) || k == PropKey::Atom(atoms::NAME) {
            self.materialize_fn_props(o);
        }
        let obj = self.heap.get_mut(o);
        match &mut obj.kind {
            Kind::Proxy(_) => return self.proxy_delete(o, k),
            Kind::Array(a) => match k {
                PropKey::Index(i) => {
                    let iu = i as usize;
                    if iu < a.elems.len() {
                        if iu + 1 == a.elems.len() {
                            a.elems.pop();
                        } else {
                            a.elems[iu] = None;
                        }
                        return Ok(true);
                    }
                    if a.sparse > 0 {
                        if let Some(p) = obj.props.get(k) {
                            if !p.configurable() {
                                return Ok(false);
                            }
                            let is_proto = obj.is_proto;
                            obj.props.remove(k);
                            if let Kind::Array(a) = &mut obj.kind {
                                a.sparse -= 1;
                            }
                            if is_proto {
                                self.heap.bump_proto_epoch();
                            }
                        }
                    }
                    return Ok(true);
                }
                PropKey::Atom(x) if x == atoms::LENGTH => return Ok(false),
                _ => {}
            },
            Kind::String(s) => {
                let hit = match k {
                    PropKey::Index(i) => (i as usize) < s.len(),
                    PropKey::Atom(x) => x == atoms::LENGTH,
                    _ => false,
                };
                if hit {
                    return Ok(false);
                }
            }
            Kind::TypedArray(_) => {
                if let Some(i) = self.typed_numeric_key(o, k) {
                    return Ok(i.is_none());
                }
            }
            _ => {}
        }
        let hooks = self.heap.get(o).host.as_ref().and_then(|h| h.hooks.clone());
        if let Some(hooks) = hooks {
            if let Some(pk) = self.hook_key(k) {
                let this = Value::Object(o);
                if let Some(r) = hooks.delete(self, &this, &pk) {
                    return Ok(r);
                }
            }
        }
        let obj = self.heap.get_mut(o);
        match obj.props.get(k) {
            None => Ok(true),
            Some(p) => {
                if !p.configurable() {
                    return Ok(false);
                }
                let is_proto = obj.is_proto;
                obj.props.remove(k);
                if is_proto {
                    self.heap.bump_proto_epoch();
                }
                self.args_unmap(o, k);
                Ok(true)
            }
        }
    }

    /// [[OwnPropertyKeys]]: integer keys ascending, then strings, then symbols.
    pub fn own_keys(&mut self, o: ObjId) -> Result<Vec<PropKey>, Value> {
        self.materialize(o);
        if let Kind::Proxy(_) = &self.heap.get(o).kind {
            return self.proxy_own_keys(o);
        }
        let mut hook_keys: Vec<PropKey> = Vec::new();
        if let Some(h) = &self.heap.get(o).host {
            if let Some(hooks) = &h.hooks {
                let hooks = hooks.clone();
                let this = Value::Object(o);
                let ks = hooks.own_keys(self, &this);
                for k in ks {
                    let pk = self.public_to_key(&k);
                    if !hook_keys.contains(&pk) {
                        hook_keys.push(pk);
                    }
                }
            }
        }
        let obj = self.heap.get(o);
        let mut idx: Vec<u32> = Vec::new();
        let mut strs: Vec<PropKey> = Vec::new();
        let mut syms: Vec<PropKey> = Vec::new();
        let mut sorted = true;
        match &obj.kind {
            Kind::Array(a) => {
                for (i, e) in a.elems.iter().enumerate() {
                    if e.is_some() {
                        idx.push(i as u32);
                    }
                }
                strs.push(PropKey::Atom(atoms::LENGTH));
            }
            Kind::String(s) => {
                idx.extend(0..s.len() as u32);
                strs.push(PropKey::Atom(atoms::LENGTH));
            }
            Kind::TypedArray(_) => idx.extend(0..self.typed_view_len(o).unwrap_or(0) as u32),
            _ => {}
        }
        for k in &hook_keys {
            match k {
                PropKey::Index(i) => {
                    if !idx.contains(i) {
                        idx.push(*i);
                        sorted = false;
                    }
                }
                other => strs.push(*other),
            }
        }
        for (k, _) in obj.props.iter() {
            match k {
                PropKey::Index(i) => {
                    if let Some(&last) = idx.last() {
                        if i <= last {
                            sorted = false;
                        }
                    }
                    if hook_keys.is_empty() || !idx.contains(&i) {
                        idx.push(i);
                    }
                }
                PropKey::Atom(_) => {
                    if hook_keys.is_empty() || !strs.contains(&k) {
                        strs.push(k)
                    }
                }
                PropKey::Sym(s) => {
                    if !self.interner.is_private(s) {
                        syms.push(k)
                    }
                }
            }
        }
        if !sorted {
            idx.sort_unstable();
            idx.dedup();
        }
        let mut out: Vec<PropKey> = Vec::with_capacity(idx.len() + strs.len() + syms.len());
        out.extend(idx.into_iter().map(PropKey::Index));
        out.extend(strs);
        out.extend(syms);
        Ok(out)
    }

    /// Own enumerable string-keyed properties in order (EnumerableOwnProperties).
    pub fn enumerable_own_keys(&mut self, o: ObjId) -> Result<Vec<PropKey>, Value> {
        let keys = self.own_keys(o)?;
        let mut out = Vec::with_capacity(keys.len());
        for k in keys {
            if matches!(k, PropKey::Sym(_)) {
                continue;
            }
            if let Some(p) = self.get_own_property(o, k)? {
                if p.enumerable() {
                    out.push(k);
                }
            }
        }
        Ok(out)
    }

    pub fn get_prototype_of(&mut self, o: ObjId) -> Result<Option<ObjId>, Value> {
        if let Kind::Proxy(_) = &self.heap.get(o).kind {
            return self.proxy_get_prototype_of(o);
        }
        Ok(self.heap.get(o).proto)
    }

    /// [[SetPrototypeOf]].
    pub fn set_prototype_of(&mut self, o: ObjId, proto: Option<ObjId>) -> Result<bool, Value> {
        if let Kind::Proxy(_) = &self.heap.get(o).kind {
            return self.proxy_set_prototype_of(o, proto);
        }
        let obj = self.heap.get(o);
        if obj.proto == proto {
            return Ok(true);
        }
        if !obj.extensible {
            return Ok(false);
        }
        // Immutable prototype exotic object.
        if o == self.intr.object_proto {
            return Ok(false);
        }
        let mut p = proto;
        let mut guard = 0;
        while let Some(x) = p {
            if x == o {
                return Ok(false);
            }
            if let Kind::Proxy(_) = &self.heap.get(x).kind {
                break;
            }
            p = self.heap.get(x).proto;
            guard += 1;
            if guard > 100_000 {
                return Ok(false);
            }
        }
        self.heap.set_proto(o, proto);
        Ok(true)
    }

    pub fn is_extensible(&mut self, o: ObjId) -> Result<bool, Value> {
        if let Kind::Proxy(_) = &self.heap.get(o).kind {
            return self.proxy_is_extensible(o);
        }
        Ok(self.heap.get(o).extensible)
    }

    pub fn prevent_extensions(&mut self, o: ObjId) -> Result<bool, Value> {
        if let Kind::Proxy(_) = &self.heap.get(o).kind {
            return self.proxy_prevent_extensions(o);
        }
        if let Kind::TypedArray(t) = &self.heap.get(o).kind {
            // §10.4.5.7 TypedArray [[PreventExtensions]]: IsTypedArrayFixedLength must be true.
            let resizable = match &self.heap.get(t.buffer).kind {
                Kind::ArrayBuffer(b) => b.max.is_some() && b.shared.is_none(),
                _ => false,
            };
            if t.tracking || resizable {
                return Ok(false);
            }
        }
        self.materialize(o);
        self.heap.get_mut(o).extensible = false;
        Ok(true)
    }

    // ---- descriptors ----

    /// ToPropertyDescriptor (§6.2.6.5).
    pub fn to_property_descriptor(&mut self, v: &Value) -> Result<PropDesc, Value> {
        let o = match v {
            Value::Object(o) => *o,
            _ => return Err(self.type_error("Property description must be an object")),
        };
        let mut d = PropDesc::default();
        let field = |rt: &mut Runtime, name: &str| -> Result<Option<Value>, Value> {
            let k = rt.key(name);
            if rt.has_property(o, k)? { Ok(Some(rt.get_o(o, k)?)) } else { Ok(None) }
        };
        if let Some(x) = field(self, "enumerable")? {
            d.enumerable = Some(self.to_boolean(&x));
        }
        if let Some(x) = field(self, "configurable")? {
            d.configurable = Some(self.to_boolean(&x));
        }
        d.value = field(self, "value")?;
        if let Some(x) = field(self, "writable")? {
            d.writable = Some(self.to_boolean(&x));
        }
        if let Some(x) = field(self, "get")? {
            if !x.is_undefined() && !self.is_callable(&x) {
                return Err(self.type_error("Getter must be a function"));
            }
            d.get = Some(x);
        }
        if let Some(x) = field(self, "set")? {
            if !x.is_undefined() && !self.is_callable(&x) {
                return Err(self.type_error("Setter must be a function"));
            }
            d.set = Some(x);
        }
        if d.is_accessor() && d.is_data() {
            return Err(self.type_error("Invalid property descriptor. Cannot both specify accessors and a value or writable attribute"));
        }
        Ok(d)
    }

    /// FromPropertyDescriptor (§6.2.6.4).
    pub fn from_property_descriptor(&mut self, p: &Prop) -> Value {
        let o = self.new_plain_object();
        match &p.slot {
            Slot::Data(v) => {
                self.raw_set(o, PropKey::Atom(atoms::VALUE), v.clone(), WEC);
                self.raw_set(o, PropKey::Atom(atoms::WRITABLE), Value::Bool(p.writable()), WEC);
            }
            Slot::Accessor { get, set } => {
                self.raw_set(o, PropKey::Atom(atoms::GET), get.map(Value::Object).unwrap_or(Value::Undefined), WEC);
                self.raw_set(o, PropKey::Atom(atoms::SET), set.map(Value::Object).unwrap_or(Value::Undefined), WEC);
            }
        }
        self.raw_set(o, PropKey::Atom(atoms::ENUMERABLE), Value::Bool(p.enumerable()), WEC);
        self.raw_set(o, PropKey::Atom(atoms::CONFIGURABLE), Value::Bool(p.configurable()), WEC);
        Value::Object(o)
    }

    // ---- errors ----

    pub fn type_error(&mut self, msg: &str) -> Value {
        self.make_error(ErrKind::Type, msg)
    }
    pub fn range_error(&mut self, msg: &str) -> Value {
        if msg == "Maximum call stack size exceeded" {
            self.hit_stack_overflow = true;
        }
        self.make_error(ErrKind::Range, msg)
    }
    pub fn reference_error(&mut self, msg: &str) -> Value {
        self.make_error(ErrKind::Reference, msg)
    }
    pub fn syntax_error(&mut self, msg: &str) -> Value {
        self.make_error(ErrKind::Syntax, msg)
    }

    // ---- mapped arguments objects (§10.4.4) ----

    /// The (environment, slot) a mapped arguments index aliases.
    fn args_mapping(&self, o: ObjId, k: PropKey) -> Option<(EnvId, u16)> {
        let i = match k {
            PropKey::Index(i) => i as usize,
            _ => return None,
        };
        match &self.heap.get(o).kind {
            Kind::Arguments(Some(m)) => m.slots.get(i).copied().flatten().map(|s| (m.env, s)),
            _ => None,
        }
    }
    /// The current value of a mapped index's parameter.
    pub(crate) fn args_map_get(&self, o: ObjId, k: PropKey) -> Option<Value> {
        let (e, s) = self.args_mapping(o, k)?;
        Some(self.heap.env(e).slot(s as usize).cloned().flatten().unwrap_or(Value::Undefined))
    }
    /// Writes through to a mapped index's parameter (no-op when unmapped).
    pub(crate) fn args_map_set(&mut self, o: ObjId, k: PropKey, v: &Value) {
        if let Some((e, s)) = self.args_mapping(o, k) {
            if let Some(slot) = self.heap.env_mut(e).slot_mut(s as usize) {
                *slot = Some(v.clone());
            }
        }
    }
    pub(crate) fn args_unmap(&mut self, o: ObjId, k: PropKey) {
        if let (PropKey::Index(i), Kind::Arguments(Some(m))) = (k, &mut self.heap.get_mut(o).kind) {
            if let Some(s) = m.slots.get_mut(i as usize) {
                *s = None;
            }
        }
    }

    // ---- array helpers ----

    /// LengthOfArrayLike (§7.3.19).
    pub fn length_of(&mut self, o: ObjId) -> Result<f64, Value> {
        if let Kind::Array(a) = &self.heap.get(o).kind {
            return Ok(a.len as f64);
        }
        let v = self.get_o(o, PropKey::Atom(atoms::LENGTH))?;
        self.to_length(&v)
    }

    /// Property key for an arbitrary (possibly > 2^32) integer index.
    pub fn index_key(&mut self, i: f64) -> PropKey {
        if i >= 0.0 && i < 4294967295.0 {
            PropKey::Index(i as u32)
        } else {
            let s = numconv::num_to_string(i);
            self.interner.key_str(&s)
        }
    }

    /// CreateListFromArrayLike (§7.3.20).
    pub fn list_from_array_like(&mut self, v: &Value) -> Result<Vec<Value>, Value> {
        let o = match v {
            Value::Object(o) => *o,
            _ => return Err(self.type_error("CreateListFromArrayLike called on non-object")),
        };
        if let Kind::Array(a) = &self.heap.get(o).kind {
            if a.sparse == 0 && a.elems.len() == a.len as usize && a.elems.iter().all(|e| e.is_some()) {
                return Ok(a.elems.iter().map(|e| e.clone().unwrap_or(Value::Undefined)).collect());
            }
        }
        let len = self.length_of(o)?;
        if len > 10_000_000.0 {
            return Err(self.range_error("Too many arguments"));
        }
        let mut out = Vec::with_capacity(len as usize);
        for i in 0..len as u32 {
            out.push(self.get_o(o, PropKey::Index(i))?);
        }
        Ok(out)
    }

    /// SpeciesConstructor (§7.3.22).
    pub fn species_constructor(&mut self, o: ObjId, default: ObjId) -> Result<Value, Value> {
        let c = self.get_o(o, PropKey::Atom(atoms::CONSTRUCTOR))?;
        if c.is_undefined() {
            return Ok(Value::Object(default));
        }
        let co = match &c {
            Value::Object(co) => *co,
            _ => return Err(self.type_error("object.constructor is not an object")),
        };
        let s = self.get_o(co, PropKey::Sym(sym::SPECIES))?;
        if s.is_nullish() {
            return Ok(Value::Object(default));
        }
        if self.is_constructor(&s) {
            return Ok(s);
        }
        Err(self.type_error("object.constructor[Symbol.species] is not a constructor"))
    }
}
