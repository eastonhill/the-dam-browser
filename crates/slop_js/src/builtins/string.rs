//! String (ECMA-262 §22.1). Strings are sequences of UTF-16 code units.

use super::R;
use super::regexp::get_substitution;
use crate::heap::*;
use crate::interner::{atoms, sym};
use crate::interp::Runtime;
use crate::numconv::{is_js_whitespace, trim_ws};
use crate::ops::arg;
use crate::value::{JsStr, PropKey, Value};


pub(crate) fn init(rt: &mut Runtime) {
    let op = rt.intr.object_proto;
    let proto = rt.heap.alloc(Object::new(Some(op), Kind::String(JsStr::empty())));
    rt.heap.get_mut(proto).props.init_dict(56);
    rt.intr.string_proto = proto;
    let ctor = rt.make_ctor("String", 1, string_ctor, proto);
    rt.def_global("String", Value::Object(ctor));
    rt.def_fn(ctor, "fromCharCode", 1, from_char_code);
    rt.def_fn(ctor, "fromCodePoint", 1, from_code_point);
    rt.def_fn(ctor, "raw", 1, raw);
    let fns: &[(&str, u32, NativeFnPtr)] = &[
        ("at", 1, at),
        ("charAt", 1, char_at),
        ("charCodeAt", 1, char_code_at),
        ("codePointAt", 1, code_point_at),
        ("concat", 1, concat),
        ("endsWith", 1, ends_with),
        ("includes", 1, includes),
        ("indexOf", 1, index_of),
        ("lastIndexOf", 1, last_index_of),
        ("localeCompare", 1, locale_compare),
        ("match", 1, match_),
        ("matchAll", 1, match_all),
        ("normalize", 0, normalize),
        ("padEnd", 1, pad_end),
        ("padStart", 1, pad_start),
        ("repeat", 1, repeat),
        ("replace", 2, replace),
        ("replaceAll", 2, replace_all),
        ("search", 1, search),
        ("slice", 2, slice),
        ("split", 2, split),
        ("startsWith", 1, starts_with),
        ("substr", 2, substr),
        ("substring", 2, substring),
        ("toLocaleLowerCase", 0, to_lower_case),
        ("toLocaleUpperCase", 0, to_upper_case),
        ("toLowerCase", 0, to_lower_case),
        ("toString", 0, to_string),
        ("toUpperCase", 0, to_upper_case),
        ("trim", 0, trim),
        ("trimEnd", 0, trim_end),
        ("trimStart", 0, trim_start),
        ("valueOf", 0, to_string),
        ("isWellFormed", 0, is_well_formed),
        ("toWellFormed", 0, to_well_formed),
        ("anchor", 1, html_anchor),
        ("big", 0, html_big),
        ("blink", 0, html_blink),
        ("bold", 0, html_bold),
        ("fixed", 0, html_fixed),
        ("fontcolor", 1, html_fontcolor),
        ("fontsize", 1, html_fontsize),
        ("italics", 0, html_italics),
        ("link", 1, html_link),
        ("small", 0, html_small),
        ("strike", 0, html_strike),
        ("sub", 0, html_sub),
        ("sup", 0, html_sup),
    ];
    for (name, arity, f) in fns {
        let id = rt.def_fn(proto, name, *arity, *f);
        if *name == "match" {
            rt.intr.string_match = id;
        } else if *name == "replace" {
            rt.intr.string_replace = id;
        }
    }
    let te = rt.get_str(proto, "trimEnd").unwrap_or(Value::Undefined);
    rt.def_val(proto, "trimRight", te, WC);
    let ts = rt.get_str(proto, "trimStart").unwrap_or(Value::Undefined);
    rt.def_val(proto, "trimLeft", ts, WC);
    let si = rt.def_fn_sym(proto, sym::ITERATOR, "[Symbol.iterator]", 0, iterator);
    rt.intr.string_iter_fn = si;
    rt.heap.get_mut(proto).is_proto = true;
}

fn this_str(rt: &mut Runtime, this: &Value) -> Result<JsStr, Value> {
    match this {
        Value::String(s) => Ok(s.clone()),
        Value::Undefined | Value::Null => Err(rt.type_error("String.prototype method called on null or undefined")),
        other => rt.to_js_string(other),
    }
}

