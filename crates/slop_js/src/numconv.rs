//! Number <-> string conversions (ECMA-262 §6.1.6.1.20 Number::toString,
//! §7.1.4.1 StringToNumber, and the Number.prototype formatting methods).

/// Appends the decimal digits of `n` as UTF-16 if it is an integer of
/// magnitude below 1e15 (where Number::toString is just the digits, as in
/// `num_to_string`); returns false (appending nothing) otherwise.
#[inline]
pub fn push_int_units(n: f64, out: &mut Vec<u16>) -> bool {
    match int_units(n) {
        Some((buf, i)) => {
            out.extend_from_slice(&buf[i..]);
            true
        }
        None => false,
    }
}

const DIGIT_PAIRS: &[u8; 200] = b"\
0001020304050607080910111213141516171819\
2021222324252627282930313233343536373839\
4041424344454647484950515253545556575859\
6061626364656667686970717273747576777879\
8081828384858687888990919293949596979899";

/// The same digits in a stack buffer: `Some((buf, start))`, the text being `buf[start..]`.
#[inline]
pub fn int_units(n: f64) -> Option<([u16; 16], usize)> {
    if n.fract() != 0.0 || n.abs() >= 1e15 {
        return None;
    }
    let mut v = n as i64;
    let neg = v < 0;
    if neg {
        v = -v;
    }
    let mut buf = [0u16; 16];
    let mut i = buf.len();
    while v >= 100 {
        let d = ((v % 100) as usize) * 2;
        v /= 100;
        i -= 2;
        buf[i] = DIGIT_PAIRS[d] as u16;
        buf[i + 1] = DIGIT_PAIRS[d + 1] as u16;
    }
    if v >= 10 {
        let d = (v as usize) * 2;
        i -= 2;
        buf[i] = DIGIT_PAIRS[d] as u16;
        buf[i + 1] = DIGIT_PAIRS[d + 1] as u16;
    } else {
        i -= 1;
        buf[i] = (b'0' + v as u8) as u16;
    }
    if neg {
        i -= 1;
        buf[i] = b'-' as u16;
    }
    Some((buf, i))
}

struct StackBytes {
    buf: [u8; 32],
    len: usize,
}

impl std::fmt::Write for StackBytes {
    #[inline]
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let b = s.as_bytes();
        let avail = self.buf.len() - self.len;
        let n = b.len().min(avail);
        self.buf[self.len..self.len + n].copy_from_slice(&b[..n]);
        self.len += n;
        Ok(())
    }
}

