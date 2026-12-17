//! Math (ECMA-262 §21.3).

use super::R;
use crate::heap::*;
use crate::interp::{Runtime, js_pow};
use crate::numconv;
use crate::value::Value;

pub(crate) fn init(rt: &mut Runtime) {
    let op = rt.intr.object_proto;
    let m = rt.heap.alloc(Object::new(Some(op), Kind::Ordinary));
    rt.heap.get_mut(m).props.init_dict(48);
    rt.def_global("Math", Value::Object(m));
    rt.def_tag(m, "Math");
    for (name, v) in [
        ("E", std::f64::consts::E),
        ("LN10", std::f64::consts::LN_10),
        ("LN2", std::f64::consts::LN_2),
        ("LOG10E", std::f64::consts::LOG10_E),
        ("LOG2E", std::f64::consts::LOG2_E),
        ("PI", std::f64::consts::PI),
        ("SQRT1_2", std::f64::consts::FRAC_1_SQRT_2),
        ("SQRT2", std::f64::consts::SQRT_2),
    ] {
        rt.def_val(m, name, Value::Number(v), 0);
    }
    macro_rules! unary {
        ($($name:expr => $f:expr),* $(,)?) => {
            $({
                fn native(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
                    let x = match args.first() {
                        Some(Value::Number(n)) => *n,
                        Some(v) => rt.to_num(v)?,
                        None => f64::NAN,
                    };
                    let f: fn(f64) -> f64 = $f;
                    Ok(Value::Number(f(x)))
                }
                rt.def_fn(m, $name, 1, native);
            })*
        };
    }
    unary! {
        "abs" => f64::abs, "acos" => f64::acos, "acosh" => f64::acosh, "asin" => f64::asin, "asinh" => asinh,
        "atan" => f64::atan, "atanh" => f64::atanh, "cbrt" => f64::cbrt, "ceil" => f64::ceil,
        "clz32" => |x| numconv::to_uint32(x).leading_zeros() as f64, "cos" => f64::cos, "cosh" => f64::cosh,
        "exp" => f64::exp, "expm1" => f64::exp_m1, "floor" => f64::floor, "fround" => |x| x as f32 as f64,
        "f16round" => |x| numconv::f16_to_f64(numconv::f64_to_f16(x)),
        "log" => f64::ln, "log1p" => f64::ln_1p, "log10" => f64::log10, "log2" => f64::log2,
        "round" => round, "sign" => sign, "sin" => f64::sin, "sinh" => f64::sinh, "sqrt" => f64::sqrt,
        "tan" => f64::tan, "tanh" => f64::tanh, "trunc" => f64::trunc,
    }
    rt.def_fn(m, "atan2", 2, atan2);
    rt.def_fn(m, "hypot", 2, hypot);
    rt.def_fn(m, "imul", 2, imul);
    rt.def_fn(m, "max", 2, max);
    rt.def_fn(m, "min", 2, min);
    rt.def_fn(m, "pow", 2, pow);
    rt.def_fn(m, "random", 0, random);
    rt.def_fn(m, "sumPrecise", 1, sum_precise);
}

/// Math.sumPrecise (ES2026): the exactly rounded sum of an iterable of Numbers.
fn sum_precise(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let items = crate::ops::arg(args, 0);
    if items.is_nullish() {
        return Err(rt.type_error("Math.sumPrecise requires an iterable"));
    }
    let rec = rt.get_iterator(&items)?;
    let mut acc = ExactSum::new();
    // The spec's states: -0 (no finite non-zero value yet), finite, +inf, -inf, NaN.
    let (mut pinf, mut ninf, mut nan, mut finite) = (false, false, false, false);
    while let Some(v) = rt.iter_step(rec)? {
        let x = match v {
            Value::Number(x) => x,
            _ => {
                let e = rt.type_error("Math.sumPrecise: value is not a Number");
                let _ = rt.iter_close(rec);
                return Err(e);
            }
        };
        if x.is_nan() {
            nan = true;
        } else if x == f64::INFINITY {
            pinf = true;
        } else if x == f64::NEG_INFINITY {
            ninf = true;
        } else if !(x == 0.0 && x.is_sign_negative()) {
            finite = true;
            acc.add(x);
        }
    }
    let r = if nan || (pinf && ninf) {
        f64::NAN
    } else if pinf {
        f64::INFINITY
    } else if ninf {
        f64::NEG_INFINITY
    } else if !finite {
        -0.0
    } else {
        acc.to_f64()
    };
    Ok(Value::Number(r))
}

const SUM_LIMBS: usize = 36;

/// A two's-complement fixed-point accumulator wide enough to hold any sum of
/// up to 2^53 finite doubles exactly (bit 0 has weight 2^-1074).
struct ExactSum {
    limbs: [u64; SUM_LIMBS],
}

fn negate(v: &mut [u64; SUM_LIMBS]) {
    let mut carry = 1u64;
    for w in v.iter_mut() {
        let (s, c) = (!*w).overflowing_add(carry);
        *w = s;
        carry = c as u64;
    }
}

impl ExactSum {
    fn new() -> Self {
        ExactSum { limbs: [0; SUM_LIMBS] }
    }

