//! Global functions and values (ECMA-262 §19), `console`, and Annex B escape/unescape.

use super::R;
use crate::compiler::ScriptKind;
use crate::heap::*;
use crate::interp::{ConsoleLevel, ErrKind, Runtime};
use crate::numconv;
use crate::ops::arg;
use crate::value::{JsStr, PropKey, Value};

pub(crate) fn init(rt: &mut Runtime) {
    let g = rt.global;
    rt.def_val(g, "undefined", Value::Undefined, 0);
    rt.def_val(g, "NaN", Value::Number(f64::NAN), 0);
    rt.def_val(g, "Infinity", Value::Number(f64::INFINITY), 0);
    let pi = rt.def_fn(g, "parseInt", 2, parse_int);
    let pf = rt.def_fn(g, "parseFloat", 1, parse_float);
    rt.def_fn(g, "isNaN", 1, is_nan);
    rt.def_fn(g, "isFinite", 1, is_finite);
    rt.intr.eval_fn = rt.def_fn(g, "eval", 1, eval);
    rt.def_fn(g, "encodeURIComponent", 1, encode_uri_component);
    rt.def_fn(g, "encodeURI", 1, encode_uri);
    rt.def_fn(g, "decodeURIComponent", 1, decode_uri_component);
    rt.def_fn(g, "decodeURI", 1, decode_uri);
    rt.def_fn(g, "escape", 1, escape);
    rt.def_fn(g, "unescape", 1, unescape);
    if let Ok(Value::Object(num)) = rt.get_str(g, "Number") {
        rt.def_val(num, "parseInt", Value::Object(pi), WC);
        rt.def_val(num, "parseFloat", Value::Object(pf), WC);
    }
    let op = rt.intr.object_proto;
    let console = rt.heap.alloc(Object::new(Some(op), Kind::Ordinary));
    rt.def_val(g, "console", Value::Object(console), WC);
    rt.def_fn(console, "log", 0, console_log);
    rt.def_fn(console, "info", 0, console_info);
    rt.def_fn(console, "warn", 0, console_warn);
    rt.def_fn(console, "error", 0, console_error);
    rt.def_fn(console, "debug", 0, console_debug);
    rt.def_fn(console, "trace", 0, console_trace);
    rt.def_fn(console, "assert", 0, console_assert);
    rt.def_fn(console, "dir", 0, console_dir);
    rt.def_fn(console, "dirxml", 0, console_dir);
    rt.def_fn(console, "table", 0, console_table);
    rt.def_fn(console, "group", 0, console_group);
    rt.def_fn(console, "groupCollapsed", 0, console_group);
    rt.def_fn(console, "groupEnd", 0, console_group_end);
    rt.def_fn(console, "time", 0, console_time);
    rt.def_fn(console, "timeLog", 0, console_time_log);
    rt.def_fn(console, "timeEnd", 0, console_time_end);
    rt.def_fn(console, "count", 0, console_count);
    rt.def_fn(console, "countReset", 0, console_count_reset);
    rt.def_fn(console, "clear", 0, console_clear);
}

fn parse_int(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let s = rt.to_js_string(&arg(args, 0))?;
    let mut radix = rt.to_int32(&arg(args, 1))?;
    let t = numconv::trim_ws(s.as_slice());
    let mut i = 0;
    let mut neg = false;
    if let Some(&c) = t.first() {
        if c == b'-' as u16 {
            neg = true;
            i = 1;
        } else if c == b'+' as u16 {
            i = 1;
        }
    }
    let mut strip = true;
    if radix != 0 {
        if !(2..=36).contains(&radix) {
            return Ok(Value::Number(f64::NAN));
        }
        if radix != 16 {
            strip = false;
        }
    } else {
        radix = 10;
    }
    if strip && t.len() >= i + 2 && t[i] == b'0' as u16 && (t[i + 1] == b'x' as u16 || t[i + 1] == b'X' as u16) {
        i += 2;
        radix = 16;
    }
    let start = i;
    let mut v = 0.0f64;
    let mut digits = String::new();
    while i < t.len() {
        let d = match char::from_u32(t[i] as u32).and_then(|c| c.to_digit(radix as u32)) {
            Some(d) => d,
            None => break,
        };
        v = v * radix as f64 + d as f64;
        if radix == 10 {
            digits.push(char::from_digit(d, 10).unwrap_or('0'));
        }
        i += 1;
    }
    if i == start {
        return Ok(Value::Number(f64::NAN));
    }
    // Long decimal strings: let the correctly rounded parser decide.
    if radix == 10 && digits.len() > 15 {
        v = digits.parse().unwrap_or(v);
    }
    Ok(Value::Number(if neg { -v } else { v }))
}