/// Appends `Number::toString(n)` in radix 10 directly as UTF-16 code units with zero heap allocation.
pub fn push_num_units(n: f64, out: &mut Vec<u16>) {
    if n.is_nan() {
        out.extend_from_slice(&[b'N' as u16, b'a' as u16, b'N' as u16]);
        return;
    }
    if n == 0.0 {
        out.push(b'0' as u16);
        return;
    }
    if n.is_infinite() {
        if n < 0.0 {
            out.push(b'-' as u16);
        }
        for &b in b"Infinity" {
            out.push(b as u16);
        }
        return;
    }
    if push_int_units(n, out) {
        return;
    }
    if n < 0.0 {
        out.push(b'-' as u16);
    }
    let mut sb = StackBytes { buf: [0u8; 32], len: 0 };
    let _ = std::fmt::Write::write_fmt(&mut sb, format_args!("{:e}", n.abs()));
    let slice = &sb.buf[..sb.len];
    let mut digits = [0u8; 24];
    let mut k = 0usize;
    let mut e_idx = slice.len();
    for (idx, &b) in slice.iter().enumerate() {
        if b == b'e' {
            e_idx = idx;
            break;
        }
        if b.is_ascii_digit() && k < digits.len() {
            digits[k] = b;
            k += 1;
        }
    }
    let mut e = 0i32;
    if e_idx + 1 < slice.len() {
        let eb = &slice[e_idx + 1..];
        let (neg_e, start) = if eb[0] == b'-' { (true, 1) } else if eb[0] == b'+' { (false, 1) } else { (false, 0) };
        for &b in &eb[start..] {
            if b.is_ascii_digit() {
                e = e * 10 + (b - b'0') as i32;
            }
        }
        if neg_e {
            e = -e;
        }
    }
    let ki = k as i32;
    let pos = e + 1;
    if ki <= pos && pos <= 21 {
        for &d in &digits[..k] {
            out.push(d as u16);
        }
        for _ in 0..(pos - ki) {
            out.push(b'0' as u16);
        }
    } else if 0 < pos && pos <= 21 {
        let p = pos as usize;
        for &d in &digits[..p] {
            out.push(d as u16);
        }
        out.push(b'.' as u16);
        for &d in &digits[p..k] {
            out.push(d as u16);
        }
    } else if -6 < pos && pos <= 0 {
        out.push(b'0' as u16);
        out.push(b'.' as u16);
        for _ in 0..(-pos) {
            out.push(b'0' as u16);
        }
        for &d in &digits[..k] {
            out.push(d as u16);
        }
    } else {
        let ex = pos - 1;
        out.push(digits[0] as u16);
        if k > 1 {
            out.push(b'.' as u16);
            for &d in &digits[1..k] {
                out.push(d as u16);
            }
        }
        out.push(b'e' as u16);
        out.push(if ex < 0 { b'-' as u16 } else { b'+' as u16 });
        let mut mag = ex.unsigned_abs();
        let mut ebuf = [0u16; 10];
        let mut ep = ebuf.len();
        if mag == 0 {
            out.push(b'0' as u16);
        } else {
            while mag > 0 {
                ep -= 1;
                ebuf[ep] = (b'0' + (mag % 10) as u8) as u16;
                mag /= 10;
            }
            out.extend_from_slice(&ebuf[ep..]);
        }
    }
}

/// Appends the decimal digits of `n` as ASCII bytes if it is an integer of
/// magnitude below 1e15; returns false (appending nothing) otherwise.
#[inline]
pub fn push_int_bytes(n: f64, out: &mut Vec<u8>) -> bool {
    if n.fract() != 0.0 || n.abs() >= 1e15 {
        return false;
    }
    let mut v = n as i64;
    let neg = v < 0;
    if neg {
        v = -v;
    }
    let mut buf = [0u8; 16];
    let mut i = buf.len();
    while v >= 100 {
        let d = ((v % 100) as usize) * 2;
        v /= 100;
        i -= 2;
        buf[i] = DIGIT_PAIRS[d];
        buf[i + 1] = DIGIT_PAIRS[d + 1];
    }
    if v >= 10 {
        let d = (v as usize) * 2;
        i -= 2;
        buf[i] = DIGIT_PAIRS[d];
        buf[i + 1] = DIGIT_PAIRS[d + 1];
    } else {
        i -= 1;
        buf[i] = b'0' + v as u8;
    }
    if neg {
        i -= 1;
        buf[i] = b'-';
    }
    out.extend_from_slice(&buf[i..]);
    true
}

/// Appends `Number::toString(n)` in radix 10 directly as ASCII bytes with zero heap allocation.
pub fn push_num_bytes(n: f64, out: &mut Vec<u8>) {
    if n.is_nan() {
        out.extend_from_slice(b"NaN");
        return;
    }
    if n == 0.0 {
        out.push(b'0');
        return;
    }
    if n.is_infinite() {
        if n < 0.0 {
            out.push(b'-');
        }
        out.extend_from_slice(b"Infinity");
        return;
    }
    if push_int_bytes(n, out) {
        return;
    }
    push_nonint_finite_bytes(n, out);
}

#[derive(Copy, Clone)]
struct FloatFmtEntry {
    bits: u64,
    len: u8,
    buf: [u8; 31],
}