    fn add(&mut self, x: f64) {
        let bits = x.to_bits();
        let exp = ((bits >> 52) & 0x7ff) as usize;
        let frac = bits & ((1u64 << 52) - 1);
        let (mant, shift) = if exp == 0 { (frac, 0) } else { (frac | (1u64 << 52), exp - 1) };
        if mant == 0 {
            return;
        }
        let mut v = [0u64; SUM_LIMBS];
        let (li, bi) = (shift / 64, shift % 64);
        v[li] = mant << bi;
        if bi > 0 {
            v[li + 1] = mant >> (64 - bi);
        }
        if x < 0.0 {
            negate(&mut v);
        }
        let mut carry = 0u64;
        for (a, b) in self.limbs.iter_mut().zip(v.iter()) {
            let (s1, c1) = a.overflowing_add(*b);
            let (s2, c2) = s1.overflowing_add(carry);
            *a = s2;
            carry = (c1 as u64) + (c2 as u64);
        }
    }

    /// Rounds the exact value to the nearest double, ties to even.
    fn to_f64(&self) -> f64 {
        let mut m = self.limbs;
        let neg = m[SUM_LIMBS - 1] >> 63 == 1;
        if neg {
            negate(&mut m);
        }
        let bit = |i: usize| (m[i / 64] >> (i % 64)) & 1;
        let top = match (0..SUM_LIMBS * 64).rev().find(|&i| bit(i) == 1) {
            Some(t) => t,
            None => return 0.0,
        };
        // Keep 53 significant bits, never below bit 0 (subnormals are exact).
        let lsb = top.saturating_sub(52);
        let mut mant: u64 = 0;
        for i in (lsb..=top).rev() {
            mant = (mant << 1) | bit(i);
        }
        if lsb > 0 {
            let half = bit(lsb - 1) == 1;
            let sticky = (0..lsb - 1).any(|i| bit(i) == 1);
            if half && (sticky || mant & 1 == 1) {
                mant += 1;
            }
        }
        // mant * 2^e, scaled in two exact steps (overflow gives Infinity).
        let e = lsb as i32 - 1074;
        let r = if e > 0 {
            (mant as f64) * 2f64.powi(e.min(1023)) * 2f64.powi((e - 1023).max(0))
        } else {
            (mant as f64) * 2f64.powi(e.max(-1022)) * 2f64.powi((e + 1022).min(0))
        };
        if neg { -r } else { r }
    }
}

fn asinh(x: f64) -> f64 {
    if x == 0.0 { x } else { x.asinh() }
}

fn round(x: f64) -> f64 {
    if !x.is_finite() || x.fract() == 0.0 {
        return x;
    }
    // Ties go towards +Infinity; the sign of zero is preserved.
    let f = x.floor();
    let r = if x - f >= 0.5 { f + 1.0 } else { f };
    if r == 0.0 && x < 0.0 { -0.0 } else { r }
}

fn sign(x: f64) -> f64 {
    if x.is_nan() || x == 0.0 { x } else if x > 0.0 { 1.0 } else { -1.0 }
}

fn nums(rt: &mut Runtime, args: &[Value]) -> Result<Vec<f64>, Value> {
    let mut out = Vec::with_capacity(args.len());
    for a in args {
        out.push(match a {
            Value::Number(n) => *n,
            v => rt.to_num(v)?,
        });
    }
    Ok(out)
}

fn atan2(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let y = rt.to_num(&crate::ops::arg(args, 0))?;
    let x = rt.to_num(&crate::ops::arg(args, 1))?;
    Ok(Value::Number(y.atan2(x)))
}

fn hypot(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let v = nums(rt, args)?;
    if v.iter().any(|x| x.is_infinite()) {
        return Ok(Value::Number(f64::INFINITY));
    }
    if v.iter().any(|x| x.is_nan()) {
        return Ok(Value::Number(f64::NAN));
    }
    let max = v.iter().fold(0.0f64, |m, x| m.max(x.abs()));
    if max == 0.0 {
        return Ok(Value::Number(0.0));
    }
    let sum: f64 = v.iter().map(|x| (x / max) * (x / max)).sum();
    Ok(Value::Number(sum.sqrt() * max))
}

fn imul(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let a = rt.to_int32(&crate::ops::arg(args, 0))?;
    let b = rt.to_int32(&crate::ops::arg(args, 1))?;
    Ok(Value::Number(a.wrapping_mul(b) as f64))
}

fn max(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let v = nums(rt, args)?;
    let mut m = f64::NEG_INFINITY;
    for x in v {
        if x.is_nan() {
            return Ok(Value::Number(f64::NAN));
        }
        if x > m || (x == 0.0 && m == 0.0 && !x.is_sign_negative()) {
            m = x;
        }
    }
    Ok(Value::Number(m))
}

fn min(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let v = nums(rt, args)?;
    let mut m = f64::INFINITY;
    for x in v {
        if x.is_nan() {
            return Ok(Value::Number(f64::NAN));
        }
        if x < m || (x == 0.0 && m == 0.0 && x.is_sign_negative()) {
            m = x;
        }
    }
    Ok(Value::Number(m))
}

fn pow(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let a = rt.to_num(&crate::ops::arg(args, 0))?;
    let b = rt.to_num(&crate::ops::arg(args, 1))?;
    Ok(Value::Number(js_pow(a, b)))
}

fn random(rt: &mut Runtime, _this: &Value, _args: &[Value]) -> R {
    // xorshift64*
    let mut x = rt.rng;
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    rt.rng = x;
    let r = x.wrapping_mul(0x2545F4914F6CDD1D);
    Ok(Value::Number((r >> 11) as f64 / (1u64 << 53) as f64))
}