fn parse_float(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let s = rt.to_js_string(&arg(args, 0))?;
    let t = numconv::trim_ws(s.as_slice());
    let bytes: Vec<u8> = t.iter().map(|&u| if u < 128 { u as u8 } else { b'?' }).collect();
    match numconv::parse_decimal_prefix(&bytes) {
        Some((v, _)) => Ok(Value::Number(v)),
        None => Ok(Value::Number(f64::NAN)),
    }
}

fn is_nan(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    Ok(Value::Bool(rt.to_num(&arg(args, 0))?.is_nan()))
}
fn is_finite(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    Ok(Value::Bool(rt.to_num(&arg(args, 0))?.is_finite()))
}

/// Indirect (global) eval. A direct `eval(...)` call is `Op::CallEval`, which
/// runs the code in the caller's scope instead (see `Runtime::direct_eval`).
fn eval(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    match arg(args, 0) {
        Value::String(s) => {
            let s = rt.ensure_can_compile(s, false, "eval")?;
            rt.run_script_units(s.as_slice().to_vec(), "<eval>", ScriptKind::Eval)
        }
        other => match rt.code_for_eval(&other)? {
            // A code-like object (a TrustedScript): its source runs.
            Some(s) => {
                let s = rt.ensure_can_compile(s, true, "eval")?;
                rt.run_script_units(s.as_slice().to_vec(), "<eval>", ScriptKind::Eval)
            }
            None => Ok(other),
        },
    }
}

const URI_RESERVED: &str = ";/?:@&=+$,";
const URI_UNESCAPED: &str = "-_.!~*'()";

fn encode(rt: &mut Runtime, s: &JsStr, keep: &str) -> R {
    let u = s.as_slice();
    let mut out = String::with_capacity(u.len());
    let mut i = 0;
    while i < u.len() {
        let c = u[i] as u32;
        if c < 128 && ((c as u8).is_ascii_alphanumeric() || keep.contains(c as u8 as char)) {
            out.push(c as u8 as char);
            i += 1;
            continue;
        }
        let cp = if (0xDC00..0xE000).contains(&c) {
            return Err(rt.make_error(ErrKind::Uri, "URI malformed"));
        } else if (0xD800..0xDC00).contains(&c) {
            let d = u.get(i + 1).copied().unwrap_or(0) as u32;
            if !(0xDC00..0xE000).contains(&d) {
                return Err(rt.make_error(ErrKind::Uri, "URI malformed"));
            }
            i += 1;
            0x10000 + ((c - 0xD800) << 10) + (d - 0xDC00)
        } else {
            c
        };
        let ch = char::from_u32(cp).unwrap_or('\u{FFFD}');
        let mut buf = [0u8; 4];
        for b in ch.encode_utf8(&mut buf).bytes() {
            out.push_str(&format!("%{:02X}", b));
        }
        i += 1;
    }
    Ok(Value::str(&out))
}

