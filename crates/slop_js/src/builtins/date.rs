//! Date (ECMA-262 §21.4). Local time is that of the zone the embedder
//! set for the thread (`crate::timezone`), or UTC.

use super::R;
use crate::heap::*;
use crate::interner::sym;
use crate::interp::Runtime;
use crate::ops::{Hint, arg};
use crate::value::{PropKey, Value};

const MS_PER_DAY: f64 = 86_400_000.0;
const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

pub(crate) fn init(rt: &mut Runtime) {
    let op = rt.intr.object_proto;
    let proto = rt.heap.alloc(Object::new(Some(op), Kind::Ordinary));
    rt.heap.get_mut(proto).props.init_dict(56);
    rt.intr.date_proto = proto;
    let ctor = rt.make_ctor("Date", 7, date_ctor, proto);
    rt.def_global("Date", Value::Object(ctor));
    rt.def_fn(ctor, "now", 0, now);
    rt.def_fn(ctor, "parse", 1, parse);
    rt.def_fn(ctor, "UTC", 7, utc);

    macro_rules! getters {
        ($($name:expr, $utc:expr => $f:expr;)*) => {
            $({
                fn native(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
                    let t = this_time(rt, this)?;
                    if t.is_nan() {
                        return Ok(Value::Number(f64::NAN));
                    }
                    let f: fn(f64) -> f64 = $f;
                    Ok(Value::Number(f(t)))
                }
                fn local_native(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
                    let t = this_time(rt, this)?;
                    if t.is_nan() {
                        return Ok(Value::Number(f64::NAN));
                    }
                    let f: fn(f64) -> f64 = $f;
                    Ok(Value::Number(f(local(t))))
                }
                rt.def_fn(proto, $name, 0, local_native);
                rt.def_fn(proto, $utc, 0, native);
            })*
        };
    }
    getters! {
        "getDate", "getUTCDate" => |t| ymd(t).2 as f64;
        "getDay", "getUTCDay" => |t| weekday(t) as f64;
        "getFullYear", "getUTCFullYear" => |t| ymd(t).0 as f64;
        "getHours", "getUTCHours" => |t| hms(t).0 as f64;
        "getMilliseconds", "getUTCMilliseconds" => |t| hms(t).3 as f64;
        "getMinutes", "getUTCMinutes" => |t| hms(t).1 as f64;
        "getMonth", "getUTCMonth" => |t| ymd(t).1 as f64;
        "getSeconds", "getUTCSeconds" => |t| hms(t).2 as f64;
    }
    rt.def_fn(proto, "getYear", 0, get_year);
    rt.def_fn(proto, "getTime", 0, get_time);
    rt.def_fn(proto, "valueOf", 0, get_time);
    rt.def_fn(proto, "getTimezoneOffset", 0, get_timezone_offset);

    macro_rules! setters {
        ($($name:expr, $utc:expr, $arity:expr => $which:expr;)*) => {
            $({
                fn native(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
                    set_fields(rt, this, args, $which, false)
                }
                fn local_native(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
                    set_fields(rt, this, args, $which, true)
                }
                rt.def_fn(proto, $name, $arity, local_native);
                rt.def_fn(proto, $utc, $arity, native);
            })*
        };
    }
    setters! {
        "setMilliseconds", "setUTCMilliseconds", 1 => 6;
        "setSeconds", "setUTCSeconds", 2 => 5;
        "setMinutes", "setUTCMinutes", 3 => 4;
        "setHours", "setUTCHours", 4 => 3;
        "setDate", "setUTCDate", 1 => 2;
        "setMonth", "setUTCMonth", 2 => 1;
        "setFullYear", "setUTCFullYear", 3 => 0;
    }
    rt.def_fn(proto, "setTime", 1, set_time);
    rt.def_fn(proto, "setYear", 1, set_year);
    rt.def_fn(proto, "toISOString", 0, to_iso_string);
    rt.def_fn(proto, "toJSON", 1, to_json);
    rt.def_fn(proto, "toString", 0, to_string);
    rt.def_fn(proto, "toDateString", 0, to_date_string);
    rt.def_fn(proto, "toTimeString", 0, to_time_string);
    let u = rt.def_fn(proto, "toUTCString", 0, to_utc_string);
    rt.def_val(proto, "toGMTString", Value::Object(u), WC);
    rt.def_fn(proto, "toLocaleString", 0, to_locale_string);
    rt.def_fn(proto, "toLocaleDateString", 0, to_locale_date_string);
    rt.def_fn(proto, "toLocaleTimeString", 0, to_locale_time_string);
    let tp = rt.new_native("[Symbol.toPrimitive]", 1, to_primitive);
    rt.raw_set(proto, PropKey::Sym(sym::TO_PRIMITIVE), Value::Object(tp), C);
}