const FLOAT_FMT_CACHE_BITS: u32 = 12;
const FLOAT_FMT_CACHE_SETS: usize = 1 << FLOAT_FMT_CACHE_BITS;

thread_local! {
    /// 2-way set-associative cache of `push_nonint_finite_bytes` results keyed by `f64::to_bits()`
    /// (`bits == 0` is the empty sentinel; `0.0` is handled by `push_int_bytes` and skipped if passed).
    static FLOAT_FMT_CACHE: std::cell::UnsafeCell<Option<Box<[[FloatFmtEntry; 2]]>>> =
        const { std::cell::UnsafeCell::new(None) };
}

/// Appends a finite non-integer (or `|n| >= 1e15`) `f64` as ASCII bytes in JS `Number::toString` format.
pub fn push_nonint_finite_bytes(n: f64, out: &mut Vec<u8>) {
    let bits = n.to_bits();
    let idx = (bits.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - FLOAT_FMT_CACHE_BITS)) as usize;
    if bits != 0 {
        let hit = FLOAT_FMT_CACHE.with(|c| {
            // SAFETY: thread-local leaf lookup; `Vec<u8>::extend_from_slice` cannot re-enter.
            if let Some(table) = unsafe { (&*c.get()).as_deref() } {
                let set = unsafe { table.get_unchecked(idx) };
                if set[0].bits == bits {
                    out.extend_from_slice(&set[0].buf[..set[0].len as usize]);
                    return true;
                }
                if set[1].bits == bits {
                    out.extend_from_slice(&set[1].buf[..set[1].len as usize]);
                    return true;
                }
            }
            false
        });
        if hit {
            return;
        }
    }
    let start = out.len();
    push_nonint_finite_bytes_uncached(n, out);
    let written = &out[start..];
    if bits != 0 && written.len() <= 31 {
        let len = written.len();
        let mut buf = [0u8; 31];
        buf[..len].copy_from_slice(written);
        FLOAT_FMT_CACHE.with(|c| {
            // SAFETY: thread-local leaf update; cannot re-enter.
            let slot = unsafe { &mut *c.get() };
            let table = slot.get_or_insert_with(|| {
                let empty = FloatFmtEntry { bits: 0, len: 0, buf: [0u8; 31] };
                vec![[empty, empty]; FLOAT_FMT_CACHE_SETS].into_boxed_slice()
            });
            let set = unsafe { table.get_unchecked_mut(idx) };
            let entry = FloatFmtEntry { bits, len: len as u8, buf };
            if set[0].bits == 0 {
                set[0] = entry;
            } else {
                set[1] = set[0];
                set[0] = entry;
            }
        });
    }
}

#[inline(never)]
fn push_nonint_finite_bytes_uncached(n: f64, out: &mut Vec<u8>) {
    if n < 0.0 {
        out.push(b'-');
    }
    let mut sb = StackBytes { buf: [0u8; 32], len: 0 };
    let _ = std::fmt::Write::write_fmt(&mut sb, format_args!("{:e}", n.abs()));
    let slice = &sb.buf[..sb.len];
    let mut digits = [0u8; 24];
    let mut k = 0usize;
    let mut e_idx = slice.len();
    for (idx, &b) in slice.iter().enumerate() {
        if b == b'e' {
            e_idx = idx;
            break;
        }
        if b.is_ascii_digit() && k < digits.len() {
            digits[k] = b;
            k += 1;
        }
    }
    let mut e = 0i32;
    if e_idx + 1 < slice.len() {
        let eb = &slice[e_idx + 1..];
        let (neg_e, start) = if eb[0] == b'-' { (true, 1) } else if eb[0] == b'+' { (false, 1) } else { (false, 0) };
        for &b in &eb[start..] {
            if b.is_ascii_digit() {
                e = e * 10 + (b - b'0') as i32;
            }
        }
        if neg_e {
            e = -e;
        }
    }
    let ki = k as i32;
    let pos = e + 1;
    if ki <= pos && pos <= 21 {
        out.extend_from_slice(&digits[..k]);
        for _ in 0..(pos - ki) {
            out.push(b'0');
        }
    } else if 0 < pos && pos <= 21 {
        let p = pos as usize;
        out.extend_from_slice(&digits[..p]);
        out.push(b'.');
        out.extend_from_slice(&digits[p..k]);
    } else if -6 < pos && pos <= 0 {
        out.extend_from_slice(b"0.");
        for _ in 0..(-pos) {
            out.push(b'0');
        }
        out.extend_from_slice(&digits[..k]);
    } else {
        let ex = pos - 1;
        out.push(digits[0]);
        if k > 1 {
            out.push(b'.');
            out.extend_from_slice(&digits[1..k]);
        }
        out.push(b'e');
        out.push(if ex < 0 { b'-' } else { b'+' });
        let mut mag = ex.unsigned_abs();
        let mut ebuf = [0u8; 10];
        let mut ep = ebuf.len();
        if mag == 0 {
            out.push(b'0');
        } else {
            while mag > 0 {
                ep -= 1;
                ebuf[ep] = b'0' + (mag % 10) as u8;
                mag /= 10;
            }
            out.extend_from_slice(&ebuf[ep..]);
        }
    }
}