fn decode(rt: &mut Runtime, s: &JsStr, reserved: &str) -> R {
    let u = s.as_slice();
    let mut out: Vec<u16> = Vec::with_capacity(u.len());
    let hex = |i: usize| -> Option<u8> {
        let a = char::from_u32(*u.get(i)? as u32)?.to_digit(16)?;
        let b = char::from_u32(*u.get(i + 1)? as u32)?.to_digit(16)?;
        Some((a * 16 + b) as u8)
    };
    let mut i = 0;
    while i < u.len() {
        if u[i] != b'%' as u16 {
            out.push(u[i]);
            i += 1;
            continue;
        }
        let start = i;
        let b = match hex(i + 1) {
            Some(b) => b,
            None => return Err(rt.make_error(ErrKind::Uri, "URI malformed")),
        };
        i += 3;
        if b < 0x80 {
            if reserved.contains(b as char) {
                out.extend_from_slice(&u[start..i]);
            } else {
                out.push(b as u16);
            }
            continue;
        }
        let n = if b & 0xE0 == 0xC0 {
            2
        } else if b & 0xF0 == 0xE0 {
            3
        } else if b & 0xF8 == 0xF0 {
            4
        } else {
            return Err(rt.make_error(ErrKind::Uri, "URI malformed"));
        };
        let mut bytes = vec![b];
        for _ in 1..n {
            if u.get(i) != Some(&(b'%' as u16)) {
                return Err(rt.make_error(ErrKind::Uri, "URI malformed"));
            }
            match hex(i + 1) {
                Some(x) if x & 0xC0 == 0x80 => bytes.push(x),
                _ => return Err(rt.make_error(ErrKind::Uri, "URI malformed")),
            }
            i += 3;
        }
        match std::str::from_utf8(&bytes) {
            Ok(t) => out.extend(t.encode_utf16()),
            Err(_) => return Err(rt.make_error(ErrKind::Uri, "URI malformed")),
        }
    }
    Ok(Value::String(JsStr::from_units(out)))
}

fn encode_uri_component(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let s = rt.to_js_string(&arg(args, 0))?;
    encode(rt, &s, URI_UNESCAPED)
}
fn encode_uri(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let s = rt.to_js_string(&arg(args, 0))?;
    encode(rt, &s, &format!("{}{}#", URI_RESERVED, URI_UNESCAPED))
}
fn decode_uri_component(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let s = rt.to_js_string(&arg(args, 0))?;
    decode(rt, &s, "")
}
fn decode_uri(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let s = rt.to_js_string(&arg(args, 0))?;
    decode(rt, &s, &format!("{}#", URI_RESERVED))
}

fn escape(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let s = rt.to_js_string(&arg(args, 0))?;
    let mut out = String::new();
    for &c in s.as_slice() {
        if c < 128 && ((c as u8).is_ascii_alphanumeric() || "@*_+-./".contains(c as u8 as char)) {
            out.push(c as u8 as char);
        } else if c < 256 {
            out.push_str(&format!("%{:02X}", c));
        } else {
            out.push_str(&format!("%u{:04X}", c));
        }
    }
    Ok(Value::str(&out))
}

