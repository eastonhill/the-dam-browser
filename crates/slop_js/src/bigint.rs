//! Arbitrary-precision integers for the BigInt type (ECMA-262 §6.1.6.2):
//! sign and magnitude, with 32-bit limbs stored least significant first.
//! Bitwise operators work on the infinite two's complement representation.

use std::cmp::Ordering;

/// Results larger than this many bits throw a RangeError.
pub const MAX_BITS: u64 = 1 << 24;

#[derive(Clone, Debug, PartialEq, Eq, Hash, Default)]
pub struct BigInt {
    /// Negative sign; never set for zero.
    pub neg: bool,
    /// Magnitude, least significant limb first, without leading zero limbs.
    pub mag: Vec<u32>,
}

// ---- magnitude helpers ----

fn trim(v: &mut Vec<u32>) {
    while v.last() == Some(&0) {
        v.pop();
    }
}

fn mag_cmp(a: &[u32], b: &[u32]) -> Ordering {
    if a.len() != b.len() {
        return a.len().cmp(&b.len());
    }
    for i in (0..a.len()).rev() {
        if a[i] != b[i] {
            return a[i].cmp(&b[i]);
        }
    }
    Ordering::Equal
}

fn mag_add(a: &[u32], b: &[u32]) -> Vec<u32> {
    let (a, b) = if a.len() >= b.len() { (a, b) } else { (b, a) };
    let mut out = Vec::with_capacity(a.len() + 1);
    let mut carry = 0u64;
    for i in 0..a.len() {
        let s = a[i] as u64 + *b.get(i).unwrap_or(&0) as u64 + carry;
        out.push(s as u32);
        carry = s >> 32;
    }
    if carry != 0 {
        out.push(carry as u32);
    }
    out
}

/// a - b where |a| >= |b|.
fn mag_sub(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(a.len());
    let mut borrow = 0i64;
    for i in 0..a.len() {
        let mut d = a[i] as i64 - *b.get(i).unwrap_or(&0) as i64 - borrow;
        if d < 0 {
            d += 1 << 32;
            borrow = 1;
        } else {
            borrow = 0;
        }
        out.push(d as u32);
    }
    trim(&mut out);
    out
}

fn mag_mul(a: &[u32], b: &[u32]) -> Vec<u32> {
    if a.is_empty() || b.is_empty() {
        return Vec::new();
    }
    let mut out = vec![0u32; a.len() + b.len()];
    for (i, &x) in a.iter().enumerate() {
        let mut carry = 0u64;
        for (j, &y) in b.iter().enumerate() {
            let t = x as u64 * y as u64 + out[i + j] as u64 + carry;
            out[i + j] = t as u32;
            carry = t >> 32;
        }
        let mut k = i + b.len();
        while carry != 0 {
            let t = out[k] as u64 + carry;
            out[k] = t as u32;
            carry = t >> 32;
            k += 1;
        }
    }
    trim(&mut out);
    out
}

/// Divides in place by a small divisor, returning the remainder.
fn mag_divrem_small(a: &mut Vec<u32>, d: u32) -> u32 {
    let mut rem = 0u64;
    for i in (0..a.len()).rev() {
        let cur = (rem << 32) | a[i] as u64;
        a[i] = (cur / d as u64) as u32;
        rem = cur % d as u64;
    }
    trim(a);
    rem as u32
}

fn mag_shl(a: &[u32], n: u64) -> Vec<u32> {
    if a.is_empty() {
        return Vec::new();
    }
    let limbs = (n / 32) as usize;
    let bits = (n % 32) as u32;
    let mut out = vec![0u32; limbs];
    if bits == 0 {
        out.extend_from_slice(a);
    } else {
        let mut carry = 0u32;
        for &x in a {
            out.push((x << bits) | carry);
            carry = x >> (32 - bits);
        }
        if carry != 0 {
            out.push(carry);
        }
    }
    out
}

/// Logical right shift of a magnitude (truncating).
fn mag_shr(a: &[u32], n: u64) -> Vec<u32> {
    let limbs = (n / 32) as usize;
    if limbs >= a.len() {
        return Vec::new();
    }
    let bits = (n % 32) as u32;
    let src = &a[limbs..];
    let mut out = Vec::with_capacity(src.len());
    for i in 0..src.len() {
        let lo = src[i] >> bits;
        let hi = if bits == 0 { 0 } else { src.get(i + 1).map(|&h| h << (32 - bits)).unwrap_or(0) };
        out.push(lo | hi);
    }
    trim(&mut out);
    out
}