/// Number::toString(x) in radix 10.
pub fn num_to_string(n: f64) -> String {
    if n.is_nan() {
        return "NaN".into();
    }
    if n == 0.0 {
        return "0".into();
    }
    if n.is_infinite() {
        return if n > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    // Small integers are by far the common case.
    if n.fract() == 0.0 && n.abs() < 1e15 {
        return format!("{}", n as i64);
    }
    let mut out = String::new();
    if n < 0.0 {
        out.push('-');
    }
    let (digits, e) = shortest_digits(n.abs());
    let k = digits.len() as i32;
    let pos = e + 1; // value = 0.DIGITS * 10^pos
    if k <= pos && pos <= 21 {
        out.push_str(&digits);
        for _ in 0..(pos - k) {
            out.push('0');
        }
    } else if 0 < pos && pos <= 21 {
        out.push_str(&digits[..pos as usize]);
        out.push('.');
        out.push_str(&digits[pos as usize..]);
    } else if -6 < pos && pos <= 0 {
        out.push_str("0.");
        for _ in 0..(-pos) {
            out.push('0');
        }
        out.push_str(&digits);
    } else {
        let ex = pos - 1;
        out.push_str(&digits[..1]);
        if k > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        out.push(if ex < 0 { '-' } else { '+' });
        out.push_str(&ex.abs().to_string());
    }
    out
}

/// Shortest round-trip decimal digits of a positive finite number and the
/// exponent of the first digit (d.ddd * 10^e).
fn shortest_digits(n: f64) -> (String, i32) {
    let s = format!("{:e}", n);
    let (m, e) = s.split_once('e').unwrap_or((&s, "0"));
    let digits: String = m.chars().filter(|c| c.is_ascii_digit()).collect();
    (digits, e.parse().unwrap_or(0))
}

/// Exact decimal digits of a positive finite number: (integer digits, fraction digits).
fn exact_digits(n: f64) -> (Vec<u8>, Vec<u8>) {
    let s = format!("{:.1100}", n);
    let (i, f) = s.split_once('.').unwrap_or((&s, ""));
    let f = f.trim_end_matches('0');
    (i.bytes().map(|b| b - b'0').collect(), f.bytes().map(|b| b - b'0').collect())
}

/// Rounds a digit string (round half up, as the spec's "pick the larger n") to
/// `keep` digits. Returns true when the rounding carried out of the top digit
/// (the result then has one more digit in front).
fn round_digits(d: &mut Vec<u8>, keep: usize) -> bool {
    if d.len() <= keep {
        while d.len() < keep {
            d.push(0);
        }
        return false;
    }
    let up = d[keep] >= 5;
    d.truncate(keep);
    if up {
        let mut i = keep;
        loop {
            if i == 0 {
                d.insert(0, 1);
                return true;
            }
            i -= 1;
            if d[i] == 9 {
                d[i] = 0;
            } else {
                d[i] += 1;
                break;
            }
        }
    }
    false
}

fn digits_str(d: &[u8]) -> String {
    d.iter().map(|&b| (b + b'0') as char).collect()
}

/// Fast exact stack-buffer formatter for `Number.prototype.toFixed(x, f)` when
/// `|x| * 10^f < 1e11`, `f <= 10`, and the scaled value is strictly away from
/// a half-way tie (`|frac - 0.5| > 1e-4`). Since `10^f` is exact in `f64` for
/// `f <= 10` and `0.5 ULP(y) <= 1.53e-5` for `y < 1e11`, the rounded integer is
/// mathematically guaranteed identical to exact decimal arithmetic.
#[inline]
pub fn to_fixed_fast<'a>(x: f64, f: usize, buf: &'a mut [u8; 32]) -> Option<&'a str> {
    const POW10: [f64; 11] = [1.0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10];
    if f > 10 || !x.is_finite() {
        return None;
    }
    let neg = x < 0.0;
    let ax = x.abs();
    let y = ax * POW10[f];
    if !(y < 1e11) {
        return None;
    }
    let fl = y.floor();
    let frac = y - fl;
    if (frac - 0.5).abs() <= 1e-4 {
        return None;
    }
    let mut n = fl as u64 + u64::from(frac > 0.5);
    let mut i = buf.len();
    if f > 0 {
        for _ in 0..f {
            i -= 1;
            buf[i] = b'0' + (n % 10) as u8;
            n /= 10;
        }
        i -= 1;
        buf[i] = b'.';
    }
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    if neg && (fl != 0.0 || frac > 0.5) {
        i -= 1;
        buf[i] = b'-';
    }
    Some(std::str::from_utf8(&buf[i..]).unwrap())
}