// ---- time arithmetic (§21.4.1) ----

/// Days since the epoch -> (year, month 0-11, day 1-31). After Howard Hinnant's civil_from_days.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m - 1, d)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn ymd(t: f64) -> (i64, u32, u32) {
    civil_from_days((t / MS_PER_DAY).floor() as i64)
}

fn hms(t: f64) -> (u32, u32, u32, u32) {
    let r = t.rem_euclid(MS_PER_DAY) as u64;
    ((r / 3_600_000) as u32, (r / 60_000 % 60) as u32, (r / 1000 % 60) as u32, (r % 1000) as u32)
}

fn weekday(t: f64) -> u32 {
    (((t / MS_PER_DAY).floor() as i64 + 4).rem_euclid(7)) as u32
}

fn make_time(h: f64, m: f64, s: f64, ms: f64) -> f64 {
    if !(h.is_finite() && m.is_finite() && s.is_finite() && ms.is_finite()) {
        return f64::NAN;
    }
    h.trunc() * 3_600_000.0 + m.trunc() * 60_000.0 + s.trunc() * 1000.0 + ms.trunc()
}

fn make_day(year: f64, month: f64, date: f64) -> f64 {
    if !(year.is_finite() && month.is_finite() && date.is_finite()) {
        return f64::NAN;
    }
    let (y, m, dt) = (year.trunc(), month.trunc(), date.trunc());
    let ym = y + (m / 12.0).floor();
    if ym.abs() > 400_000.0 {
        return f64::NAN;
    }
    let mn = m.rem_euclid(12.0) as u32;
    days_from_civil(ym as i64, mn + 1, 1) as f64 + dt - 1.0
}

fn make_date(day: f64, time: f64) -> f64 {
    if !(day.is_finite() && time.is_finite()) {
        return f64::NAN;
    }
    day * MS_PER_DAY + time
}

fn time_clip(t: f64) -> f64 {
    if !t.is_finite() || t.abs() > 8.64e15 {
        return f64::NAN;
    }
    t.trunc() + 0.0
}

/// Local time for a time value: the same instant as its clock shows here.
fn local(t: f64) -> f64 {
    t + crate::timezone::local_offset(t).0
}

/// The time value of a local time (ECMA-262 21.4.1.26 UTC(t)): a time the
/// clocks skip is read with the offset from before the change.
fn utc_of_local(l: f64) -> f64 {
    if !l.is_finite() {
        return l;
    }
    let guess = l - crate::timezone::local_offset(l).0;
    l - crate::timezone::local_offset(guess).0
}

fn current_time() -> f64 {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_millis() as f64,
        Err(_) => 0.0,
    }
}

fn this_time(rt: &mut Runtime, this: &Value) -> Result<f64, Value> {
    match this {
        Value::Object(o) => match &rt.heap.get(*o).kind {
            Kind::Date(t) => Ok(*t),
            _ => Err(rt.type_error("this is not a Date object.")),
        },
        _ => Err(rt.type_error("this is not a Date object.")),
    }
}

fn set_this_time(rt: &mut Runtime, this: &Value, t: f64) {
    if let Value::Object(o) = this {
        if let Kind::Date(slot) = &mut rt.heap.get_mut(*o).kind {
            *slot = t;
        }
    }
}

// ---- parsing ----