/// Knuth's algorithm D: (quotient, remainder) of magnitudes, b non-empty.
fn mag_divrem(a: &[u32], b: &[u32]) -> (Vec<u32>, Vec<u32>) {
    if mag_cmp(a, b) == Ordering::Less {
        return (Vec::new(), a.to_vec());
    }
    if b.len() == 1 {
        let mut q = a.to_vec();
        let r = mag_divrem_small(&mut q, b[0]);
        let mut rv = vec![r];
        trim(&mut rv);
        return (q, rv);
    }
    let s = b[b.len() - 1].leading_zeros() as u64;
    let v = mag_shl(b, s);
    let mut u = mag_shl(a, s);
    if u.len() == a.len() {
        u.push(0);
    }
    let n = v.len();
    let m = u.len() - n;
    let mut q = vec![0u32; m];
    let vt = v[n - 1] as u64;
    let vt2 = v[n - 2] as u64;
    for j in (0..m).rev() {
        let num = ((u[j + n] as u64) << 32) | u[j + n - 1] as u64;
        let mut qhat = num / vt;
        let mut rhat = num % vt;
        while qhat >= 1 << 32 || qhat * vt2 > ((rhat << 32) | u[j + n - 2] as u64) {
            qhat -= 1;
            rhat += vt;
            if rhat >= 1 << 32 {
                break;
            }
        }
        // u[j..j+n+1] -= qhat * v
        let mut borrow = 0i64;
        let mut carry = 0u64;
        for i in 0..n {
            let p = qhat * v[i] as u64 + carry;
            carry = p >> 32;
            let t = u[i + j] as i64 - borrow - (p & 0xffff_ffff) as i64;
            u[i + j] = t as u32;
            borrow = if t < 0 { 1 } else { 0 };
        }
        let t = u[j + n] as i64 - borrow - carry as i64;
        u[j + n] = t as u32;
        if t < 0 {
            // Added back: qhat was one too large.
            qhat -= 1;
            let mut c = 0u64;
            for i in 0..n {
                let s = u[i + j] as u64 + v[i] as u64 + c;
                u[i + j] = s as u32;
                c = s >> 32;
            }
            u[j + n] = u[j + n].wrapping_add(c as u32);
        }
        q[j] = qhat as u32;
    }
    trim(&mut q);
    u.truncate(n);
    trim(&mut u);
    let r = mag_shr(&u, s);
    (q, r)
}

fn bit_len(a: &[u32]) -> u64 {
    match a.last() {
        None => 0,
        Some(&top) => (a.len() as u64 - 1) * 32 + (32 - top.leading_zeros() as u64),
    }
}

impl BigInt {
    pub fn zero() -> BigInt {
        BigInt::default()
    }
    fn make(neg: bool, mut mag: Vec<u32>) -> BigInt {
        trim(&mut mag);
        let neg = neg && !mag.is_empty();
        BigInt { neg, mag }
    }
    pub fn from_u64(n: u64) -> BigInt {
        BigInt::make(false, vec![n as u32, (n >> 32) as u32])
    }
    pub fn from_i64(n: i64) -> BigInt {
        let mut b = BigInt::from_u64(n.unsigned_abs());
        b.neg = n < 0;
        b
    }
    pub fn is_zero(&self) -> bool {
        self.mag.is_empty()
    }
    pub fn bit_len(&self) -> u64 {
        bit_len(&self.mag)
    }

    /// NumberToBigInt for an integral finite number.
    pub fn from_f64(f: f64) -> Option<BigInt> {
        if !f.is_finite() || f.fract() != 0.0 {
            return None;
        }
        if f == 0.0 {
            return Some(BigInt::zero());
        }
        let bits = f.to_bits();
        let exp = ((bits >> 52) & 0x7ff) as i64;
        let mant = if exp == 0 { (bits & ((1 << 52) - 1)) << 1 } else { (bits & ((1 << 52) - 1)) | (1 << 52) };
        let shift = exp - 1075;
        let m = BigInt::from_u64(mant);
        let mag = if shift >= 0 { mag_shl(&m.mag, shift as u64) } else { mag_shr(&m.mag, (-shift) as u64) };
        Some(BigInt::make(f < 0.0, mag))
    }