/// Number.prototype.toFixed for finite |x| < 1e21.
pub fn to_fixed(x: f64, f: usize) -> String {
    let mut buf = [0u8; 32];
    if let Some(s) = to_fixed_fast(x, f, &mut buf) {
        return s.to_owned();
    }
    let neg = x < 0.0;
    let (int, frac) = exact_digits(x.abs());
    let ilen = int.len();
    let mut all = int;
    all.extend_from_slice(&frac);
    let carried = round_digits(&mut all, ilen + f);
    let ilen = if carried { ilen + 1 } else { ilen };
    let mut s = String::new();
    let nonzero = all.iter().any(|&d| d != 0);
    if neg && nonzero {
        s.push('-');
    }
    s.push_str(&digits_str(&all[..ilen]));
    if f > 0 {
        s.push('.');
        s.push_str(&digits_str(&all[ilen..]));
    }
    s
}

/// Significant digits of positive finite x rounded to `p` digits, with the
/// decimal exponent of the first digit.
fn sig_digits(x: f64, p: usize) -> (Vec<u8>, i32) {
    let (int, frac) = exact_digits(x);
    let mut all: Vec<u8> = int.clone();
    all.extend_from_slice(&frac);
    // Exponent of the first non-zero digit.
    let first = all.iter().position(|&d| d != 0).unwrap_or(0);
    let mut e = int.len() as i32 - 1 - first as i32;
    let mut d: Vec<u8> = all[first..].to_vec();
    if round_digits(&mut d, p) {
        d.truncate(p);
        e += 1;
    }
    (d, e)
}