fn unescape(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let s = rt.to_js_string(&arg(args, 0))?;
    let u = s.as_slice();
    let hexn = |i: usize, n: usize| -> Option<u16> {
        let mut v = 0u32;
        for k in 0..n {
            v = v * 16 + char::from_u32(*u.get(i + k)? as u32)?.to_digit(16)?;
        }
        Some(v as u16)
    };
    let mut out = Vec::with_capacity(u.len());
    let mut i = 0;
    while i < u.len() {
        if u[i] == b'%' as u16 {
            if u.get(i + 1) == Some(&(b'u' as u16)) {
                if let Some(v) = hexn(i + 2, 4) {
                    out.push(v);
                    i += 6;
                    continue;
                }
            } else if let Some(v) = hexn(i + 1, 2) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(u[i]);
        i += 1;
    }
    Ok(Value::String(JsStr::from_units(out)))
}

impl Runtime {
    /// Human-readable rendering for console output (never throws; bounded depth).
    pub(crate) fn inspect(&mut self, v: &Value, depth: u32) -> String {
        match v {
            Value::BigInt(b) => format!("{}n", b.to_string_radix(10)),
            Value::String(s) => {
                if depth == 0 {
                    s.to_rust_string()
                } else {
                    format!("'{}'", s)
                }
            }
            Value::Object(o) => {
                let o = *o;
                if self.heap.get(o).is_callable() {
                    let name = match self.heap.get(o).props.get(PropKey::Atom(crate::interner::atoms::NAME)) {
                        Some(Prop { slot: Slot::Data(Value::String(s)), .. }) => s.to_rust_string(),
                        _ => match &self.heap.get(o).kind {
                            Kind::Closure(c) if c.lazy_fn_props => self.interner.atom_string(c.proto.name),
                            _ => String::new(),
                        },
                    };
                    return if name.is_empty() { "[Function (anonymous)]".into() } else { format!("[Function: {}]", name) };
                }
                match &self.heap.get(o).kind {
                    Kind::Error(_) => {
                        let st = self.error_stack(o).map(|s| s.to_rust_string());
                        if let Some(s) = st {
                            return s;
                        }
                        return self.safe_to_string(v);
                    }
                    Kind::Date(_) | Kind::RegExp(_) | Kind::Boolean(_) | Kind::Number(_) | Kind::String(_) | Kind::Symbol(_) | Kind::BigInt(_) => return self.safe_to_string(v),
                    _ => {}
                }
                if depth > 2 {
                    return if matches!(self.heap.get(o).kind, Kind::Array(_)) { "[Array]".into() } else { "[Object]".into() };
                }
                let is_arr = matches!(self.heap.get(o).kind, Kind::Array(_));
                let keys: Vec<PropKey> = match &self.heap.get(o).kind {
                    Kind::Array(a) => (0..a.elems.len().min(100) as u32).map(PropKey::Index).collect(),
                    _ => self.heap.get(o).props.iter().filter(|(k, p)| p.enumerable() && !matches!(k, PropKey::Sym(_))).map(|(k, _)| k).take(100).collect(),
                };
                let mut parts = Vec::new();
                for k in keys {
                    let pv = match &self.heap.get(o).kind {
                        Kind::Array(a) => match k {
                            PropKey::Index(i) => a.elems.get(i as usize).cloned().flatten(),
                            _ => None,
                        },
                        _ => match self.heap.get(o).props.get(k) {
                            Some(Prop { slot: Slot::Data(v), .. }) => Some(v.clone()),
                            Some(_) => {
                                parts.push(format!("{}: [Getter/Setter]", self.interner.key_to_str(k)));
                                continue;
                            }
                            None => None,
                        },
                    };
                    let rendered = match pv {
                        Some(x) => self.inspect(&x, depth + 1),
                        None => "<empty>".to_string(),
                    };
                    if is_arr {
                        parts.push(rendered);
                    } else {
                        parts.push(format!("{}: {}", self.interner.key_to_str(k), rendered));
                    }
                }
                if is_arr {
                    format!("[ {} ]", parts.join(", ")).replace("[  ]", "[]")
                } else if parts.is_empty() {
                    "{}".into()
                } else {
                    format!("{{ {} }}", parts.join(", "))
                }
            }
            other => self.safe_to_string(other),
        }
    }

    /// ToString that swallows exceptions (for diagnostics).
    pub(crate) fn safe_to_string(&mut self, v: &Value) -> String {
        if let Value::Symbol(s) = v {
            return super::symbol::symbol_descriptive_string(self, *s);
        }
        match self.to_js_string(v) {
            Ok(s) => s.to_rust_string(),
            Err(_) => "[object]".to_string(),
        }
    }

    pub(crate) fn console_format_args(&mut self, args: &[Value]) -> String {
        if args.is_empty() {
            return String::new();
        }
        // WHATWG Console format specifiers (%s, %d, %i, %f, %o, %O, %c, %%) when first arg is string.
        if let Value::String(fmt_js) = &args[0] {
            let fmt = fmt_js.to_rust_string();
            if args.len() > 1 && fmt.contains('%') {
                let mut out = String::new();
                let mut chars = fmt.chars().peekable();
                let mut idx = 1usize;
                while let Some(ch) = chars.next() {
                    if ch == '%' && idx < args.len() {
                        match chars.peek().copied() {
                            Some('%') => {
                                chars.next();
                                out.push('%');
                            }
                            Some('s') => {
                                chars.next();
                                let s = self.safe_to_string(&args[idx]);
                                out.push_str(&s);
                                idx += 1;
                            }
                            Some('d') | Some('i') => {
                                chars.next();
                                let n = self.to_number(&args[idx]).trunc();
                                out.push_str(&format!("{}", n as i64));
                                idx += 1;
                            }
                            Some('f') => {
                                chars.next();
                                let n = self.to_number(&args[idx]);
                                out.push_str(&format!("{n}"));
                                idx += 1;
                            }
                            Some('o') | Some('O') => {
                                chars.next();
                                let s = self.inspect(&args[idx], 0);
                                out.push_str(&s);
                                idx += 1;
                            }
                            Some('c') => {
                                // CSS style specifier: consume style argument without printing it raw.
                                chars.next();
                                idx += 1;
                            }
                            _ => out.push('%'),
                        }
                    } else {
                        out.push(ch);
                    }
                }
                for a in &args[idx..] {
                    out.push(' ');
                    out.push_str(&self.inspect(a, 0));
                }
                return out;
            }
        }
        let parts: Vec<String> = args.iter().map(|a| self.inspect(a, 0)).collect();
        parts.join(" ")
    }

    pub(crate) fn console_emit(&mut self, level: ConsoleLevel, args: &[Value]) {
        let line = self.console_format_args(args);
        self.console_emit_raw(level, &line);
    }
}

fn console_label(rt: &mut Runtime, args: &[Value], default: &str) -> String {
    match args.first() {
        Some(v) if !matches!(v, Value::Undefined) => rt.safe_to_string(v),
        _ => default.to_string(),
    }
}

fn console_log(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    rt.console_emit(ConsoleLevel::Log, args);
    Ok(Value::Undefined)
}
fn console_info(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    rt.console_emit(ConsoleLevel::Info, args);
    Ok(Value::Undefined)
}
fn console_warn(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    rt.console_emit(ConsoleLevel::Warn, args);
    Ok(Value::Undefined)
}
fn console_error(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    rt.console_emit(ConsoleLevel::Error, args);
    Ok(Value::Undefined)
}
fn console_debug(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    rt.console_emit(ConsoleLevel::Debug, args);
    Ok(Value::Undefined)
}
fn console_trace(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let header = if args.is_empty() {
        "console.trace".to_string()
    } else {
        format!("Trace: {}", rt.console_format_args(args))
    };
    let trace = rt.format_trace();
    rt.console_emit_raw(ConsoleLevel::Log, &format!("{header}{trace}"));
    Ok(Value::Undefined)
}
fn console_assert(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    if !rt.to_boolean(&arg(args, 0)) {
        let mut a = vec![Value::str("Assertion failed:")];
        a.extend_from_slice(args.get(1..).unwrap_or(&[]));
        rt.console_emit(ConsoleLevel::Error, &a);
    }
    Ok(Value::Undefined)
}
fn console_dir(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let val = arg(args, 0);
    let rendered = match &val {
        Value::Object(o) => {
            let o = *o;
            let keys: Vec<PropKey> = rt.heap.get(o).props.iter().map(|(k, _)| k).take(100).collect();
            let mut parts = Vec::new();
            for k in keys {
                let key_str = rt.interner.key_to_str(k);
                let pv = match rt.heap.get(o).props.get(k) {
                    Some(Prop { slot: Slot::Data(v), .. }) => Some(v.clone()),
                    Some(_) => {
                        parts.push(format!("{key_str}: [Getter/Setter]"));
                        continue;
                    }
                    None => None,
                };
                if let Some(v) = pv {
                    let s = rt.inspect(&v, 1);
                    parts.push(format!("{key_str}: {s}"));
                }
            }
            if parts.is_empty() {
                rt.inspect(&val, 0)
            } else {
                format!("{{ {} }}", parts.join(", "))
            }
        }
        _ => rt.inspect(&val, 0),
    };
    rt.console_emit_raw(ConsoleLevel::Log, &rendered);
    Ok(Value::Undefined)
}
fn console_table(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let Some(first) = args.first() else {
        return Ok(Value::Undefined);
    };
    let Value::Object(obj) = *first else {
        rt.console_emit(ConsoleLevel::Log, args);
        return Ok(Value::Undefined);
    };
    // Build (index, row_value) entries from array or plain object.
    let entries: Vec<(String, Value)> = match &rt.heap.get(obj).kind {
        Kind::Array(a) => a
            .elems
            .iter()
            .enumerate()
            .take(50)
            .filter_map(|(i, el)| el.clone().map(|v| (i.to_string(), v)))
            .collect(),
        _ => {
            let ks: Vec<PropKey> = rt.heap.get(obj).props.iter().filter(|(_, p)| p.enumerable()).map(|(k, _)| k).take(50).collect();
            let mut out = Vec::new();
            for k in ks {
                if let Some(Prop { slot: Slot::Data(v), .. }) = rt.heap.get(obj).props.get(k) {
                    out.push((rt.interner.key_to_str(k).to_rust_string(), v.clone()));
                }
            }
            out
        }
    };
    if entries.is_empty() {
        rt.console_emit(ConsoleLevel::Log, args);
        return Ok(Value::Undefined);
    }
    // Optional column filter (second argument).
    let filter_cols: Option<Vec<String>> = match args.get(1) {
        Some(Value::Object(arr)) => match &rt.heap.get(*arr).kind {
            Kind::Array(a) => {
                let vals: Vec<Value> = a.elems.iter().flatten().cloned().collect();
                Some(vals.iter().map(|v| rt.safe_to_string(v)).collect())
            }
            _ => None,
        },
        _ => None,
    };
    // Collect column names across object rows.
    let mut cols: Vec<String> = Vec::new();
    let mut has_scalar = false;
    for (_, row) in &entries {
        if let Value::Object(ro) = *row {
            let rkeys: Vec<String> = match &rt.heap.get(ro).kind {
                Kind::Array(a) => (0..a.elems.len().min(16)).map(|i| i.to_string()).collect(),
                _ => rt
                    .heap
                    .get(ro)
                    .props
                    .iter()
                    .filter(|(_, p)| p.enumerable())
                    .map(|(k, _)| rt.interner.key_to_str(k).to_rust_string())
                    .take(16)
                    .collect(),
            };
            for ck in rkeys {
                if filter_cols.as_ref().is_none_or(|fc| fc.contains(&ck)) && !cols.contains(&ck) {
                    cols.push(ck);
                }
            }
        } else {
            has_scalar = true;
        }
    }
    if has_scalar && !cols.contains(&"Values".to_string()) {
        cols.push("Values".to_string());
    }
    let mut header = vec!["(index)".to_string()];
    header.extend(cols.iter().cloned());
    let mut rows: Vec<Vec<String>> = Vec::with_capacity(entries.len());
    for (idx_label, row) in &entries {
        let mut cells = vec![idx_label.clone()];
        for col in &cols {
            let cell = match row {
                Value::Object(ro) => {
                    let ro = *ro;
                    let v = match &rt.heap.get(ro).kind {
                        Kind::Array(a) => col.parse::<usize>().ok().and_then(|i| a.elems.get(i).cloned().flatten()),
                        _ => {
                            let pk = match col.parse::<u32>() {
                                Ok(idx) if idx.to_string() == *col => PropKey::Index(idx),
                                _ => PropKey::Atom(rt.interner.intern_str(col)),
                            };
                            match rt.heap.get(ro).props.get(pk) {
                                Some(Prop { slot: Slot::Data(v), .. }) => Some(v.clone()),
                                _ => None,
                            }
                        }
                    };
                    v.map(|x| rt.inspect(&x, 1)).unwrap_or_default()
                }
                other if col == "Values" => rt.inspect(other, 1),
                _ => String::new(),
            };
            cells.push(cell);
        }
        rows.push(cells);
    }
    let mut widths: Vec<usize> = header.iter().map(|h| h.chars().count()).collect();
    for r in &rows {
        for (i, c) in r.iter().enumerate() {
            if let Some(w) = widths.get_mut(i) {
                *w = (*w).max(c.chars().count().min(32));
            }
        }
    }
    let fmt_row = |cells: &[String]| -> String {
        let mut s = String::from("| ");
        for (i, c) in cells.iter().enumerate() {
            let w = widths[i];
            let clipped: String = c.chars().take(w).collect();
            s.push_str(&clipped);
            let pad = w.saturating_sub(clipped.chars().count());
            for _ in 0..pad {
                s.push(' ');
            }
            s.push_str(" | ");
        }
        s.trim_end().to_string()
    };
    let sep = format!(
        "+-{}-+",
        widths.iter().map(|&w| "-".repeat(w)).collect::<Vec<_>>().join("-+-")
    );
    let mut table = String::new();
    table.push_str(&sep);
    table.push('\n');
    table.push_str(&fmt_row(&header));
    table.push('\n');
    table.push_str(&sep);
    for r in &rows {
        table.push('\n');
        table.push_str(&fmt_row(r));
    }
    table.push('\n');
    table.push_str(&sep);
    rt.console_emit_raw(ConsoleLevel::Log, &table);
    Ok(Value::Undefined)
}
fn console_group(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let label = if args.is_empty() { "console.group".to_string() } else { rt.console_format_args(args) };
    rt.console_emit_raw(ConsoleLevel::Log, &format!("▾ {label}"));
    rt.console_state.group_depth = rt.console_state.group_depth.saturating_add(1);
    Ok(Value::Undefined)
}
fn console_group_end(rt: &mut Runtime, _this: &Value, _args: &[Value]) -> R {
    rt.console_state.group_depth = rt.console_state.group_depth.saturating_sub(1);
    Ok(Value::Undefined)
}
fn console_time(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let label = console_label(rt, args, "default");
    if rt.console_state.timers.contains_key(&label) {
        rt.console_emit_raw(ConsoleLevel::Warn, &format!("Timer '{label}' already exists"));
    } else {
        rt.console_state.timers.insert(label, std::time::Instant::now());
    }
    Ok(Value::Undefined)
}
fn console_time_log(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let label = console_label(rt, args, "default");
    if let Some(&start) = rt.console_state.timers.get(&label) {
        let ms = start.elapsed().as_secs_f64() * 1000.0;
        let extra = if args.len() > 1 {
            format!(" {}", rt.console_format_args(&args[1..]))
        } else {
            String::new()
        };
        rt.console_emit_raw(ConsoleLevel::Log, &format!("{label}: {ms:.3} ms{extra}"));
    } else {
        rt.console_emit_raw(ConsoleLevel::Warn, &format!("Timer '{label}' does not exist"));
    }
    Ok(Value::Undefined)
}
fn console_time_end(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let label = console_label(rt, args, "default");
    if let Some(start) = rt.console_state.timers.remove(&label) {
        let ms = start.elapsed().as_secs_f64() * 1000.0;
        rt.console_emit_raw(ConsoleLevel::Log, &format!("{label}: {ms:.3} ms"));
    } else {
        rt.console_emit_raw(ConsoleLevel::Warn, &format!("Timer '{label}' does not exist"));
    }
    Ok(Value::Undefined)
}
fn console_count(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let label = console_label(rt, args, "default");
    let count = rt.console_state.counters.entry(label.clone()).or_insert(0);
    *count += 1;
    let c = *count;
    rt.console_emit_raw(ConsoleLevel::Log, &format!("{label}: {c}"));
    Ok(Value::Undefined)
}
fn console_count_reset(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let label = console_label(rt, args, "default");
    if rt.console_state.counters.remove(&label).is_none() {
        rt.console_emit_raw(ConsoleLevel::Warn, &format!("Count for '{label}' does not exist"));
    }
    Ok(Value::Undefined)
}
fn console_clear(rt: &mut Runtime, _this: &Value, _args: &[Value]) -> R {
    rt.console_state.group_depth = 0;
    rt.console_emit_raw(ConsoleLevel::Info, "\x0cConsole was cleared");
    Ok(Value::Undefined)
}