    /// The Number nearest to this value (ties to even).
    pub fn to_f64(&self) -> f64 {
        let bl = self.bit_len();
        let mag = if bl <= 64 {
            let lo = *self.mag.first().unwrap_or(&0) as u64;
            let hi = *self.mag.get(1).unwrap_or(&0) as u64;
            ((hi << 32) | lo) as f64
        } else {
            let shift = bl - 64;
            let top = mag_shr(&self.mag, shift);
            let mut m = top[0] as u64 | ((*top.get(1).unwrap_or(&0) as u64) << 32);
            // Sticky bit: anything below the 64 kept bits.
            let below = mag_shl(&top, shift);
            if mag_cmp(&below, &self.mag) != Ordering::Equal {
                m |= 1;
            }
            if shift > 2000 {
                f64::INFINITY
            } else {
                (m as f64) * 2f64.powi(shift as i32)
            }
        };
        if self.neg { -mag } else { mag }
    }

    /// Parses digits (no sign, no prefix, no separators) in `radix`.
    pub fn parse_digits(s: &str, radix: u32) -> Option<BigInt> {
        if s.is_empty() {
            return None;
        }
        let mut mag: Vec<u32> = Vec::new();
        for c in s.chars() {
            let d = c.to_digit(radix)?;
            // mag = mag * radix + d
            let mut carry = d as u64;
            for limb in mag.iter_mut() {
                let t = *limb as u64 * radix as u64 + carry;
                *limb = t as u32;
                carry = t >> 32;
            }
            if carry != 0 {
                mag.push(carry as u32);
            }
        }
        Some(BigInt::make(false, mag))
    }

    /// StringToBigInt (§7.1.14): whitespace-trimmed decimal with an optional
    /// sign, or a 0x/0o/0b literal; the empty string is 0n.
    pub fn parse_str(s: &str) -> Option<BigInt> {
        let t = s.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
        if t.is_empty() {
            return Some(BigInt::zero());
        }
        let b = t.as_bytes();
        if b.len() > 2 && b[0] == b'0' {
            let radix = match b[1] {
                b'x' | b'X' => 16,
                b'o' | b'O' => 8,
                b'b' | b'B' => 2,
                _ => 0,
            };
            if radix != 0 {
                return BigInt::parse_digits(&t[2..], radix);
            }
        }
        let (neg, digits) = match b[0] {
            b'-' => (true, &t[1..]),
            b'+' => (false, &t[1..]),
            _ => (false, t),
        };
        if !digits.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let v = BigInt::parse_digits(digits, 10)?;
        Some(BigInt::make(neg, v.mag))
    }

    pub fn to_string_radix(&self, radix: u32) -> String {
        if self.is_zero() {
            return "0".into();
        }
        // Peel off as many digits per division as fit in a limb.
        let mut chunk = radix;
        let mut per = 1;
        while (chunk as u64) * (radix as u64) <= u32::MAX as u64 {
            chunk *= radix;
            per += 1;
        }
        let mut mag = self.mag.clone();
        let mut digits: Vec<u8> = Vec::new();
        while !mag.is_empty() {
            let mut r = mag_divrem_small(&mut mag, chunk);
            for _ in 0..per {
                if mag.is_empty() && r == 0 {
                    break;
                }
                digits.push(std::char::from_digit(r % radix, radix).unwrap_or('0') as u8);
                r /= radix;
            }
        }
        if self.neg {
            digits.push(b'-');
        }
        digits.reverse();
        String::from_utf8(digits).unwrap_or_default()
    }

    pub fn neg(&self) -> BigInt {
        BigInt::make(!self.neg, self.mag.clone())
    }