fn string_ctor(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let nt = rt.new_target.clone();
    let s = match args.first() {
        None => JsStr::empty(),
        Some(Value::Symbol(sy)) if nt.is_undefined() => JsStr::new(&super::symbol::symbol_descriptive_string(rt, *sy)),
        Some(v) => rt.to_js_string(v)?,
    };
    if nt.is_undefined() {
        return Ok(Value::String(s));
    }
    let proto = rt.proto_for_new(rt.intr.string_proto)?;
    Ok(Value::Object(rt.alloc(Object::new(Some(proto), Kind::String(s)))))
}

fn from_char_code(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let mut out = Vec::with_capacity(args.len());
    for a in args {
        out.push(rt.to_uint32(a)? as u16);
    }
    Ok(Value::String(JsStr::from_units(out)))
}

fn push_cp(out: &mut Vec<u16>, c: u32) {
    if c >= 0x10000 {
        let c = c - 0x10000;
        out.push(0xD800 + (c >> 10) as u16);
        out.push(0xDC00 + (c & 0x3FF) as u16);
    } else {
        out.push(c as u16);
    }
}

fn from_code_point(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let mut out = Vec::with_capacity(args.len());
    for a in args {
        let n = rt.to_num(a)?;
        if n.fract() != 0.0 || !(0.0..=1114111.0).contains(&n) {
            let d = rt.describe(a);
            return Err(rt.range_error(&format!("Invalid code point {}", d)));
        }
        push_cp(&mut out, n as u32);
    }
    Ok(Value::String(JsStr::from_units(out)))
}

fn raw(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let cooked = rt.to_object(&arg(args, 0))?;
    let rawv = rt.get_o(cooked, PropKey::Atom(atoms::RAW))?;
    let rawo = rt.to_object(&rawv)?;
    let len = rt.length_of(rawo)?;
    let mut out: Vec<u16> = Vec::new();
    let mut i = 0.0;
    while i < len {
        let key = rt.index_key(i);
        let v = rt.get_o(rawo, key)?;
        let s = rt.to_js_string(&v)?;
        out.extend_from_slice(s.as_slice());
        if i + 1.0 < len {
            if let Some(sub) = args.get(i as usize + 1) {
                let s = rt.to_js_string(sub)?;
                out.extend_from_slice(s.as_slice());
            }
        }
        i += 1.0;
    }
    Ok(Value::String(JsStr::from_units(out)))
}

fn to_string(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    match this {
        Value::String(_) => Ok(this.clone()),
        Value::Object(o) => match &rt.heap.get(*o).kind {
            Kind::String(s) => Ok(Value::String(s.clone())),
            _ => Err(rt.type_error("String.prototype.valueOf requires that 'this' be a String")),
        },
        _ => Err(rt.type_error("String.prototype.valueOf requires that 'this' be a String")),
    }
}

fn at(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let s = this_str(rt, this)?;
    let len = s.len() as f64;
    let rel = rt.to_integer_or_inf(&arg(args, 0))?;
    let k = if rel >= 0.0 { rel } else { len + rel };
    if k < 0.0 || k >= len {
        return Ok(Value::Undefined);
    }
    Ok(rt.char_str(s.as_slice()[k as usize]))
}

fn char_at(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let s = this_str(rt, this)?;
    let p = rt.to_integer_or_inf(&arg(args, 0))?;
    if p < 0.0 || p >= s.len() as f64 {
        return Ok(Value::String(JsStr::empty()));
    }
    Ok(rt.char_str(s.as_slice()[p as usize]))
}

fn char_code_at(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let s = this_str(rt, this)?;
    let p = rt.to_integer_or_inf(&arg(args, 0))?;
    if p < 0.0 || p >= s.len() as f64 {
        return Ok(Value::Number(f64::NAN));
    }
    Ok(Value::Number(s.as_slice()[p as usize] as f64))
}

fn code_point_at(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let s = this_str(rt, this)?;
    let p = rt.to_integer_or_inf(&arg(args, 0))?;
    let u = s.as_slice();
    if p < 0.0 || p >= u.len() as f64 {
        return Ok(Value::Undefined);
    }
    let i = p as usize;
    let a = u[i] as u32;
    if (0xD800..0xDC00).contains(&a) && i + 1 < u.len() {
        let b = u[i + 1] as u32;
        if (0xDC00..0xE000).contains(&b) {
            return Ok(Value::Number((0x10000 + ((a - 0xD800) << 10) + (b - 0xDC00)) as f64));
        }
    }
    Ok(Value::Number(a as f64))
}