/// Number.prototype.toExponential; `f` = None means "as many digits as necessary".
pub fn to_exponential(x: f64, f: Option<usize>) -> String {
    let neg = x < 0.0;
    let x = x.abs();
    let (d, e) = if x == 0.0 {
        (vec![0u8; f.unwrap_or(0) + 1], 0)
    } else {
        match f {
            Some(f) => sig_digits(x, f + 1),
            None => {
                let (s, e) = shortest_digits(x);
                (s.bytes().map(|b| b - b'0').collect(), e)
            }
        }
    };
    let mut s = String::new();
    if neg {
        s.push('-');
    }
    s.push_str(&digits_str(&d[..1]));
    if d.len() > 1 {
        s.push('.');
        s.push_str(&digits_str(&d[1..]));
    }
    s.push('e');
    s.push(if e < 0 { '-' } else { '+' });
    s.push_str(&e.abs().to_string());
    s
}

/// Number.prototype.toPrecision for finite x, 1 <= p <= 100.
pub fn to_precision(x: f64, p: usize) -> String {
    let neg = x < 0.0;
    let x = x.abs();
    let mut s = String::new();
    if neg {
        s.push('-');
    }
    let (d, e) = if x == 0.0 { (vec![0u8; p], 0) } else { sig_digits(x, p) };
    if e < -6 || e >= p as i32 {
        s.push_str(&digits_str(&d[..1]));
        if p > 1 {
            s.push('.');
            s.push_str(&digits_str(&d[1..]));
        }
        s.push('e');
        s.push(if e < 0 { '-' } else { '+' });
        s.push_str(&e.abs().to_string());
        return s;
    }
    if e == p as i32 - 1 {
        s.push_str(&digits_str(&d));
    } else if e >= 0 {
        let n = e as usize + 1;
        s.push_str(&digits_str(&d[..n]));
        s.push('.');
        s.push_str(&digits_str(&d[n..]));
    } else {
        s.push_str("0.");
        for _ in 0..(-(e + 1)) {
            s.push('0');
        }
        s.push_str(&digits_str(&d));
    }
    s
}

fn radix_digit(d: u32) -> char {
    char::from_digit(d, 36).unwrap_or('?')
}

/// Number.prototype.toString(radix) for radix != 10 (after V8's DoubleToRadixCString).
pub fn to_radix_string(x: f64, radix: u32) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    if x == 0.0 {
        return "0".into();
    }
    let neg = x < 0.0;
    let x = x.abs();
    let r = radix as f64;
    let mut int = x.floor();
    let mut frac = x - int;
    let mut ibuf: Vec<char> = Vec::new();
    let mut fbuf: Vec<u32> = Vec::new();
    // Half the distance to the next double: stop once digits are below it.
    let next = f64::from_bits(x.to_bits() + 1);
    let mut delta = 0.5 * (next - x);
    if delta <= 0.0 || !delta.is_finite() {
        delta = f64::MIN_POSITIVE;
    }
    if frac >= delta {
        loop {
            frac *= r;
            delta *= r;
            let digit = frac.floor();
            fbuf.push(digit as u32);
            frac -= digit;
            if frac > 0.5 || (frac == 0.5 && (digit as u32 & 1) == 1) {
                if frac + delta > 1.0 {
                    // Round up, propagating the carry.
                    loop {
                        match fbuf.pop() {
                            None => {
                                int += 1.0;
                                break;
                            }
                            Some(d) => {
                                if d + 1 < radix {
                                    fbuf.push(d + 1);
                                    break;
                                }
                            }
                        }
                    }
                    break;
                }
            }
            if frac < delta || fbuf.len() > 1100 {
                break;
            }
        }
    }
    if int == 0.0 {
        ibuf.push('0');
    }
    let mut guard = 0;
    while int > 0.0 && guard < 1100 {
        let rem = int % r;
        ibuf.push(radix_digit(rem as u32));
        int = ((int - rem) / r).floor();
        guard += 1;
    }
    let mut s = String::new();
    if neg {
        s.push('-');
    }
    s.extend(ibuf.iter().rev());
    if !fbuf.is_empty() {
        s.push('.');
        s.extend(fbuf.iter().map(|&d| radix_digit(d)));
    }
    s
}