    pub fn add(&self, o: &BigInt) -> BigInt {
        if self.neg == o.neg {
            return BigInt::make(self.neg, mag_add(&self.mag, &o.mag));
        }
        match mag_cmp(&self.mag, &o.mag) {
            Ordering::Equal => BigInt::zero(),
            Ordering::Greater => BigInt::make(self.neg, mag_sub(&self.mag, &o.mag)),
            Ordering::Less => BigInt::make(o.neg, mag_sub(&o.mag, &self.mag)),
        }
    }
    pub fn sub(&self, o: &BigInt) -> BigInt {
        self.add(&o.neg())
    }
    pub fn mul(&self, o: &BigInt) -> BigInt {
        BigInt::make(self.neg != o.neg, mag_mul(&self.mag, &o.mag))
    }
    /// Truncating division and remainder (remainder takes the dividend's sign);
    /// `None` for division by zero.
    pub fn divrem(&self, o: &BigInt) -> Option<(BigInt, BigInt)> {
        if o.is_zero() {
            return None;
        }
        let (q, r) = mag_divrem(&self.mag, &o.mag);
        Some((BigInt::make(self.neg != o.neg, q), BigInt::make(self.neg, r)))
    }
    /// Exponentiation; `None` if the result would be too large.
    pub fn pow(&self, mut e: u64) -> Option<BigInt> {
        if e == 0 {
            return Some(BigInt::from_u64(1));
        }
        if self.is_zero() || self.mag == [1] {
            let neg = self.neg && e % 2 == 1;
            return Some(BigInt::make(neg, self.mag.clone()));
        }
        if self.bit_len().saturating_sub(1).saturating_mul(e) > MAX_BITS {
            return None;
        }
        let mut base = self.clone();
        let mut acc = BigInt::from_u64(1);
        loop {
            if e & 1 == 1 {
                acc = acc.mul(&base);
            }
            e >>= 1;
            if e == 0 {
                break;
            }
            base = base.mul(&base);
        }
        Some(acc)
    }
    /// `self * 2^n` (n may be negative: arithmetic shift right, rounding
    /// toward negative infinity); `None` if too large.
    pub fn shl(&self, n: i64) -> Option<BigInt> {
        if self.is_zero() {
            return Some(BigInt::zero());
        }
        if n >= 0 {
            if self.bit_len() + n as u64 > MAX_BITS {
                return None;
            }
            return Some(BigInt::make(self.neg, mag_shl(&self.mag, n as u64)));
        }
        let k = n.unsigned_abs();
        if !self.neg {
            return Some(BigInt::make(false, mag_shr(&self.mag, k)));
        }
        // floor(-m / 2^k) = -((m - 1) >> k) - 1
        let m1 = mag_sub(&self.mag, &[1]);
        let q = mag_shr(&m1, k);
        Some(BigInt::make(true, mag_add(&q, &[1])))
    }

    /// Two's complement limbs, sign-extended to `n` limbs.
    fn twos(&self, n: usize) -> Vec<u32> {
        let mut v = self.mag.clone();
        v.resize(n, 0);
        if self.neg {
            // -m = !(m - 1)
            let m1 = mag_sub(&self.mag, &[1]);
            v = m1;
            v.resize(n, 0);
            for x in v.iter_mut() {
                *x = !*x;
            }
        }
        v
    }
    fn from_twos(mut v: Vec<u32>) -> BigInt {
        let neg = v.last().map(|&t| t & 0x8000_0000 != 0).unwrap_or(false);
        if neg {
            for x in v.iter_mut() {
                *x = !*x;
            }
            trim(&mut v);
            BigInt::make(true, mag_add(&v, &[1]))
        } else {
            BigInt::make(false, v)
        }
    }
    pub fn bitop(&self, o: &BigInt, op: fn(u32, u32) -> u32) -> BigInt {
        let n = self.mag.len().max(o.mag.len()) + 1;
        let a = self.twos(n);
        let b = o.twos(n);
        BigInt::from_twos(a.iter().zip(&b).map(|(&x, &y)| op(x, y)).collect())
    }
    pub fn not(&self) -> BigInt {
        // ~x = -x - 1
        self.neg().sub(&BigInt::from_u64(1))
    }