fn parse_iso(s: &str) -> Option<f64> {
    let b = s.as_bytes();
    let mut i = 0;
    let num = |i: &mut usize, n: usize| -> Option<f64> {
        if *i + n > b.len() {
            return None;
        }
        let mut v = 0.0;
        for k in 0..n {
            let c = b[*i + k];
            if !c.is_ascii_digit() {
                return None;
            }
            v = v * 10.0 + (c - b'0') as f64;
        }
        *i += n;
        Some(v)
    };
    let mut sign = 1.0;
    let year = if b.first() == Some(&b'+') || b.first() == Some(&b'-') {
        if b[0] == b'-' {
            sign = -1.0;
        }
        i = 1;
        let y = num(&mut i, 6)?;
        if sign < 0.0 && y == 0.0 {
            return None;
        }
        sign * y
    } else {
        num(&mut i, 4)?
    };
    let mut month = 1.0;
    let mut day = 1.0;
    if b.get(i) == Some(&b'-') {
        i += 1;
        month = num(&mut i, 2)?;
        if b.get(i) == Some(&b'-') {
            i += 1;
            day = num(&mut i, 2)?;
        }
    }
    let (mut h, mut mi, mut sec, mut ms) = (0.0, 0.0, 0.0, 0.0);
    let mut offset = 0.0;
    // A date with a time and no offset is local time; a date alone is UTC.
    let mut is_local = false;
    if b.get(i) == Some(&b'T') || (b.get(i) == Some(&b' ') && b.get(i + 1).map(|c| c.is_ascii_digit()).unwrap_or(false)) {
        i += 1;
        h = num(&mut i, 2)?;
        if b.get(i) != Some(&b':') {
            return None;
        }
        i += 1;
        mi = num(&mut i, 2)?;
        if b.get(i) == Some(&b':') {
            i += 1;
            sec = num(&mut i, 2)?;
            if b.get(i) == Some(&b'.') || b.get(i) == Some(&b',') {
                i += 1;
                let start = i;
                let mut scale = 100.0;
                while i < b.len() && b[i].is_ascii_digit() {
                    ms += (b[i] - b'0') as f64 * scale;
                    scale /= 10.0;
                    i += 1;
                }
                if i == start {
                    return None;
                }
                ms = ms.trunc();
            }
        }
        match b.get(i) {
            Some(b'Z') => i += 1,
            Some(b'+') | Some(b'-') => {
                let neg = b[i] == b'-';
                i += 1;
                let oh = num(&mut i, 2)?;
                if b.get(i) == Some(&b':') {
                    i += 1;
                }
                let om = num(&mut i, 2)?;
                offset = (oh * 60.0 + om) * 60_000.0 * if neg { -1.0 } else { 1.0 };
            }
            _ => is_local = true,
        }
    }
    if i != b.len() {
        return None;
    }
    if !(1.0..=12.0).contains(&month) || !(1.0..=31.0).contains(&day) || h > 24.0 || mi > 59.0 || sec > 59.0 {
        return None;
    }
    if h == 24.0 && (mi != 0.0 || sec != 0.0 || ms != 0.0) {
        return None;
    }
    let t = make_date(make_day(year, month - 1.0, day), make_time(h, mi, sec, ms));
    Some(time_clip(if is_local { utc_of_local(t) } else { t - offset }))
}