pub fn is_js_whitespace(u: u16) -> bool {
    matches!(u, 9 | 10 | 11 | 12 | 13 | 32 | 0xA0 | 0x1680 | 0x2000..=0x200A | 0x2028 | 0x2029 | 0x202F | 0x205F | 0x3000 | 0xFEFF)
}

pub fn trim_ws(s: &[u16]) -> &[u16] {
    let mut a = 0;
    let mut b = s.len();
    while a < b && is_js_whitespace(s[a]) {
        a += 1;
    }
    while b > a && is_js_whitespace(s[b - 1]) {
        b -= 1;
    }
    &s[a..b]
}

/// Parses a StrDecimalLiteral prefix of `s`; returns the value and the number
/// of bytes consumed. Used by both StringToNumber and parseFloat.
pub fn parse_decimal_prefix(s: &[u8]) -> Option<(f64, usize)> {
    let mut i = 0;
    let neg = match s.first() {
        Some(b'-') => {
            i = 1;
            true
        }
        Some(b'+') => {
            i = 1;
            false
        }
        _ => false,
    };
    if s[i..].starts_with(b"Infinity") {
        return Some((if neg { f64::NEG_INFINITY } else { f64::INFINITY }, i + 8));
    }
    let start = i;
    let mut digits = 0;
    while i < s.len() && s[i].is_ascii_digit() {
        i += 1;
        digits += 1;
    }
    if i < s.len() && s[i] == b'.' {
        let save = i;
        i += 1;
        let mut fd = 0;
        while i < s.len() && s[i].is_ascii_digit() {
            i += 1;
            fd += 1;
        }
        if digits == 0 && fd == 0 {
            i = save;
        }
        digits += fd;
    }
    if digits == 0 {
        return None;
    }
    if i < s.len() && (s[i] == b'e' || s[i] == b'E') {
        let save = i;
        i += 1;
        if i < s.len() && (s[i] == b'+' || s[i] == b'-') {
            i += 1;
        }
        let es = i;
        while i < s.len() && s[i].is_ascii_digit() {
            i += 1;
        }
        if i == es {
            i = save;
        }
    }
    let text = std::str::from_utf8(&s[start..i]).ok()?;
    let v: f64 = text.parse().ok()?;
    Some((if neg { -v } else { v }, i))
}

/// StringToNumber (§7.1.4.1.1).
pub fn str_to_number(units: &[u16]) -> f64 {
    let t = trim_ws(units);
    if t.is_empty() {
        return 0.0;
    }
    if t.iter().any(|&u| u > 127) {
        return f64::NAN;
    }
    let b: Vec<u8> = t.iter().map(|&u| u as u8).collect();
    if b.len() > 2 && b[0] == b'0' {
        let radix = match b[1] {
            b'x' | b'X' => 16,
            b'o' | b'O' => 8,
            b'b' | b'B' => 2,
            _ => 0,
        };
        if radix != 0 {
            let mut v = 0.0f64;
            for &c in &b[2..] {
                match (c as char).to_digit(radix) {
                    Some(d) => v = v * radix as f64 + d as f64,
                    None => return f64::NAN,
                }
            }
            return v;
        }
    }
    match parse_decimal_prefix(&b) {
        Some((v, n)) if n == b.len() => v,
        _ => f64::NAN,
    }
}

/// ToInt32 (§7.1.6).
#[inline(always)]
pub fn to_int32(n: f64) -> i32 {
    if n >= -2147483648.0 && n < 2147483648.0 {
        return n as i32;
    }
    to_uint32_slow(n) as i32
}

/// ToUint32 (§7.1.7).
#[inline(always)]
pub fn to_uint32(n: f64) -> u32 {
    if n >= 0.0 && n < 4294967296.0 {
        return n as u32;
    }
    to_uint32_slow(n)
}

#[cold]
#[inline(never)]
fn to_uint32_slow(n: f64) -> u32 {
    if !n.is_finite() {
        return 0;
    }
    let t = n.trunc();
    let m = t.rem_euclid(4294967296.0);
    m as u32
}