    /// BigInt.asUintN: this modulo 2^bits.
    pub fn as_uint_n(&self, bits: u64) -> BigInt {
        if bits == 0 {
            return BigInt::zero();
        }
        if !self.neg && self.bit_len() <= bits {
            return self.clone();
        }
        let n = (bits as usize).div_ceil(32);
        let mut v = self.twos(n.max(self.mag.len() + 1));
        v.truncate(n);
        let extra = n as u64 * 32 - bits;
        if extra > 0 {
            if let Some(top) = v.last_mut() {
                *top &= u32::MAX >> extra;
            }
        }
        BigInt::make(false, v)
    }
    /// BigInt.asIntN: this wrapped into [-2^(bits-1), 2^(bits-1)).
    pub fn as_int_n(&self, bits: u64) -> BigInt {
        if bits == 0 {
            return BigInt::zero();
        }
        let u = self.as_uint_n(bits);
        if u.bit_len() == bits {
            // Top bit set: subtract 2^bits.
            let p = BigInt::make(false, mag_shl(&[1], bits));
            u.sub(&p)
        } else {
            u
        }
    }

    /// The low 64 bits in two's complement (for BigInt64Array etc.).
    pub fn to_u64_wrapping(&self) -> u64 {
        let v = self.twos(self.mag.len().max(2) + 1);
        v[0] as u64 | ((v[1] as u64) << 32)
    }

    pub fn cmp_big(&self, o: &BigInt) -> Ordering {
        match (self.neg, o.neg) {
            (false, true) => Ordering::Greater,
            (true, false) => Ordering::Less,
            (false, false) => mag_cmp(&self.mag, &o.mag),
            (true, true) => mag_cmp(&o.mag, &self.mag),
        }
    }

    /// Compares with a Number; `None` for NaN.
    pub fn cmp_f64(&self, f: f64) -> Option<Ordering> {
        if f.is_nan() {
            return None;
        }
        if f == f64::INFINITY {
            return Some(Ordering::Less);
        }
        if f == f64::NEG_INFINITY {
            return Some(Ordering::Greater);
        }
        let fl = f.floor();
        let b = BigInt::from_f64(fl)?;
        match self.cmp_big(&b) {
            Ordering::Equal if fl < f => Some(Ordering::Less),
            o => Some(o),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(s: &str) -> BigInt {
        BigInt::parse_str(s).unwrap()
    }

    #[test]
    fn arithmetic() {
        assert_eq!(b("18446744073709551616").to_string_radix(10), "18446744073709551616");
        assert_eq!(b("123456789012345678901234567890").mul(&b("-987654321")).to_string_radix(10), "-121932631124828532112482853211126352690");
        let (q, r) = b("121932631124828532111263526900955129811").divrem(&b("987654321987654321")).unwrap();
        assert_eq!((q.to_string_radix(10), r.to_string_radix(10)), ("123456788888888890011".into(), "109738261697242280".into()));
        let (q, r) = b("-7").divrem(&b("2")).unwrap();
        assert_eq!((q.to_string_radix(10), r.to_string_radix(10)), ("-3".into(), "-1".into()));
        assert_eq!(b("2").pow(100).unwrap().to_string_radix(16), "10000000000000000000000000");
        assert_eq!(b("-8").shl(-1).unwrap().to_string_radix(10), "-4");
        assert_eq!(b("-9").shl(-1).unwrap().to_string_radix(10), "-5");
        assert_eq!(b("-5").bitop(&b("3"), |x, y| x ^ y).to_string_radix(10), "-8");
        assert_eq!(b("-1").as_uint_n(64).to_string_radix(10), "18446744073709551615");
        assert_eq!(b("255").as_int_n(8).to_string_radix(10), "-1");
        assert_eq!(b("128").as_int_n(8).to_string_radix(10), "-128");
        assert_eq!(b("9007199254740993").to_f64(), 9007199254740992.0);
        assert_eq!(b("9007199254740995").to_f64(), 9007199254740996.0);
        assert_eq!(BigInt::from_f64(1e20).unwrap().to_string_radix(10), "100000000000000000000");
        assert_eq!(b("0x1f").to_string_radix(10), "31");
        assert!(BigInt::parse_str("1.5").is_none() && BigInt::parse_str("-0x1").is_none());
        assert_eq!(b("5").cmp_f64(5.5), Some(Ordering::Less));
        assert_eq!(b("-1").to_u64_wrapping(), u64::MAX);
    }
}