/// Tolerant parser for the formats produced by toString/toUTCString and common
/// human-written dates ("Mar 1, 2022 10:00", "1 March 2022", "2022/03/01", "3/1/2022 5:00 PM").
fn parse_loose(s: &str) -> Option<f64> {
    let mut year: Option<f64> = None;
    let mut month: Option<f64> = None;
    let mut day: Option<f64> = None;
    let (mut h, mut mi, mut sec, mut ms) = (0.0, 0.0, 0.0, 0.0);
    let mut offset: Option<f64> = None;
    let mut pm: Option<bool> = None;
    let mut nums: Vec<f64> = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    let mut have_time = false;
    while i < b.len() {
        let c = b[i];
        if c == b'(' {
            // Comment such as "(Central European Time)".
            while i < b.len() && b[i] != b')' {
                i += 1;
            }
            i += 1;
        } else if c.is_ascii_digit() {
            let start = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            let n: f64 = s[start..i].parse().ok()?;
            if b.get(i) == Some(&b':') && !have_time {
                // hh:mm[:ss[.sss]]
                have_time = true;
                h = n;
                i += 1;
                let st = i;
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
                mi = s[st..i].parse().ok()?;
                if b.get(i) == Some(&b':') {
                    i += 1;
                    let st = i;
                    while i < b.len() && b[i].is_ascii_digit() {
                        i += 1;
                    }
                    sec = s[st..i].parse().ok()?;
                    if b.get(i) == Some(&b'.') {
                        i += 1;
                        let st = i;
                        while i < b.len() && b[i].is_ascii_digit() {
                            i += 1;
                        }
                        let frac = &s[st..i];
                        let padded = format!("{:0<3}", frac);
                        ms = padded[..3].parse().ok()?;
                    }
                }
            } else if (b.get(i) == Some(&b'/') || b.get(i) == Some(&b'-')) && nums.is_empty() && month.is_none() && b.get(i + 1).map(|c| c.is_ascii_digit()).unwrap_or(false) {
                // a/b/c or a-b-c numeric date.
                let sep = b[i];
                let mut parts = vec![(n, i - start)];
                while b.get(i) == Some(&sep) && parts.len() < 3 {
                    i += 1;
                    let st = i;
                    while i < b.len() && b[i].is_ascii_digit() {
                        i += 1;
                    }
                    if st == i {
                        return None;
                    }
                    parts.push((s[st..i].parse().ok()?, i - st));
                }
                if parts.len() == 3 {
                    if parts[0].1 >= 3 {
                        year = Some(parts[0].0);
                        month = Some(parts[1].0);
                        day = Some(parts[2].0);
                    } else {
                        month = Some(parts[0].0);
                        day = Some(parts[1].0);
                        let y = parts[2].0;
                        year = Some(if parts[2].1 <= 2 { if y < 50.0 { 2000.0 + y } else { 1900.0 + y } } else { y });
                    }
                } else {
                    month = Some(parts[0].0);
                    day = Some(parts[1].0);
                }
            } else {
                nums.push(n);
            }
        } else if c.is_ascii_alphabetic() {
            let start = i;
            while i < b.len() && b[i].is_ascii_alphabetic() {
                i += 1;
            }
            let w = s[start..i].to_ascii_lowercase();
            if w == "am" || w == "pm" {
                pm = Some(w == "pm");
            } else if w == "z" || w == "utc" || w == "gmt" || w == "ut" {
                offset = Some(offset.unwrap_or(0.0));
            } else if w == "t" && nums.is_empty() {
            } else if w.len() >= 3 {
                if let Some(m) = MONTHS.iter().position(|m| w.starts_with(&m.to_ascii_lowercase())) {
                    month = Some(m as f64 + 1.0);
                } else if !DAYS.iter().any(|d| w.starts_with(&d.to_ascii_lowercase())) {
                    let tz = match w.as_str() {
                        "est" => Some(-5.0),
                        "edt" => Some(-4.0),
                        "cst" => Some(-6.0),
                        "cdt" => Some(-5.0),
                        "mst" => Some(-7.0),
                        "mdt" => Some(-6.0),
                        "pst" => Some(-8.0),
                        "pdt" => Some(-7.0),
                        _ => None,
                    };
                    match tz {
                        Some(hh) => offset = Some(hh * 3_600_000.0),
                        None => return None,
                    }
                }
            } else {
                return None;
            }
        } else if (c == b'+' || c == b'-') && have_time {
            let neg = c == b'-';
            i += 1;
            let st = i;
            while i < b.len() && (b[i].is_ascii_digit() || b[i] == b':') {
                i += 1;
            }
            let digits: String = s[st..i].chars().filter(|c| c.is_ascii_digit()).collect();
            if digits.is_empty() {
                continue;
            }
            let (oh, om) = if digits.len() <= 2 { (digits.parse::<f64>().ok()?, 0.0) } else { (digits[..digits.len() - 2].parse::<f64>().ok()?, digits[digits.len() - 2..].parse::<f64>().ok()?) };
            offset = Some((oh * 60.0 + om) * 60_000.0 * if neg { -1.0 } else { 1.0 });
        } else {
            i += 1;
        }
    }
    // Remaining bare numbers: day and year around a month name.
    for n in nums {
        if day.is_none() && n >= 1.0 && n <= 31.0 && month.is_some() {
            day = Some(n);
        } else if year.is_none() {
            year = Some(if n < 50.0 { 2000.0 + n } else if n < 100.0 { 1900.0 + n } else { n });
        } else if day.is_none() {
            day = Some(n);
        } else {
            return None;
        }
    }
    let month = month?;
    let year = year.unwrap_or(2001.0);
    let day = day.unwrap_or(1.0);
    if let Some(p) = pm {
        if h > 12.0 {
            return None;
        }
        if p && h < 12.0 {
            h += 12.0;
        } else if !p && h == 12.0 {
            h = 0.0;
        }
    }
    if !(1.0..=12.0).contains(&month) || !(1.0..=31.0).contains(&day) || h > 24.0 || mi > 59.0 || sec > 59.0 {
        return None;
    }
    let t = make_date(make_day(year, month - 1.0, day), make_time(h, mi, sec, ms));
    Some(time_clip(match offset {
        Some(offset) => t - offset,
        None => utc_of_local(t),
    }))
}