fn concat(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let s = this_str(rt, this)?;
    if args.is_empty() {
        return Ok(Value::String(s));
    }
    if args.len() == 1 {
        let t = rt.to_js_string(&args[0])?;
        rt.check_str_len((s.len() + t.len()) as f64)?;
        return Ok(Value::String(JsStr::concat(&s, &t)));
    }
    let mut parts: Vec<JsStr> = Vec::with_capacity(args.len());
    let mut total = s.len();
    for a in args {
        let t = rt.to_js_string(a)?;
        total = total.saturating_add(t.len());
        rt.check_str_len(total as f64)?;
        parts.push(t);
    }
    let mut buf: Vec<u16> = Vec::with_capacity(total);
    buf.extend_from_slice(s.as_slice());
    for p in &parts {
        buf.extend_from_slice(p.as_slice());
    }
    Ok(Value::String(JsStr::from_vec_buf(buf)))
}

pub(crate) fn find_sub(hay: &[u16], needle: &[u16], from: usize) -> Option<usize> {
    if needle.is_empty() {
        return if from <= hay.len() { Some(from) } else { None };
    }
    if needle.len() > hay.len() {
        return None;
    }
    let first = needle[0];
    let last = hay.len() - needle.len();
    let mut i = from;
    while i <= last {
        if hay[i] == first && hay[i..i + needle.len()] == *needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn no_regexp(rt: &mut Runtime, v: &Value, what: &str) -> Result<(), Value> {
    if rt.is_regexp(v)? {
        return Err(rt.type_error(&format!("First argument to String.prototype.{} must not be a regular expression", what)));
    }
    Ok(())
}

fn ends_with(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let s = this_str(rt, this)?;
    no_regexp(rt, &arg(args, 0), "endsWith")?;
    let search = rt.to_js_string(&arg(args, 0))?;
    let len = s.len() as f64;
    let e = arg(args, 1);
    let end = if e.is_undefined() { len } else { rt.to_integer_or_inf(&e)?.clamp(0.0, len) } as usize;
    let n = search.len();
    if n > end {
        return Ok(Value::Bool(false));
    }
    Ok(Value::Bool(s.as_slice()[end - n..end] == *search.as_slice()))
}

fn starts_with(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let s = this_str(rt, this)?;
    no_regexp(rt, &arg(args, 0), "startsWith")?;
    let search = rt.to_js_string(&arg(args, 0))?;
    let len = s.len() as f64;
    let start = rt.to_integer_or_inf(&arg(args, 1))?.clamp(0.0, len) as usize;
    let n = search.len();
    if start + n > s.len() {
        return Ok(Value::Bool(false));
    }
    Ok(Value::Bool(s.as_slice()[start..start + n] == *search.as_slice()))
}

fn includes(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let s = this_str(rt, this)?;
    no_regexp(rt, &arg(args, 0), "includes")?;
    let search = rt.to_js_string(&arg(args, 0))?;
    let start = rt.to_integer_or_inf(&arg(args, 1))?.clamp(0.0, s.len() as f64) as usize;
    Ok(Value::Bool(find_sub(s.as_slice(), search.as_slice(), start).is_some()))
}

fn index_of(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let s = this_str(rt, this)?;
    let search = rt.to_js_string(&arg(args, 0))?;
    let start = rt.to_integer_or_inf(&arg(args, 1))?.clamp(0.0, s.len() as f64) as usize;
    Ok(Value::Number(find_sub(s.as_slice(), search.as_slice(), start).map(|i| i as f64).unwrap_or(-1.0)))
}

fn last_index_of(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let s = this_str(rt, this)?;
    let search = rt.to_js_string(&arg(args, 0))?;
    let n = rt.to_num(&arg(args, 1))?;
    let len = s.len();
    let pos = if n.is_nan() { f64::INFINITY } else { n.trunc() };
    let n = search.len();
    if n > len {
        return Ok(Value::Number(-1.0));
    }
    let mut i = (pos.clamp(0.0, (len - n) as f64)) as usize;
    let h = s.as_slice();
    let nd = search.as_slice();
    loop {
        if h[i..i + n] == *nd {
            return Ok(Value::Number(i as f64));
        }
        if i == 0 {
            return Ok(Value::Number(-1.0));
        }
        i -= 1;
    }
}

fn locale_compare(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let s = this_str(rt, this)?;
    let t = rt.to_js_string(&arg(args, 0))?;
    // Normalize both strings to NFC so canonically equivalent sequences compare equal (§22.1.3.10).
    let a = if s.as_slice().iter().all(|&u| u < 0xA0) {
        s.to_rust_string()
    } else {
        String::from_utf16_lossy(&crate::normalize::normalize(s.as_slice(), crate::normalize::Form::Nfc))
    };
    let b = if t.as_slice().iter().all(|&u| u < 0xA0) {
        t.to_rust_string()
    } else {
        String::from_utf16_lossy(&crate::normalize::normalize(t.as_slice(), crate::normalize::Form::Nfc))
    };
    // Code point order, case-insensitive first so that "a" < "B" as most locales have it.
    let la = a.to_lowercase();
    let lb = b.to_lowercase();
    let o = la.cmp(&lb).then_with(|| b.cmp(&a));
    Ok(Value::Number(match o {
        std::cmp::Ordering::Less => -1.0,
        std::cmp::Ordering::Equal => 0.0,
        std::cmp::Ordering::Greater => 1.0,
    }))
}

/// Dispatch to `regexp[@@method](string, ...)` if the argument provides it.
fn via_symbol(rt: &mut Runtime, this: &Value, target: &Value, s: crate::value::Symbol, extra: &[Value]) -> Result<Option<Value>, Value> {
    if this.is_nullish() {
        return Err(rt.type_error("String.prototype method called on null or undefined"));
    }
    // Only objects are asked for a custom matcher/replacer/splitter
    // (ES2025: primitives never consult Symbol.match & co.).
    if !target.is_object() {
        return Ok(None);
    }
    if let Some(m) = rt.get_method(target, PropKey::Sym(s))? {
        let mut a = vec![this.clone()];
        a.extend_from_slice(extra);
        return Ok(Some(rt.call_value(&m, target, &a)?));
    }
    Ok(None)
}

fn regexp_from(rt: &mut Runtime, pattern: &Value, flags: &str) -> Result<Value, Value> {
    let p = if pattern.is_undefined() { JsStr::empty() } else { rt.to_js_string(pattern)? };
    let proto = rt.intr.regexp_proto;
    Ok(Value::Object(rt.regexp_create(&p, &JsStr::new(flags), proto)?))
}

fn match_(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let re = arg(args, 0);
    if let Some(r) = via_symbol(rt, this, &re, sym::MATCH, &[])? {
        return Ok(r);
    }
    let s = this_str(rt, this)?;
    let rx = regexp_from(rt, &re, "")?;
    let m = rt.get_v(&rx, PropKey::Sym(sym::MATCH))?;
    rt.call_value(&m, &rx, &[Value::String(s)])
}

fn match_all(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let re = arg(args, 0);
    if this.is_nullish() {
        return Err(rt.type_error("String.prototype.matchAll called on null or undefined"));
    }
    if !re.is_nullish() {
        if rt.is_regexp(&re)? {
            if let Value::Object(ro) = &re {
                let f = rt.get_o(*ro, PropKey::Atom(atoms::FLAGS))?;
                if f.is_nullish() {
                    return Err(rt.type_error("String.prototype.matchAll called with a non-global RegExp argument"));
                }
                let fs = rt.to_js_string(&f)?;
                if !fs.as_slice().contains(&(b'g' as u16)) {
                    return Err(rt.type_error("String.prototype.matchAll called with a non-global RegExp argument"));
                }
            }
        }
        if let Some(r) = via_symbol(rt, this, &re, sym::MATCH_ALL, &[])? {
            return Ok(r);
        }
    }
    let s = this_str(rt, this)?;
    let rx = regexp_from(rt, &re, "g")?;
    let m = rt.get_v(&rx, PropKey::Sym(sym::MATCH_ALL))?;
    rt.call_value(&m, &rx, &[Value::String(s)])
}

fn search(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let re = arg(args, 0);
    if let Some(r) = via_symbol(rt, this, &re, sym::SEARCH, &[])? {
        return Ok(r);
    }
    let s = this_str(rt, this)?;
    let rx = regexp_from(rt, &re, "")?;
    let m = rt.get_v(&rx, PropKey::Sym(sym::SEARCH))?;
    rt.call_value(&m, &rx, &[Value::String(s)])
}

fn normalize(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let s = this_str(rt, this)?;
    let f = arg(args, 0);
    use crate::normalize::Form;
    let form = if f.is_undefined() {
        Form::Nfc
    } else {
        let fs = rt.to_js_string(&f)?.to_rust_string();
        match fs.as_str() {
            "NFC" => Form::Nfc,
            "NFD" => Form::Nfd,
            "NFKC" => Form::Nfkc,
            "NFKD" => Form::Nfkd,
            _ => return Err(rt.range_error(&format!("The normalization form should be one of NFC, NFD, NFKC, NFKD. Got {}", fs))),
        }
    };
    let units = s.as_slice();
    if units.iter().all(|&u| u < 0xA0) {
        return Ok(Value::String(s));
    }
    Ok(Value::String(JsStr::from_units(crate::normalize::normalize(units, form))))
}

fn pad(rt: &mut Runtime, this: &Value, args: &[Value], at_start: bool) -> R {
    let s = this_str(rt, this)?;
    let max = rt.to_length(&arg(args, 0))?;
    let len = s.len();
    if max <= len as f64 {
        return Ok(Value::String(s));
    }
    let f = arg(args, 1);
    let filler = if f.is_undefined() { JsStr::new(" ") } else { rt.to_js_string(&f)? };
    if filler.is_empty() {
        return Ok(Value::String(s));
    }
    if max > rt.max_str_len as f64 {
        return Err(rt.range_error("Invalid string length"));
    }
    let fill_len = max as usize - len;
    let mut padv: Vec<u16> = Vec::with_capacity(fill_len);
    let fu = filler.as_slice();
    while padv.len() < fill_len {
        let take = (fill_len - padv.len()).min(fu.len());
        padv.extend_from_slice(&fu[..take]);
    }
    let mut out = Vec::with_capacity(max as usize);
    if at_start {
        out.extend_from_slice(&padv);
        out.extend_from_slice(s.as_slice());
    } else {
        out.extend_from_slice(s.as_slice());
        out.extend_from_slice(&padv);
    }
    Ok(Value::String(JsStr::from_units(out)))
}

fn pad_end(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    pad(rt, this, args, false)
}
fn pad_start(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    pad(rt, this, args, true)
}

fn repeat(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let s = this_str(rt, this)?;
    let n = rt.to_integer_or_inf(&arg(args, 0))?;
    if n < 0.0 || n.is_infinite() {
        return Err(rt.range_error("Invalid count value"));
    }
    if s.is_empty() || n == 0.0 {
        return Ok(Value::String(JsStr::empty()));
    }
    if n * s.len() as f64 > rt.max_str_len as f64 {
        return Err(rt.range_error("Invalid string length"));
    }
    let mut out = Vec::with_capacity(s.len() * n as usize);
    for _ in 0..n as usize {
        out.extend_from_slice(s.as_slice());
    }
    Ok(Value::String(JsStr::from_units(out)))
}

fn replace_impl(rt: &mut Runtime, this: &Value, args: &[Value], all: bool) -> R {
    let search_value = arg(args, 0);
    let replace_value = arg(args, 1);
    if this.is_nullish() {
        return Err(rt.type_error("String.prototype.replace called on null or undefined"));
    }
    if all && !search_value.is_nullish() && rt.is_regexp(&search_value)? {
        if let Value::Object(ro) = &search_value {
            let f = rt.get_o(*ro, PropKey::Atom(atoms::FLAGS))?;
            if f.is_nullish() {
                return Err(rt.type_error("replaceAll must be called with a global RegExp"));
            }
            let fs = rt.to_js_string(&f)?;
            if !fs.as_slice().contains(&(b'g' as u16)) {
                return Err(rt.type_error("replaceAll must be called with a global RegExp"));
            }
        }
    }
    if let Some(r) = via_symbol(rt, this, &search_value, sym::REPLACE, std::slice::from_ref(&replace_value))? {
        return Ok(r);
    }
    let s = this_str(rt, this)?;
    let search = rt.to_js_string(&search_value)?;
    let functional = rt.is_callable(&replace_value);
    let rep = if functional { JsStr::empty() } else { rt.to_js_string(&replace_value)? };
    let su = s.as_slice();
    let nd = search.as_slice();
    let mut positions = Vec::new();
    let adv = nd.len().max(1);
    let mut from = 0;
    while let Some(p) = find_sub(su, nd, from) {
        positions.push(p);
        if !all {
            break;
        }
        from = p + adv;
        if from > su.len() {
            break;
        }
    }
    if positions.is_empty() {
        return Ok(Value::String(s));
    }
    let mut out: Vec<u16> = Vec::with_capacity(su.len());
    let mut end = 0;
    for p in positions {
        let r = if functional {
            let v = rt.call_value(&replace_value, &Value::Undefined, &[Value::String(search.clone()), Value::Number(p as f64), Value::String(s.clone())])?;
            rt.to_js_string(&v)?
        } else {
            get_substitution(rt, &search, &s, p, &[], &Value::Undefined, &rep)?
        };
        out.extend_from_slice(&su[end..p]);
        out.extend_from_slice(r.as_slice());
        end = p + nd.len();
    }
    if end < su.len() {
        out.extend_from_slice(&su[end..]);
    }
    Ok(Value::String(JsStr::from_units(out)))
}

fn replace(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    replace_impl(rt, this, args, false)
}
fn replace_all(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    replace_impl(rt, this, args, true)
}

fn slice(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let s = this_str(rt, this)?;
    let len = s.len() as f64;
    let from = rt.rel_index(&arg(args, 0), len, 0.0)?;
    let to = rt.rel_index(&arg(args, 1), len, len)?;
    if from >= to {
        return Ok(Value::String(JsStr::empty()));
    }
    Ok(Value::String(s.substring(from as usize, to as usize)))
}

fn split(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let sep = arg(args, 0);
    let limit = arg(args, 1);
    if let Some(r) = via_symbol(rt, this, &sep, sym::SPLIT, std::slice::from_ref(&limit))? {
        return Ok(r);
    }
    let s = this_str(rt, this)?;
    let lim = if limit.is_undefined() { u32::MAX } else { rt.to_uint32(&limit)? } as usize;
    let r = rt.to_js_string(&sep)?;
    if lim == 0 {
        return Ok(Value::Object(rt.new_array_from(Vec::new())));
    }
    if sep.is_undefined() {
        return Ok(Value::Object(rt.new_array_from(vec![Value::String(s)])));
    }
    let su = s.as_slice();
    let ru = r.as_slice();
    if su.is_empty() {
        let mut elems = Vec::new();
        if !ru.is_empty() {
            elems.push(Some(Value::String(s.clone())));
        }
        let len = elems.len() as u32;
        let ap = rt.intr.array_proto;
        return Ok(Value::Object(rt.heap.alloc_array(ap, elems, len)));
    }
    if ru.is_empty() {
        let count = su.len().min(lim);
        let mut elems = Vec::with_capacity(count);
        for &u in su.iter().take(count) {
            elems.push(Some(rt.char_str(u)));
        }
        let ap = rt.intr.array_proto;
        return Ok(Value::Object(rt.heap.alloc_array(ap, elems, count as u32)));
    }
    let mut elems: Vec<Option<Value>> = Vec::new();
    let make_chunk = |rt: &Runtime, chunk: &[u16]| -> Value {
        if chunk.is_empty() {
            Value::String(rt.interner.get(atoms::EMPTY).clone())
        } else if chunk.len() == 1 && (chunk[0] as usize) < rt.char_strs.len() {
            Value::String(rt.char_strs[chunk[0] as usize].clone())
        } else {
            Value::String(JsStr::from_slice(chunk))
        }
    };
    let mut p = 0;
    if ru.len() == 1 {
        let needle = ru[0];
        let mut i = 0usize;
        let slen = su.len();
        #[cfg(target_arch = "x86_64")]
        {
            use std::arch::x86_64::{__m128i, _mm_cmpeq_epi16, _mm_loadu_si128, _mm_movemask_epi8, _mm_set1_epi16};
            // SAFETY: x86_64 guarantees SSE2; `i + 8 <= slen` ensures 16-byte load is in bounds.
            unsafe {
                let target = _mm_set1_epi16(needle as i16);
                while i + 8 <= slen {
                    let chunk = _mm_loadu_si128(su.as_ptr().add(i) as *const __m128i);
                    let mut mask = _mm_movemask_epi8(_mm_cmpeq_epi16(chunk, target)) as u32;
                    while mask != 0 {
                        let k = (mask.trailing_zeros() >> 1) as usize;
                        let idx = i + k;
                        elems.push(Some(make_chunk(rt, &su[p..idx])));
                        if elems.len() >= lim {
                            let len = elems.len() as u32;
                            let ap = rt.intr.array_proto;
                            return Ok(Value::Object(rt.heap.alloc_array(ap, elems, len)));
                        }
                        p = idx + 1;
                        mask &= !(3u32 << (k * 2));
                    }
                    i += 8;
                }
            }
        }
        while i < slen {
            if su[i] == needle {
                elems.push(Some(make_chunk(rt, &su[p..i])));
                if elems.len() >= lim {
                    let len = elems.len() as u32;
                    let ap = rt.intr.array_proto;
                    return Ok(Value::Object(rt.heap.alloc_array(ap, elems, len)));
                }
                i += 1;
                p = i;
            } else {
                i += 1;
            }
        }
    } else {
        while let Some(q) = find_sub(su, ru, p) {
            elems.push(Some(make_chunk(rt, &su[p..q])));
            if elems.len() >= lim {
                let len = elems.len() as u32;
                let ap = rt.intr.array_proto;
                return Ok(Value::Object(rt.heap.alloc_array(ap, elems, len)));
            }
            p = q + ru.len();
        }
    }
    elems.push(Some(make_chunk(rt, &su[p..])));
    let len = elems.len() as u32;
    let ap = rt.intr.array_proto;
    Ok(Value::Object(rt.heap.alloc_array(ap, elems, len)))
}

fn substr(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let s = this_str(rt, this)?;
    let size = s.len() as f64;
    let start = rt.rel_index(&arg(args, 0), size, 0.0)?;
    let l = arg(args, 1);
    let len = if l.is_undefined() { size } else { rt.to_integer_or_inf(&l)? };
    let end = (start + len.clamp(0.0, size)).min(size);
    if start >= end {
        return Ok(Value::String(JsStr::empty()));
    }
    Ok(Value::String(s.substring(start as usize, end as usize)))
}

fn substring(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let s = this_str(rt, this)?;
    let len = s.len() as f64;
    let a = rt.to_integer_or_inf(&arg(args, 0))?.clamp(0.0, len);
    let e = arg(args, 1);
    let b = if e.is_undefined() { len } else { rt.to_integer_or_inf(&e)?.clamp(0.0, len) };
    let (from, to) = if a < b { (a, b) } else { (b, a) };
    Ok(Value::String(s.substring(from as usize, to as usize)))
}

/// Full case mapping over UTF-16, leaving lone surrogates untouched.
fn map_case(units: &[u16], upper: bool) -> Vec<u16> {
    // ASCII fast path.
    if units.iter().all(|&u| u < 128) {
        return units.iter().map(|&u| if upper { (u as u8).to_ascii_uppercase() as u16 } else { (u as u8).to_ascii_lowercase() as u16 }).collect();
    }
    let mut out = Vec::with_capacity(units.len());
    let mut buf = String::new();
    let flush = |buf: &mut String, out: &mut Vec<u16>| {
        if !buf.is_empty() {
            let m = if upper { buf.to_uppercase() } else { buf.to_lowercase() };
            out.extend(m.encode_utf16());
            buf.clear();
        }
    };
    for r in char::decode_utf16(units.iter().copied()) {
        match r {
            Ok(c) => buf.push(c),
            Err(e) => {
                flush(&mut buf, &mut out);
                out.push(e.unpaired_surrogate());
            }
        }
    }
    flush(&mut buf, &mut out);
    out
}

pub(crate) fn to_lower_case(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let s = this_str(rt, this)?;
    let sl = s.as_slice();
    if sl.is_empty() {
        return Ok(Value::String(s));
    }
    if sl.len() == 1 && sl[0] < 128 {
        let b = (sl[0] as u8).to_ascii_lowercase();
        return Ok(Value::String(JsStr::ascii_char(b)));
    }
    if sl.len() <= 11 && sl.iter().all(|&u| u < 128) {
        let mut buf = [0u16; 11];
        for (i, &u) in sl.iter().enumerate() {
            buf[i] = (u as u8).to_ascii_lowercase() as u16;
        }
        return Ok(Value::String(JsStr::from_slice(&buf[..sl.len()])));
    }
    Ok(Value::String(JsStr::from_units(map_case(sl, false))))
}
pub(crate) fn to_upper_case(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let s = this_str(rt, this)?;
    let sl = s.as_slice();
    if sl.is_empty() {
        return Ok(Value::String(s));
    }
    if sl.len() == 1 && sl[0] < 128 {
        let b = (sl[0] as u8).to_ascii_uppercase();
        return Ok(Value::String(JsStr::ascii_char(b)));
    }
    if sl.len() <= 11 && sl.iter().all(|&u| u < 128) {
        let mut buf = [0u16; 11];
        for (i, &u) in sl.iter().enumerate() {
            buf[i] = (u as u8).to_ascii_uppercase() as u16;
        }
        return Ok(Value::String(JsStr::from_slice(&buf[..sl.len()])));
    }
    Ok(Value::String(JsStr::from_units(map_case(sl, true))))
}

fn trim(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let s = this_str(rt, this)?;
    let u = s.as_slice();
    let t = trim_ws(u);
    // SAFETY: `t` is a subslice of `u`.
    let a = unsafe { t.as_ptr().offset_from(u.as_ptr()) } as usize;
    let (a, b) = (a, a + t.len());
    Ok(Value::String(s.substring(a, b)))
}
fn trim_end(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let s = this_str(rt, this)?;
    let u = s.as_slice();
    let mut b = u.len();
    while b > 0 && is_js_whitespace(u[b - 1]) {
        b -= 1;
    }
    Ok(Value::String(s.substring(0, b)))
}
fn trim_start(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let s = this_str(rt, this)?;
    let u = s.as_slice();
    let mut a = 0;
    while a < u.len() && is_js_whitespace(u[a]) {
        a += 1;
    }
    let n = u.len();
    Ok(Value::String(s.substring(a, n)))
}

fn is_well_formed(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let s = this_str(rt, this)?;
    Ok(Value::Bool(char::decode_utf16(s.as_slice().iter().copied()).all(|r| r.is_ok())))
}
fn to_well_formed(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let s = this_str(rt, this)?;
    let mut out = Vec::with_capacity(s.len());
    for r in char::decode_utf16(s.as_slice().iter().copied()) {
        match r {
            Ok(c) => push_cp(&mut out, c as u32),
            Err(_) => out.push(0xFFFD),
        }
    }
    Ok(Value::String(JsStr::from_units(out)))
}

fn iterator(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let s = this_str(rt, this)?;
    let p = rt.intr.string_iter_proto;
    Ok(Value::Object(rt.alloc(Object::new(Some(p), Kind::Iter(Box::new(IterState::String { s, pos: 0 }))))))
}

/// CreateHTML (Annex B.2.2.2.1).
fn html(rt: &mut Runtime, this: &Value, tag: &str, attr: Option<(&str, Value)>) -> R {
    let s = this_str(rt, this)?;
    let mut out = format!("<{}", tag);
    if let Some((name, v)) = attr {
        let vs = rt.to_js_string(&v)?.to_rust_string().replace('"', "&quot;");
        out.push_str(&format!(" {}=\"{}\"", name, vs));
    }
    out.push('>');
    let mut units: Vec<u16> = out.encode_utf16().collect();
    units.extend_from_slice(s.as_slice());
    units.extend(format!("</{}>", tag).encode_utf16());
    Ok(Value::String(JsStr::from_units(units)))
}
fn html_anchor(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    html(rt, this, "a", Some(("name", arg(args, 0))))
}
fn html_big(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    html(rt, this, "big", None)
}
fn html_blink(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    html(rt, this, "blink", None)
}
fn html_bold(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    html(rt, this, "b", None)
}
fn html_fixed(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    html(rt, this, "tt", None)
}
fn html_fontcolor(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    html(rt, this, "font", Some(("color", arg(args, 0))))
}
fn html_fontsize(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    html(rt, this, "font", Some(("size", arg(args, 0))))
}
fn html_italics(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    html(rt, this, "i", None)
}
fn html_link(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    html(rt, this, "a", Some(("href", arg(args, 0))))
}
fn html_small(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    html(rt, this, "small", None)
}
fn html_strike(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    html(rt, this, "strike", None)
}
fn html_sub(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    html(rt, this, "sub", None)
}
fn html_sup(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    html(rt, this, "sup", None)
}