/// Rounds a double to IEEE 754 binary16 (ties to even) and returns its bits.
/// Rounds once, directly from the double (no double rounding through f32).
pub fn f64_to_f16(x: f64) -> u16 {
    if x.is_nan() {
        return 0x7e00;
    }
    let sign: u16 = if x.is_sign_negative() { 0x8000 } else { 0 };
    let a = x.abs();
    if a >= 65520.0 {
        // At or past the midpoint between 65504 and 2^16.
        return sign | 0x7c00;
    }
    if a < 6.103515625e-5 {
        // Subnormal range, quantum 2^-24; rounding up to 1024 yields the
        // smallest normal's encoding.
        return sign | (a * 16777216.0).round_ties_even() as u16;
    }
    let mut e = ((a.to_bits() >> 52) & 0x7ff) as i32 - 1023;
    let mut q = (a * 2f64.powi(10 - e)).round_ties_even() as u32;
    if q == 2048 {
        e += 1;
        q = 1024;
    }
    sign | (((e + 15) as u16) << 10) | (q - 1024) as u16
}

/// Widens IEEE 754 binary16 bits to a double (exact).
pub fn f16_to_f64(h: u16) -> f64 {
    let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
    let e = ((h >> 10) & 0x1f) as i32;
    let m = (h & 0x3ff) as f64;
    sign * match e {
        0 => m * 2f64.powi(-24),
        31 if m == 0.0 => f64::INFINITY,
        31 => f64::NAN,
        _ => (1024.0 + m) * 2f64.powi(e - 25),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn int_units_match_number_to_string() {
        for n in [0.0, -0.0, 1.0, -1.0, 9.0, 10.0, 255.0, 256.0, -4096.0, 123456789.0, 999_999_999_999_999.0, -999_999_999_999_999.0] {
            let mut v = Vec::new();
            assert!(push_int_units(n, &mut v), "{n}");
            assert_eq!(String::from_utf16(&v).unwrap(), num_to_string(n), "{n}");
        }
        for n in [0.5, -1.25, 1e15, 1e21, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut v = vec![7];
            assert!(!push_int_units(n, &mut v), "{n}");
            assert_eq!(v, vec![7]);
        }
    }

    #[test]
    fn to_fixed_fast_matches_exact() {
        fn to_fixed_slow(x: f64, f: usize) -> String {
            let neg = x < 0.0;
            let (int, frac) = exact_digits(x.abs());
            let ilen = int.len();
            let mut all = int;
            all.extend_from_slice(&frac);
            let carried = round_digits(&mut all, ilen + f);
            let ilen = if carried { ilen + 1 } else { ilen };
            let mut s = String::new();
            let nonzero = all.iter().any(|&d| d != 0);
            if neg && nonzero {
                s.push('-');
            }
            s.push_str(&digits_str(&all[..ilen]));
            if f > 0 {
                s.push('.');
                s.push_str(&digits_str(&all[ilen..]));
            }
            s
        }
        let samples = [
            0.0, -0.0, 0.001, -0.001, -0.004, -0.006, 0.35, 0.355, 0.72, 0.999,
            1.0, 1.005, 1.25, 9.999, 99.999, 999.996, -999.996, 12345.6789,
            -12345.6789, 1e9 - 0.001, 0.35 + 0.65 * 0.1234567,
        ];
        for &x in &samples {
            for f in 0..=10 {
                assert_eq!(to_fixed(x, f), to_fixed_slow(x, f), "x={x} f={f}");
            }
        }
        let mut seed = 0x1234_5678u64;
        for _ in 0..500 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let u = ((seed >> 11) as f64) / ((1u64 << 53) as f64);
            let x = (u - 0.5) * 2000.0;
            for f in [0, 1, 2, 3, 6] {
                assert_eq!(to_fixed(x, f), to_fixed_slow(x, f), "x={x} f={f}");
            }
        }
    }
}