fn parse_date(s: &str) -> f64 {
    let t = s.trim();
    if t.starts_with("-000000") {
        return f64::NAN;
    }
    parse_iso(t).or_else(|| parse_loose(t)).unwrap_or(f64::NAN)
}

// ---- constructor and statics ----

fn components(rt: &mut Runtime, args: &[Value]) -> Result<f64, Value> {
    let mut f = [f64::NAN, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0];
    for (i, a) in args.iter().take(7).enumerate() {
        f[i] = rt.to_num(a)?;
    }
    let mut y = f[0];
    if !y.is_nan() {
        let yi = y.trunc();
        if (0.0..=99.0).contains(&yi) {
            y = 1900.0 + yi;
        }
    }
    Ok(make_date(make_day(y, f[1], f[2]), make_time(f[3], f[4], f[5], f[6])))
}

fn date_ctor(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    if rt.new_target.is_undefined() {
        return Ok(Value::str(&fmt_full(current_time())));
    }
    let tv = match args.len() {
        0 => current_time(),
        1 => {
            let v = &args[0];
            let inner = match v {
                Value::Object(o) => match &rt.heap.get(*o).kind {
                    Kind::Date(t) => Some(*t),
                    _ => None,
                },
                _ => None,
            };
            match inner {
                Some(t) => t,
                None => {
                    let p = rt.to_primitive(v, Hint::Default)?;
                    match &p {
                        Value::String(s) => parse_date(&s.to_rust_string()),
                        other => time_clip(rt.to_num(other)?),
                    }
                }
            }
        }
        _ => time_clip(utc_of_local(components(rt, args)?)),
    };
    let proto = rt.proto_for_new(rt.intr.date_proto)?;
    Ok(Value::Object(rt.alloc(Object::new(Some(proto), Kind::Date(tv)))))
}

fn now(_rt: &mut Runtime, _this: &Value, _args: &[Value]) -> R {
    Ok(Value::Number(current_time()))
}

fn parse(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let s = rt.to_js_string(&arg(args, 0))?;
    Ok(Value::Number(parse_date(&s.to_rust_string())))
}

fn utc(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    Ok(Value::Number(time_clip(components(rt, args)?)))
}

// ---- accessors ----

fn get_time(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    Ok(Value::Number(this_time(rt, this)?))
}

fn get_year(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let t = this_time(rt, this)?;
    Ok(Value::Number(if t.is_nan() { t } else { ymd(local(t)).0 as f64 - 1900.0 }))
}

fn get_timezone_offset(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let t = this_time(rt, this)?;
    Ok(Value::Number(if t.is_nan() { t } else { (t - local(t)) / 60_000.0 }))
}

/// Shared implementation of the set* methods. `first`: index of the first
/// field given (0 year, 1 month, 2 date, 3 hours, 4 minutes, 5 seconds, 6 ms).
fn set_fields(rt: &mut Runtime, this: &Value, args: &[Value], first: usize, in_local: bool) -> R {
    let t = this_time(rt, this)?;
    let max = match first {
        0 => 3,
        1 => 2,
        2 => 1,
        3 => 4,
        4 => 3,
        5 => 2,
        _ => 1,
    };
    let mut given = Vec::new();
    for a in args.iter().take(max) {
        given.push(rt.to_num(a)?);
    }
    if given.is_empty() {
        given.push(f64::NAN);
    }
    let base = if t.is_nan() {
        if first != 0 {
            return Ok(Value::Number(f64::NAN));
        }
        0.0
    } else if in_local {
        local(t)
    } else {
        t
    };
    let (y, m, d) = ymd(base);
    let (h, mi, s, ms) = hms(base);
    let mut f = [y as f64, m as f64, d as f64, h as f64, mi as f64, s as f64, ms as f64];
    for (i, v) in given.into_iter().enumerate() {
        f[first + i] = v;
    }
    let nt = make_date(make_day(f[0], f[1], f[2]), make_time(f[3], f[4], f[5], f[6]));
    let nt = time_clip(if in_local { utc_of_local(nt) } else { nt });
    set_this_time(rt, this, nt);
    Ok(Value::Number(nt))
}

fn set_time(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    this_time(rt, this)?;
    let t = time_clip(rt.to_num(&arg(args, 0))?);
    set_this_time(rt, this, t);
    Ok(Value::Number(t))
}

fn set_year(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let y = rt.to_num(&arg(args, 0))?;
    let y = if (0.0..=99.0).contains(&y.trunc()) { 1900.0 + y.trunc() } else { y };
    set_fields(rt, this, &[Value::Number(y)], 0, true)
}

// ---- formatting ----

fn fmt_year(y: i64) -> String {
    if y >= 0 { format!("{:04}", y) } else { format!("-{:04}", -y) }
}

fn fmt_date(t: f64) -> String {
    let t = local(t);
    let (y, m, d) = ymd(t);
    format!("{} {} {:02} {}", DAYS[weekday(t) as usize], MONTHS[m as usize], d, fmt_year(y))
}

fn fmt_time(t: f64) -> String {
    let (offset, abbreviation) = crate::timezone::local_offset(t);
    let (h, mi, s, _) = hms(t + offset);
    let minutes = (offset.abs() / 60_000.0) as i64;
    let zone = if abbreviation == "UTC" { "Coordinated Universal Time" } else { &abbreviation };
    format!("{:02}:{:02}:{:02} GMT{}{:02}{:02} ({})", h, mi, s, if offset < 0.0 { '-' } else { '+' }, minutes / 60, minutes % 60, zone)
}

fn fmt_full(t: f64) -> String {
    format!("{} {}", fmt_date(t), fmt_time(t))
}

fn to_iso_string(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let t = this_time(rt, this)?;
    if t.is_nan() {
        return Err(rt.range_error("Invalid time value"));
    }
    let (y, m, d) = ymd(t);
    let (h, mi, s, ms) = hms(t);
    let ys = if (0..=9999).contains(&y) {
        format!("{:04}", y)
    } else if y < 0 {
        format!("-{:06}", -y)
    } else {
        format!("+{:06}", y)
    };
    Ok(Value::str(&format!("{}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z", ys, m + 1, d, h, mi, s, ms)))
}

fn to_json(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let o = rt.to_object(this)?;
    let tv = rt.to_primitive(&Value::Object(o), Hint::Number)?;
    if let Value::Number(n) = tv {
        if !n.is_finite() {
            return Ok(Value::Null);
        }
    }
    let f = rt.get_str(o, "toISOString")?;
    rt.call_value(&f, &Value::Object(o), &[])
}

fn with_time(rt: &mut Runtime, this: &Value, f: fn(f64) -> String) -> R {
    let t = this_time(rt, this)?;
    if t.is_nan() {
        return Ok(Value::str("Invalid Date"));
    }
    Ok(Value::str(&f(t)))
}

fn to_string(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    with_time(rt, this, fmt_full)
}
fn to_date_string(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    with_time(rt, this, fmt_date)
}
fn to_time_string(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    with_time(rt, this, fmt_time)
}
fn to_utc_string(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    with_time(rt, this, |t| {
        let (y, m, d) = ymd(t);
        let (h, mi, s, _) = hms(t);
        format!("{}, {:02} {} {} {:02}:{:02}:{:02} GMT", DAYS[weekday(t) as usize], d, MONTHS[m as usize], fmt_year(y), h, mi, s)
    })
}

fn locale_date(t: f64) -> String {
    let (y, m, d) = ymd(local(t));
    format!("{}/{}/{}", m + 1, d, y)
}
fn locale_time(t: f64) -> String {
    let (h, mi, s, _) = hms(local(t));
    let h12 = if h % 12 == 0 { 12 } else { h % 12 };
    format!("{}:{:02}:{:02} {}", h12, mi, s, if h < 12 { "AM" } else { "PM" })
}
fn to_locale_string(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    with_time(rt, this, |t| format!("{}, {}", locale_date(t), locale_time(t)))
}
fn to_locale_date_string(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    with_time(rt, this, locale_date)
}
fn to_locale_time_string(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    with_time(rt, this, locale_time)
}

fn to_primitive(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let o = match this {
        Value::Object(o) => *o,
        _ => return Err(rt.type_error("Date.prototype[Symbol.toPrimitive] called on non-object")),
    };
    let hint = match arg(args, 0) {
        Value::String(s) => s.to_rust_string(),
        _ => return Err(rt.type_error("Invalid hint")),
    };
    let order = match hint.as_str() {
        "string" | "default" => ["toString", "valueOf"],
        "number" => ["valueOf", "toString"],
        _ => return Err(rt.type_error("Invalid hint")),
    };
    for name in order {
        let m = rt.get_str(o, name)?;
        if rt.is_callable(&m) {
            let r = rt.call_value(&m, this, &[])?;
            if !r.is_object() {
                return Ok(r);
            }
        }
    }
    Err(rt.type_error("Cannot convert object to primitive value"))
}
