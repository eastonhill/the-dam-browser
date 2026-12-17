//! JSON (ECMA-262 §25.5).

use super::R;
use crate::heap::*;
use crate::interner::atoms;
use crate::interp::Runtime;
use crate::ops::arg;
use crate::value::{JsStr, ObjId, PropKey, Value};

use std::rc::Rc;

const MAX_DEPTH: usize = 400;

pub(crate) fn init(rt: &mut Runtime) {
    let op = rt.intr.object_proto;
    let j = rt.heap.alloc(Object::new(Some(op), Kind::Ordinary));
    rt.def_global("JSON", Value::Object(j));
    rt.def_tag(j, "JSON");
    rt.def_fn(j, "parse", 2, parse);
    rt.def_fn(j, "stringify", 3, stringify);
}

struct CachedKey {
    key: PropKey,
    /// Inline length (`3..=19`) of pre-framed `"key":` in `framed`; `255` otherwise.
    framed_len: u8,
    framed: [u16; 19],
    /// Pre-framed `,"key":` of length `framed_len + 1` (`4..=20`) when `framed_len <= 19`.
    framed_comma: [u16; 20],
}

struct CachedParseShape {
    shape: Rc<Shape>,
    keys: Vec<CachedKey>,
    all_framed: bool,
}

impl CachedParseShape {
    fn from_shape(rt: &Runtime, shape: Rc<Shape>) -> Box<CachedParseShape> {
        let mut keys = Vec::with_capacity(shape.len());
        let mut all_framed = shape.len() > 0 && shape.len() <= 16;
        for &k in shape.keys() {
            let mut ck = CachedKey { key: k, framed_len: 255, framed: [0u16; 19], framed_comma: [0u16; 20] };
            if let PropKey::Atom(a) = k {
                let raw = rt.interner.get(a).as_slice();
                if raw.len() <= 16 && raw.iter().all(|&c| c >= 0x20 && c != b'"' as u16 && c != b'\\' as u16) {
                    let len = raw.len();
                    ck.framed[0] = b'"' as u16;
                    ck.framed[1..1 + len].copy_from_slice(raw);
                    ck.framed[1 + len] = b'"' as u16;
                    ck.framed[2 + len] = b':' as u16;
                    ck.framed_len = (len + 3) as u8;
                    ck.framed_comma[0] = b',' as u16;
                    ck.framed_comma[1..4 + len].copy_from_slice(&ck.framed[..3 + len]);
                } else {
                    all_framed = false;
                }
            } else {
                all_framed = false;
            }
            keys.push(ck);
        }
        Box::new(CachedParseShape { shape, keys, all_framed })
    }
}

#[inline(always)]
fn eq_u16_short(a: &[u16], b: &[u16], len: usize) -> bool {
    debug_assert!(a.len() >= len && b.len() >= len);
    // SAFETY: caller guarantees `len <= a.len()` and `len <= b.len()`.
    unsafe {
        let pa = a.as_ptr();
        let pb = b.as_ptr();
        match len {
            0 => true,
            1 => *pa == *pb,
            2 => (pa as *const u32).read_unaligned() == (pb as *const u32).read_unaligned(),
            3 => (pa as *const u32).read_unaligned() == (pb as *const u32).read_unaligned() && *pa.add(2) == *pb.add(2),
            4 => (pa as *const u64).read_unaligned() == (pb as *const u64).read_unaligned(),
            5..=8 => {
                (pa as *const u64).read_unaligned() == (pb as *const u64).read_unaligned()
                    && (pa.add(len - 4) as *const u64).read_unaligned() == (pb.add(len - 4) as *const u64).read_unaligned()
            }
            9..=12 => {
                (pa as *const u64).read_unaligned() == (pb as *const u64).read_unaligned()
                    && (pa.add(4) as *const u64).read_unaligned() == (pb.add(4) as *const u64).read_unaligned()
                    && (pa.add(len - 4) as *const u64).read_unaligned() == (pb.add(len - 4) as *const u64).read_unaligned()
            }
            _ => a[..len] == b[..len],
        }
    }
}

struct Parser<'a> {
    s: &'a [u16],
    i: usize,
    /// 2-entry MRU hidden-class template cache per nesting depth (0..16),
    /// so both homogeneous and alternating object arrays skip key interning & shape transitions.
    prev_shapes: [[Option<Box<CachedParseShape>>; 2]; 16],
    /// Scratch value buffer reused across predicted-shape object parses.
    val_buf: Vec<Value>,
    /// Scratch element buffer reused across array parses (avoids `0 -> 4` Vec growth on tiny arrays).
    arr_buf: Vec<Option<Value>>,
}

impl<'a> Parser<'a> {
    #[inline]
    fn record_shape(&mut self, rt: &Runtime, depth: usize, sh: Rc<Shape>) {
        let slot = &mut self.prev_shapes[depth.min(15)];
        if slot[0].as_ref().is_some_and(|ps| Rc::ptr_eq(&ps.shape, &sh)) {
            return;
        }
        if slot[1].as_ref().is_some_and(|ps| Rc::ptr_eq(&ps.shape, &sh)) {
            slot.swap(0, 1);
            return;
        }
        slot[1] = slot[0].take();
        slot[0] = Some(CachedParseShape::from_shape(rt, sh));
    }
    #[inline(always)]
    fn fast_value(&mut self, rt: &mut Runtime, depth: usize) -> Result<Value, Value> {
        if self.i < self.s.len() {
            // SAFETY: `self.i < self.s.len()`.
            let c = unsafe { *self.s.get_unchecked(self.i) };
            match c {
                0x30..=0x39 | 0x2D => return self.number(rt),
                0x22 => return Ok(Value::String(self.string(rt)?)),
                0x74 => return self.lit_u16(rt, &U16_TRUE, Value::Bool(true)),
                0x66 => return self.lit_u16(rt, &U16_FALSE, Value::Bool(false)),
                0x6E => return self.lit_u16(rt, &U16_NULL, Value::Null),
                _ => {}
            }
        }
        self.value(rt, depth)
    }
    #[inline(always)]
    fn ws(&mut self) {
        if self.i < self.s.len() && self.s[self.i] <= 32 {
            self.ws_slow();
        }
    }
    #[cold]
    fn ws_slow(&mut self) {
        while self.i < self.s.len() && matches!(self.s[self.i], 9 | 10 | 13 | 32) {
            self.i += 1;
        }
    }
    fn err(&self, rt: &mut Runtime) -> Value {
        if self.i >= self.s.len() {
            return rt.syntax_error("Unexpected end of JSON input");
        }
        let c = char::from_u32(self.s[self.i] as u32).unwrap_or('?');
        rt.syntax_error(&format!("Unexpected token '{}' in JSON at position {}", c, self.i))
    }
    #[inline(always)]
    fn lit_u16(&mut self, rt: &mut Runtime, expect: &[u16], v: Value) -> Result<Value, Value> {
        let elen = expect.len();
        let end = self.i + elen;
        if end <= self.s.len() {
            // SAFETY: `self.i + elen <= self.s.len()` and `expect.len() == elen`.
            let matched = unsafe {
                let pa = self.s.as_ptr().add(self.i);
                let pb = expect.as_ptr();
                match elen {
                    4 => (pa as *const u64).read_unaligned() == (pb as *const u64).read_unaligned(),
                    5 => (pa as *const u64).read_unaligned() == (pb as *const u64).read_unaligned() && *pa.add(4) == *pb.add(4),
                    _ => &self.s[self.i..end] == expect,
                }
            };
            if matched {
                self.i = end;
                return Ok(v);
            }
        }
        for &u in expect {
            if self.s.get(self.i) != Some(&u) {
                return Err(self.err(rt));
            }
            self.i += 1;
        }
        Ok(v)
    }
    #[inline]
    fn string(&mut self, rt: &mut Runtime) -> Result<JsStr, Value> {
        let s = self.s;
        let slen = s.len();
        let start = self.i + 1;
        // Ultra-fast exit for empty (`""`) and 1-char unescaped (`"a"`) strings without SSE2 setup.
        if start < slen {
            // SAFETY: `start < slen == s.len()`.
            let c0 = unsafe { *s.get_unchecked(start) };
            if c0 == b'"' as u16 {
                self.i = start + 1;
                return Ok(rt.interner.get(atoms::EMPTY).clone());
            }
            if start + 1 < slen && unsafe { *s.get_unchecked(start + 1) } == b'"' as u16 && c0 >= 0x20 && c0 != b'\\' as u16 {
                self.i = start + 2;
                let idx = c0 as usize;
                if idx < rt.char_strs.len() {
                    return Ok(rt.char_strs[idx].clone());
                }
                return Ok(JsStr::from_slice(&s[start..start + 1]));
            }
        }
        let mut i = start;
        // SSE2 8-`u16` fast scan for unescaped strings (`"`, `\`, or control `< 0x20`).
        #[cfg(target_arch = "x86_64")]
        if start + 8 <= slen {
            use std::arch::x86_64::{
                __m128i, _mm_cmpeq_epi16, _mm_loadu_si128, _mm_movemask_epi8, _mm_or_si128, _mm_set1_epi16,
                _mm_setzero_si128, _mm_subs_epu16,
            };
            // SAFETY: x86_64 guarantees SSE2 and `i + 8 <= slen == s.len()`.
            unsafe {
                let qt = _mm_set1_epi16(b'"' as i16);
                let bs = _mm_set1_epi16(b'\\' as i16);
                let ctrl_max = _mm_set1_epi16(0x1F);
                let zero = _mm_setzero_si128();
                let base = s.as_ptr();
                while i + 8 <= slen {
                    let v = _mm_loadu_si128(base.add(i) as *const __m128i);
                    let eq_qt = _mm_cmpeq_epi16(v, qt);
                    let eq_bs = _mm_cmpeq_epi16(v, bs);
                    let lt_sp = _mm_cmpeq_epi16(_mm_subs_epu16(v, ctrl_max), zero);
                    let hit = _mm_or_si128(_mm_or_si128(eq_qt, eq_bs), lt_sp);
                    let mask = _mm_movemask_epi8(hit) as u32;
                    if mask != 0 {
                        i += (mask.trailing_zeros() >> 1) as usize;
                        if *base.add(i) == b'"' as u16 {
                            let len = i - start;
                            self.i = i + 1;
                            if len == 0 {
                                return Ok(rt.interner.get(atoms::EMPTY).clone());
                            }
                            if len == 1 {
                                let c0 = *base.add(start) as usize;
                                if c0 < rt.char_strs.len() {
                                    return Ok(rt.char_strs[c0].clone());
                                }
                            }
                            return Ok(JsStr::from_slice(std::slice::from_raw_parts(base.add(start), len)));
                        }
                        break;
                    }
                    i += 8;
                }
            }
        }
        // Fast scan for strings without escapes.
        while i < slen {
            // SAFETY: `i < slen == s.len()`.
            let c = unsafe { *s.get_unchecked(i) };
            if c == b'"' as u16 {
                let len = i - start;
                let r = if len == 0 {
                    rt.interner.get(atoms::EMPTY).clone()
                } else if len == 1 {
                    let c0 = unsafe { *s.get_unchecked(start) } as usize;
                    if c0 < rt.char_strs.len() {
                        rt.char_strs[c0].clone()
                    } else {
                        JsStr::from_slice(&s[start..i])
                    }
                } else {
                    JsStr::from_slice(&s[start..i])
                };
                self.i = i + 1;
                return Ok(r);
            }
            if c == b'\\' as u16 || c < 0x20 {
                break;
            }
            i += 1;
        }
        self.i = i;
        let mut out: Vec<u16> = self.s[start..self.i].to_vec();
        loop {
            let run_start = self.i;
            while self.i < slen {
                let c = unsafe { *s.get_unchecked(self.i) };
                if c == b'"' as u16 || c == b'\\' as u16 || c < 0x20 {
                    break;
                }
                self.i += 1;
            }
            if self.i > run_start {
                out.extend_from_slice(&s[run_start..self.i]);
            }
            let c = match s.get(self.i) {
                Some(c) => *c,
                None => return Err(self.err(rt)),
            };
            if c < 0x20 {
                return Err(self.err(rt));
            }
            self.i += 1;
            if c == b'"' as u16 {
                return Ok(JsStr::from_vec_buf(out));
            }
            // `c == b'\\' as u16`
            let e = match s.get(self.i) {
                Some(e) => *e,
                None => return Err(self.err(rt)),
            };
            self.i += 1;
            match e {
                0x22 | 0x5C | 0x2F => out.push(e),
                0x62 => out.push(8),
                0x66 => out.push(12),
                0x6E => out.push(10),
                0x72 => out.push(13),
                0x74 => out.push(9),
                0x75 => {
                    let mut v = 0u32;
                    for _ in 0..4 {
                        let d = s.get(self.i).and_then(|&u| char::from_u32(u as u32)).and_then(|c| c.to_digit(16));
                        match d {
                            Some(d) => v = v * 16 + d,
                            None => return Err(self.err(rt)),
                        }
                        self.i += 1;
                    }
                    out.push(v as u16);
                }
                _ => {
                    self.i -= 1;
                    return Err(self.err(rt));
                }
            }
        }
    }
    /// Parses a JSON string key, fast-matching `expected` atom slice before falling back to interner lookup.
    #[inline]
    fn key_expect(&mut self, rt: &mut Runtime, expected: Option<PropKey>) -> Result<PropKey, Value> {
        let start = self.i + 1;
        let mut p = start;
        while p < self.s.len() {
            let c = self.s[p];
            if c == b'"' as u16 {
                let slice = &self.s[start..p];
                self.i = p + 1;
                if let Some(PropKey::Atom(a)) = expected {
                    if rt.interner.get(a).as_slice() == slice {
                        return Ok(PropKey::Atom(a));
                    }
                }
                return Ok(rt.interner.key_units(slice));
            }
            if c == b'\\' as u16 || c < 0x20 {
                let s = self.string(rt)?;
                return Ok(rt.interner.key(&s));
            }
            p += 1;
        }
        let s = self.string(rt)?;
        Ok(rt.interner.key(&s))
    }
    /// Parses a JSON string key directly into a `PropKey` without allocating a `JsStr` when unescaped.
    #[inline]
    fn key(&mut self, rt: &mut Runtime) -> Result<PropKey, Value> {
        self.key_expect(rt, None)
    }
    #[inline]
    fn number(&mut self, rt: &mut Runtime) -> Result<Value, Value> {
        const POW10: [f64; 23] = [
            1.0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11,
            1e12, 1e13, 1e14, 1e15, 1e16, 1e17, 1e18, 1e19, 1e20, 1e21, 1e22,
        ];
        let s = self.s;
        let slen = s.len();
        let start = self.i;
        let mut i = start;
        if i >= slen {
            return Err(self.err(rt));
        }
        let mut neg = false;
        // SAFETY: `i < slen == s.len()`.
        let mut c = unsafe { *s.get_unchecked(i) };
        if c == b'-' as u16 {
            neg = true;
            i += 1;
            if i >= slen {
                self.i = i;
                return Err(self.err(rt));
            }
            // SAFETY: `i < slen`.
            c = unsafe { *s.get_unchecked(i) };
        }
        let mut acc: u64 = 0;
        let mut sig: usize = 0;
        if c == 0x30 {
            i += 1;
        } else if c >= 0x31 && c <= 0x39 {
            acc = (c - 0x30) as u64;
            sig = 1;
            i += 1;
            while i < slen {
                // SAFETY: `i < slen`.
                let d = unsafe { *s.get_unchecked(i) }.wrapping_sub(0x30);
                if d < 10 {
                    if sig < 19 {
                        acc = acc * 10 + d as u64;
                    }
                    sig += 1;
                    i += 1;
                } else {
                    break;
                }
            }
        } else {
            self.i = i;
            return Err(self.err(rt));
        }
        // Fast exit for plain integers (no `.` or `e`/`E`).
        let mut next = if i < slen { unsafe { *s.get_unchecked(i) } } else { 0 };
        if next != b'.' as u16 && next != b'e' as u16 && next != b'E' as u16 {
            self.i = i;
            if sig <= 15 {
                let n = if neg {
                    if acc == 0 { -0.0 } else { -(acc as f64) }
                } else {
                    acc as f64
                };
                return Ok(Value::Number(n));
            }
            if sig <= 19 {
                if let Some(mag) = eisel_lemire(acc, 0) {
                    return Ok(Value::Number(if neg { -mag } else { mag }));
                }
            }
            return Ok(Value::Number(parse_number_fallback(&s[start..i])));
        }
        let mut frac_digits: usize = 0;
        if next == b'.' as u16 {
            i += 1;
            let frac_start = i;
            if sig == 0 {
                while i < slen && unsafe { *s.get_unchecked(i) } == 0x30 {
                    i += 1;
                }
            }
            while i < slen {
                // SAFETY: `i < slen`.
                let d = unsafe { *s.get_unchecked(i) }.wrapping_sub(0x30);
                if d < 10 {
                    if sig < 19 {
                        acc = acc * 10 + d as u64;
                    }
                    sig += 1;
                    i += 1;
                } else {
                    break;
                }
            }
            frac_digits = i - frac_start;
            if frac_digits == 0 {
                self.i = i;
                return Err(self.err(rt));
            }
            next = if i < slen { unsafe { *s.get_unchecked(i) } } else { 0 };
        }
        let mut exp_val: i32 = 0;
        if next == b'e' as u16 || next == b'E' as u16 {
            i += 1;
            let mut exp_neg = false;
            if i < slen {
                // SAFETY: `i < slen`.
                let sc = unsafe { *s.get_unchecked(i) };
                if sc == b'-' as u16 {
                    exp_neg = true;
                    i += 1;
                } else if sc == b'+' as u16 {
                    i += 1;
                }
            }
            let exp_start = i;
            while i < slen {
                // SAFETY: `i < slen`.
                let d = unsafe { *s.get_unchecked(i) }.wrapping_sub(0x30);
                if d < 10 {
                    if exp_val < 10_000 {
                        exp_val = exp_val * 10 + d as i32;
                    }
                    i += 1;
                } else {
                    break;
                }
            }
            if i == exp_start {
                self.i = i;
                return Err(self.err(rt));
            }
            if exp_neg {
                exp_val = -exp_val;
            }
        }
        self.i = i;
        if acc == 0 {
            return Ok(Value::Number(if neg { -0.0 } else { 0.0 }));
        }
        if sig <= 19 {
            let exp10 = exp_val.saturating_sub(frac_digits.min(100_000) as i32);
            if acc < (1u64 << 53) && (-22..=22).contains(&exp10) {
                let mag = if exp10 >= 0 {
                    (acc as f64) * POW10[exp10 as usize]
                } else {
                    (acc as f64) / POW10[(-exp10) as usize]
                };
                return Ok(Value::Number(if neg { -mag } else { mag }));
            }
            if let Some(mag) = eisel_lemire(acc, exp10) {
                return Ok(Value::Number(if neg { -mag } else { mag }));
            }
        }
        Ok(Value::Number(parse_number_fallback(&s[start..i])))
    }
    fn value(&mut self, rt: &mut Runtime, depth: usize) -> Result<Value, Value> {
        if depth > MAX_DEPTH {
            return Err(rt.range_error("JSON nesting too deep"));
        }
        self.ws();
        let c = match self.s.get(self.i) {
            Some(c) => *c,
            None => return Err(self.err(rt)),
        };
        match c {
            0x7B => {
                self.i += 1;
                self.ws();
                if self.s.get(self.i) == Some(&(b'}' as u16)) {
                    self.i += 1;
                    return Ok(Value::Object(rt.new_plain_object()));
                }
                // Fast path: predict the same hidden class (`prev_shapes[depth]`) as a recent object at this depth.
                let slot_d = depth.min(15);
                // If MRU slot 0's first key doesn't match at `self.i`, check slot 1 (alternating shapes) and promote it.
                let swap_mru = if let (Some(ps0), Some(ps1)) = (&self.prev_shapes[slot_d][0], &self.prev_shapes[slot_d][1]) {
                    let m0 = ps0.keys.first().is_some_and(|ck| {
                        let fl = ck.framed_len as usize;
                        fl <= 19 && self.i + fl <= self.s.len() && eq_u16_short(&self.s[self.i..], &ck.framed, fl)
                    });
                    !m0 && ps1.keys.first().is_some_and(|ck| {
                        let fl = ck.framed_len as usize;
                        fl <= 19 && self.i + fl <= self.s.len() && eq_u16_short(&self.s[self.i..], &ck.framed, fl)
                    })
                } else {
                    false
                };
                if swap_mru {
                    self.prev_shapes[slot_d].swap(0, 1);
                }
                if let Some(ps) = self.prev_shapes[slot_d][0].take() {
                    let expected_len = ps.keys.len();
                    if expected_len > 0 && expected_len <= 16 {
                        let base_len = self.val_buf.len();
                        let mut idx = 0usize;
                        // Ultra-fast compact-JSON template path: matches `"k0":`, `,"k1":`, ..., `}` directly.
                        if ps.all_framed {
                            let slen = self.s.len();
                            let ck0 = &ps.keys[0];
                            let fl0 = ck0.framed_len as usize;
                            if self.i + fl0 <= slen && eq_u16_short(&self.s[self.i..], &ck0.framed, fl0) {
                                self.i += fl0;
                                let v0 = match self.fast_value(rt, depth + 1) {
                                    Ok(v) => v,
                                    Err(e) => {
                                        self.val_buf.truncate(base_len);
                                        self.prev_shapes[slot_d][0] = Some(ps);
                                        return Err(e);
                                    }
                                };
                                self.val_buf.push(v0);
                                idx = 1;
                                while idx < expected_len {
                                    let ck = &ps.keys[idx];
                                    let clen = ck.framed_len as usize + 1;
                                    if self.i + clen <= slen && eq_u16_short(&self.s[self.i..], &ck.framed_comma, clen) {
                                        self.i += clen;
                                        let v = match self.fast_value(rt, depth + 1) {
                                            Ok(v) => v,
                                            Err(e) => {
                                                self.val_buf.truncate(base_len);
                                                self.prev_shapes[slot_d][0] = Some(ps);
                                                return Err(e);
                                            }
                                        };
                                        self.val_buf.push(v);
                                        idx += 1;
                                    } else {
                                        break;
                                    }
                                }
                                if idx == expected_len && self.i < slen && unsafe { *self.s.get_unchecked(self.i) } == b'}' as u16 {
                                    self.i += 1;
                                    let p = rt.intr.object_proto;
                                    let o = rt.heap.alloc_shaped_from(p, Rc::clone(&ps.shape), &mut self.val_buf, base_len);
                                    self.prev_shapes[slot_d][0] = Some(ps);
                                    return Ok(Value::Object(o));
                                }
                                // Compact loop stopped early (whitespace, shorter object, extra/duplicate/reordered key).
                                self.ws();
                                match self.s.get(self.i).copied() {
                                    Some(0x7D) => {
                                        self.i += 1;
                                        if idx == expected_len {
                                            let p = rt.intr.object_proto;
                                            let o = rt.heap.alloc_shaped_from(p, Rc::clone(&ps.shape), &mut self.val_buf, base_len);
                                            self.prev_shapes[slot_d][0] = Some(ps);
                                            return Ok(Value::Object(o));
                                        }
                                        let o = rt.new_plain_object();
                                        {
                                            let obj = rt.heap.get_mut(o);
                                            obj.props.reserve(idx);
                                            for (ck, val) in ps.keys[..idx].iter().zip(self.val_buf.drain(base_len..)) {
                                                obj.props.insert(ck.key, Prop::data(val, WEC));
                                            }
                                        }
                                        self.prev_shapes[slot_d][0] = Some(ps);
                                        if let Some(sh) = rt.heap.get(o).props.shape().cloned() {
                                            self.record_shape(rt, depth, sh);
                                        }
                                        return Ok(Value::Object(o));
                                    }
                                    Some(0x2C) => {
                                        self.i += 1;
                                        if idx == expected_len {
                                            // Extra or duplicate key after all predicted keys: materialize & finish normally.
                                            let o = rt.new_plain_object();
                                            {
                                                let obj = rt.heap.get_mut(o);
                                                obj.props.reserve(idx + 1);
                                                for (ck, val) in ps.keys[..idx].iter().zip(self.val_buf.drain(base_len..)) {
                                                    obj.props.insert(ck.key, Prop::data(val, WEC));
                                                }
                                            }
                                            self.prev_shapes[slot_d][0] = Some(ps);
                                            return self.finish_object(rt, o, depth);
                                        }
                                        // Fall through to general predicted-shape loop starting at `idx`.
                                    }
                                    _ => {
                                        self.val_buf.truncate(base_len);
                                        self.prev_shapes[slot_d][0] = Some(ps);
                                        return Err(self.err(rt));
                                    }
                                }
                            }
                        }
                        loop {
                            let mut matched = false;
                            let mut key = PropKey::Index(0);
                            if idx < expected_len {
                                let ck = &ps.keys[idx];
                                let flen = ck.framed_len as usize;
                                if flen <= 19
                                    && self.i + flen <= self.s.len()
                                    && eq_u16_short(&self.s[self.i..], &ck.framed, flen)
                                {
                                    self.i += flen;
                                    matched = true;
                                    key = ck.key;
                                }
                            }
                            if !matched {
                                self.ws();
                                if self.s.get(self.i) != Some(&(b'"' as u16)) {
                                    self.val_buf.truncate(base_len);
                                    self.prev_shapes[slot_d][0] = Some(ps);
                                    return Err(self.err(rt));
                                }
                                key = if idx < expected_len {
                                    let ck = &ps.keys[idx];
                                    match self.key_expect(rt, Some(ck.key)) {
                                        Ok(k) => {
                                            matched = k == ck.key;
                                            k
                                        }
                                        Err(e) => {
                                            self.val_buf.truncate(base_len);
                                            self.prev_shapes[slot_d][0] = Some(ps);
                                            return Err(e);
                                        }
                                    }
                                } else {
                                    match self.key_expect(rt, None) {
                                        Ok(k) => k,
                                        Err(e) => {
                                            self.val_buf.truncate(base_len);
                                            self.prev_shapes[slot_d][0] = Some(ps);
                                            return Err(e);
                                        }
                                    }
                                };
                                if self.s.get(self.i) != Some(&(b':' as u16)) {
                                    self.ws();
                                    if self.s.get(self.i) != Some(&(b':' as u16)) {
                                        self.val_buf.truncate(base_len);
                                        self.prev_shapes[slot_d][0] = Some(ps);
                                        return Err(self.err(rt));
                                    }
                                }
                                self.i += 1;
                            }
                            let v = match self.fast_value(rt, depth + 1) {
                                Ok(v) => v,
                                Err(e) => {
                                    self.val_buf.truncate(base_len);
                                    self.prev_shapes[slot_d][0] = Some(ps);
                                    return Err(e);
                                }
                            };
                            if matched {
                                self.val_buf.push(v);
                                idx += 1;
                                let next = self.s.get(self.i).copied();
                                let next = if matches!(next, Some(0x2C | 0x7D)) {
                                    next
                                } else {
                                    self.ws();
                                    self.s.get(self.i).copied()
                                };
                                match next {
                                    Some(0x2C) => self.i += 1,
                                    Some(0x7D) => {
                                        self.i += 1;
                                        if idx == expected_len {
                                            let p = rt.intr.object_proto;
                                            let o = rt.heap.alloc_shaped_from(p, Rc::clone(&ps.shape), &mut self.val_buf, base_len);
                                            self.prev_shapes[slot_d][0] = Some(ps);
                                            return Ok(Value::Object(o));
                                        }
                                        // Shorter object than predicted: populate normally and finish.
                                        let o = rt.new_plain_object();
                                        {
                                            let obj = rt.heap.get_mut(o);
                                            obj.props.reserve(idx);
                                            for (ck, val) in ps.keys[..idx].iter().zip(self.val_buf.drain(base_len..)) {
                                                obj.props.insert(ck.key, Prop::data(val, WEC));
                                            }
                                        }
                                        self.prev_shapes[slot_d][0] = Some(ps);
                                        if let Some(sh) = rt.heap.get(o).props.shape().cloned() {
                                            self.record_shape(rt, depth, sh);
                                        }
                                        return Ok(Value::Object(o));
                                    }
                                    _ => {
                                        self.val_buf.truncate(base_len);
                                        self.prev_shapes[slot_d][0] = Some(ps);
                                        return Err(self.err(rt));
                                    }
                                }
                            } else {
                                // Shape mismatch: materialize `o` with already-parsed keys + current `(key, v)`.
                                let o = rt.new_plain_object();
                                {
                                    let obj = rt.heap.get_mut(o);
                                    obj.props.reserve(idx + 1);
                                    for (ck, val) in ps.keys[..idx].iter().zip(self.val_buf.drain(base_len..)) {
                                        obj.props.insert(ck.key, Prop::data(val, WEC));
                                    }
                                    obj.props.insert(key, Prop::data(v, WEC));
                                }
                                self.prev_shapes[slot_d][0] = Some(ps);
                                self.ws();
                                match self.s.get(self.i) {
                                    Some(0x2C) => {
                                        self.i += 1;
                                        return self.finish_object(rt, o, depth);
                                    }
                                    Some(0x7D) => {
                                        self.i += 1;
                                        if let Some(sh) = rt.heap.get(o).props.shape().cloned() {
                                            self.record_shape(rt, depth, sh);
                                        }
                                        return Ok(Value::Object(o));
                                    }
                                    _ => return Err(self.err(rt)),
                                }
                            }
                        }
                    } else {
                        self.prev_shapes[slot_d][0] = Some(ps);
                    }
                }
                let o = rt.new_plain_object();
                self.finish_object(rt, o, depth)
            }
            0x5B => {
                self.i += 1;
                self.ws();
                if self.s.get(self.i) == Some(&(b']' as u16)) {
                    self.i += 1;
                    let elems = rt.heap.take_array_elems();
                    let p = rt.intr.array_proto;
                    return Ok(Value::Object(rt.heap.alloc_array(p, elems, 0)));
                }
                let arr_base = self.arr_buf.len();
                let arr_start = self.i;
                let objs_start = rt.heap.objects.len();
                let mut reserved = false;
                loop {
                    let elem = match self.fast_value(rt, depth + 1) {
                        Ok(v) => v,
                        Err(e) => {
                            self.arr_buf.truncate(arr_base);
                            return Err(e);
                        }
                    };
                    self.arr_buf.push(Some(elem));
                    if !reserved && depth == 0 && self.arr_buf.len() == 64 {
                        reserved = true;
                        let consumed = (self.i - arr_start).max(1);
                        let rem_units = self.s.len().saturating_sub(self.i);
                        let est_rem = ((rem_units * 64) / consumed).min(262_144);
                        if est_rem > 64 {
                            self.arr_buf.reserve(est_rem);
                            let objs_delta = rt.heap.objects.len().saturating_sub(objs_start);
                            let est_objs = ((est_rem * objs_delta) / 64).min(524_288);
                            let free_avail = rt.heap.free_objects.len();
                            if est_objs > free_avail {
                                rt.heap.objects.reserve(est_objs - free_avail);
                            }
                        }
                    }
                    let next = self.s.get(self.i).copied();
                    let next = if matches!(next, Some(0x2C | 0x5D)) {
                        next
                    } else {
                        self.ws();
                        self.s.get(self.i).copied()
                    };
                    match next {
                        Some(0x2C) => self.i += 1,
                        Some(0x5D) => {
                            self.i += 1;
                            let len = self.arr_buf.len() - arr_base;
                            let elems = if arr_base == 0 {
                                std::mem::take(&mut self.arr_buf)
                            } else {
                                let mut elems = rt.heap.take_array_elems();
                                if elems.capacity() < len {
                                    elems.reserve_exact(len);
                                }
                                // SAFETY: moves `len` initialized `Option<Value>`s out of `self.arr_buf[arr_base..]`.
                                unsafe {
                                    std::ptr::copy_nonoverlapping(self.arr_buf.as_ptr().add(arr_base), elems.as_mut_ptr(), len);
                                    elems.set_len(len);
                                    self.arr_buf.set_len(arr_base);
                                }
                                elems
                            };
                            let p = rt.intr.array_proto;
                            return Ok(Value::Object(rt.heap.alloc_array(p, elems, len as u32)));
                        }
                        _ => {
                            self.arr_buf.truncate(arr_base);
                            return Err(self.err(rt));
                        }
                    }
                }
            }
            0x22 => Ok(Value::String(self.string(rt)?)),
            0x74 => self.lit_u16(rt, &U16_TRUE, Value::Bool(true)),
            0x66 => self.lit_u16(rt, &U16_FALSE, Value::Bool(false)),
            0x6E => self.lit_u16(rt, &U16_NULL, Value::Null),
            _ => self.number(rt),
        }
    }
    fn finish_object(&mut self, rt: &mut Runtime, o: ObjId, depth: usize) -> Result<Value, Value> {
        loop {
            self.ws();
            if self.s.get(self.i) != Some(&(b'"' as u16)) {
                return Err(self.err(rt));
            }
            let key = self.key(rt)?;
            self.ws();
            if self.s.get(self.i) != Some(&(b':' as u16)) {
                return Err(self.err(rt));
            }
            self.i += 1;
            let v = self.value(rt, depth + 1)?;
            rt.heap.get_mut(o).props.insert(key, Prop::data(v, WEC));
            self.ws();
            match self.s.get(self.i) {
                Some(0x2C) => self.i += 1,
                Some(0x7D) => {
                    self.i += 1;
                    if let Some(sh) = rt.heap.get(o).props.shape().cloned() {
                        self.record_shape(rt, depth, sh);
                    }
                    return Ok(Value::Object(o));
                }
                _ => return Err(self.err(rt)),
            }
        }
    }
}

/// InternalizeJSONProperty (§25.5.1.1).
fn internalize(rt: &mut Runtime, holder: ObjId, key: PropKey, reviver: &Value, depth: usize) -> Result<Value, Value> {
    if depth > MAX_DEPTH {
        return Err(rt.range_error("JSON nesting too deep"));
    }
    let val = rt.get_o(holder, key)?;
    if let Value::Object(o) = &val {
        let o = *o;
        if rt.is_array(&val)? {
            let len = rt.length_of(o)?;
            let mut i = 0.0;
            while i < len {
                let k = rt.index_key(i);
                let nv = internalize(rt, o, k, reviver, depth + 1)?;
                if nv.is_undefined() {
                    rt.delete(o, k)?;
                } else {
                    rt.create_data_property(o, k, nv)?;
                }
                i += 1.0;
            }
        } else {
            let keys = rt.enumerable_own_keys(o)?;
            for k in keys {
                let nv = internalize(rt, o, k, reviver, depth + 1)?;
                if nv.is_undefined() {
                    rt.delete(o, k)?;
                } else {
                    rt.create_data_property(o, k, nv)?;
                }
            }
        }
    }
    let kv = rt.key_to_value(key);
    rt.call_value(reviver, &Value::Object(holder), &[kv, val])
}

pub(crate) fn parse_text(rt: &mut Runtime, text: &JsStr) -> Result<Value, Value> {
    let mut p = Parser {
        s: text.as_slice(),
        i: 0,
        prev_shapes: std::array::from_fn(|_| [None, None]),
        val_buf: Vec::new(),
        arr_buf: Vec::new(),
    };
    let v = p.value(rt, 0)?;
    p.ws();
    if p.i < p.s.len() {
        return Err(p.err(rt));
    }
    Ok(v)
}

fn parse(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let text = rt.to_js_string(&arg(args, 0))?;
    let v = parse_text(rt, &text)?;
    let reviver = arg(args, 1);
    if rt.is_callable(&reviver) {
        let root = rt.new_plain_object();
        rt.raw_set(root, PropKey::Atom(atoms::EMPTY), v, WEC);
        return internalize(rt, root, PropKey::Atom(atoms::EMPTY), &reviver, 0);
    }
    Ok(v)
}

#[inline(always)]
fn push_u_escape(out: &mut Vec<u16>, c: u16) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let seq = [
        b'\\' as u16,
        b'u' as u16,
        HEX[((c >> 12) & 0xF) as usize] as u16,
        HEX[((c >> 8) & 0xF) as usize] as u16,
        HEX[((c >> 4) & 0xF) as usize] as u16,
        HEX[(c & 0xF) as usize] as u16,
    ];
    out.extend_from_slice(&seq);
}

/// QuoteJSONString (§25.5.2.3) with fast ASCII/BMP scan + batch unescaped-run copy.
#[inline]
pub(crate) fn quote(s: &[u16], out: &mut Vec<u16>) {
    let len = s.len();
    // Ultra-fast check for unescaped printable ASCII & BMP `< 0xD800` strings (no `"` or `\`).
    let mut i = 0;
    while i < len {
        let c = unsafe { *s.get_unchecked(i) };
        if c < 0x20 || c == 0x22 || c == 0x5C || c >= 0xD800 {
            break;
        }
        i += 1;
    }
    if i == len {
        out.reserve(len + 2);
        let cur = out.len();
        // SAFETY: reserved `len + 2` u16s at `out.as_mut_ptr().add(cur)`.
        unsafe {
            let dst = out.as_mut_ptr().add(cur);
            dst.write(b'"' as u16);
            std::ptr::copy_nonoverlapping(s.as_ptr(), dst.add(1), len);
            dst.add(1 + len).write(b'"' as u16);
            out.set_len(cur + len + 2);
        }
        return;
    }
    out.reserve(len + 6);
    out.push(b'"' as u16);
    let mut run = 0;
    while i < len {
        let c = unsafe { *s.get_unchecked(i) };
        if c >= 0x20 && c != 0x22 && c != 0x5C && !(0xD800..=0xDFFF).contains(&c) {
            i += 1;
            continue;
        }
        if i > run {
            out.extend_from_slice(&s[run..i]);
        }
        match c {
            8 => out.extend_from_slice(&[b'\\' as u16, b'b' as u16]),
            9 => out.extend_from_slice(&[b'\\' as u16, b't' as u16]),
            10 => out.extend_from_slice(&[b'\\' as u16, b'n' as u16]),
            12 => out.extend_from_slice(&[b'\\' as u16, b'f' as u16]),
            13 => out.extend_from_slice(&[b'\\' as u16, b'r' as u16]),
            0x22 => out.extend_from_slice(&[b'\\' as u16, b'"' as u16]),
            0x5C => out.extend_from_slice(&[b'\\' as u16, b'\\' as u16]),
            c if c < 0x20 => push_u_escape(out, c),
            0xD800..=0xDBFF => {
                // Paired surrogates pass through; lone ones are escaped.
                if i + 1 < len && (0xDC00..0xE000).contains(&s[i + 1]) {
                    out.push(c);
                    out.push(s[i + 1]);
                    i += 1;
                } else {
                    push_u_escape(out, c);
                }
            }
            0xDC00..=0xDFFF => push_u_escape(out, c),
            _ => unreachable!(),
        }
        i += 1;
        run = i;
    }
    if len > run {
        out.extend_from_slice(&s[run..len]);
    }
    out.push(b'"' as u16);
}

thread_local! {
    /// Recycled ASCII byte buffer for `JSON.stringify` (avoids repeated OS `mmap`/page-faults).
    static JSON_SER_BUF: std::cell::Cell<Vec<u8>> = const { std::cell::Cell::new(Vec::new()) };
}

/// Widens an ASCII byte slice to a `Vec<u16>` using SSE2 (16 bytes -> 16 u16s per iteration).
#[inline]
fn widen_ascii_to_u16(bytes: &[u8]) -> Vec<u16> {
    let len = bytes.len();
    let mut out: Vec<u16> = JsStr::take_large_u16_buf(len);
    let mut i = 0usize;
    #[cfg(target_arch = "x86_64")]
    // SAFETY: x86_64 guarantees SSE2; `out` has capacity `len`.
    unsafe {
        use std::arch::x86_64::{__m128i, _mm_loadu_si128, _mm_setzero_si128, _mm_storeu_si128, _mm_unpackhi_epi8, _mm_unpacklo_epi8};
        let zero = _mm_setzero_si128();
        let src = bytes.as_ptr();
        let dst = out.as_mut_ptr();
        while i + 16 <= len {
            let v = _mm_loadu_si128(src.add(i) as *const __m128i);
            let lo = _mm_unpacklo_epi8(v, zero);
            let hi = _mm_unpackhi_epi8(v, zero);
            _mm_storeu_si128(dst.add(i) as *mut __m128i, lo);
            _mm_storeu_si128(dst.add(i + 8) as *mut __m128i, hi);
            i += 16;
        }
        while i < len {
            *dst.add(i) = *src.add(i) as u16;
            i += 1;
        }
        out.set_len(len);
    }
    #[cfg(not(target_arch = "x86_64"))]
    // SAFETY: `out` has capacity `len`.
    unsafe {
        let src = bytes.as_ptr();
        let dst = out.as_mut_ptr();
        while i < len {
            *dst.add(i) = *src.add(i) as u16;
            i += 1;
        }
        out.set_len(len);
    }
    out
}

enum OutBuf {
    Ascii(Vec<u8>),
    Utf16(Vec<u16>),
}

impl OutBuf {
    #[inline(always)]
    fn len(&self) -> usize {
        match self {
            OutBuf::Ascii(b) => b.len(),
            OutBuf::Utf16(u) => u.len(),
        }
    }
    #[inline(always)]
    fn truncate(&mut self, n: usize) {
        match self {
            OutBuf::Ascii(b) => b.truncate(n),
            OutBuf::Utf16(u) => u.truncate(n),
        }
    }
    #[inline(always)]
    fn reserve(&mut self, add: usize) {
        match self {
            OutBuf::Ascii(b) => b.reserve(add),
            OutBuf::Utf16(u) => u.reserve(add),
        }
    }
    #[inline(always)]
    fn push_ascii(&mut self, byte: u8) {
        match self {
            OutBuf::Ascii(b) => b.push(byte),
            OutBuf::Utf16(u) => u.push(byte as u16),
        }
    }
    #[inline(always)]
    fn extend_ascii(&mut self, bytes: &[u8]) {
        match self {
            OutBuf::Ascii(b) => b.extend_from_slice(bytes),
            OutBuf::Utf16(u) => {
                u.reserve(bytes.len());
                for &c in bytes {
                    u.push(c as u16);
                }
            }
        }
    }
    #[cold]
    #[inline(never)]
    fn widen_to_utf16(&mut self) -> &mut Vec<u16> {
        if let OutBuf::Ascii(b) = self {
            let u = widen_ascii_to_u16(b);
            *self = OutBuf::Utf16(u);
        }
        match self {
            OutBuf::Utf16(u) => u,
            OutBuf::Ascii(_) => unreachable!(),
        }
    }
    #[inline]
    fn extend_u16(&mut self, s: &[u16]) {
        match self {
            OutBuf::Utf16(u) => u.extend_from_slice(s),
            OutBuf::Ascii(b) => {
                if s.iter().all(|&c| c < 0x80) {
                    b.reserve(s.len());
                    for &c in s {
                        b.push(c as u8);
                    }
                } else {
                    let u = self.widen_to_utf16();
                    u.extend_from_slice(s);
                }
            }
        }
    }
    #[inline]
    fn into_js_str(self) -> JsStr {
        match self {
            OutBuf::Ascii(mut b) => {
                let s = JsStr::from_vec_buf(widen_ascii_to_u16(&b));
                if (4096..=2_097_152).contains(&b.capacity()) {
                    b.clear();
                    let _ = JSON_SER_BUF.try_with(|c| c.set(b));
                }
                s
            }
            OutBuf::Utf16(u) => JsStr::from_vec_buf(u),
        }
    }
}

#[inline(always)]
fn push_u_escape_ascii(out: &mut Vec<u8>, c: u8) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let seq = [
        b'\\',
        b'u',
        b'0',
        b'0',
        HEX[((c >> 4) & 0xF) as usize],
        HEX[(c & 0xF) as usize],
    ];
    out.extend_from_slice(&seq);
}

/// Quotes `s` into ASCII buffer `b`, returning `true` on success or `false` (rewinding `b` to
/// its original length) if any code unit `>= 0x80` requires widening to UTF-16.
#[inline]
fn quote_ascii_try(s: &[u16], b: &mut Vec<u8>) -> bool {
    let len = s.len();
    if len == 1 {
        // SAFETY: `len == 1`.
        let c = unsafe { *s.get_unchecked(0) };
        if c >= 0x20 && c < 0x80 && c != 0x22 && c != 0x5C {
            b.extend_from_slice(&[b'"', c as u8, b'"']);
            return true;
        }
    }
    let start_len = b.len();
    b.reserve(len + 2);
    b.push(b'"');
    let mut i = 0usize;
    // Fast path: copy printable ASCII (`0x20..=0x7F`, not `"` or `\`) straight into `b`.
    #[cfg(target_arch = "x86_64")]
    if len >= 8 {
        use std::arch::x86_64::{
            __m128i, _mm_and_si128, _mm_andnot_si128, _mm_cmpeq_epi16, _mm_cmplt_epi16, _mm_loadu_si128,
            _mm_movemask_epi8, _mm_or_si128, _mm_packus_epi16, _mm_set1_epi16, _mm_setzero_si128, _mm_storel_epi64,
        };
        // SAFETY: `b` has at least `len + 1` spare bytes after the opening `"`, and `i + 8 <= len`.
        unsafe {
            let zero = _mm_setzero_si128();
            let all_ones = _mm_set1_epi16(-1);
            let hi_mask = _mm_set1_epi16(0xFF80u16 as i16);
            let sp = _mm_set1_epi16(0x20);
            let qt = _mm_set1_epi16(0x22);
            let bs = _mm_set1_epi16(0x5C);
            let src = s.as_ptr();
            let dst = b.as_mut_ptr().add(start_len + 1);
            while i + 8 <= len {
                let v = _mm_loadu_si128(src.add(i) as *const __m128i);
                let non_ascii = _mm_andnot_si128(_mm_cmpeq_epi16(_mm_and_si128(v, hi_mask), zero), all_ones);
                let bad = _mm_or_si128(
                    _mm_or_si128(_mm_cmplt_epi16(v, sp), non_ascii),
                    _mm_or_si128(_mm_cmpeq_epi16(v, qt), _mm_cmpeq_epi16(v, bs)),
                );
                if _mm_movemask_epi8(bad) != 0 {
                    break;
                }
                let packed = _mm_packus_epi16(v, v);
                _mm_storel_epi64(dst.add(i) as *mut __m128i, packed);
                i += 8;
            }
            if i == len {
                *dst.add(len) = b'"';
                b.set_len(start_len + len + 2);
                return true;
            }
            b.set_len(start_len + 1 + i);
        }
    }
    if len < 8 {
        // Fast unescaped ASCII path for short strings (`len < 8`) without per-byte capacity checks.
        // SAFETY: `b` has at least `len + 1` spare bytes after the opening `"`.
        unsafe {
            let src = s.as_ptr();
            let dst = b.as_mut_ptr().add(start_len + 1);
            while i < len {
                let c = *src.add(i);
                if c >= 0x20 && c < 0x80 && c != 0x22 && c != 0x5C {
                    *dst.add(i) = c as u8;
                    i += 1;
                } else {
                    break;
                }
            }
            b.set_len(start_len + 1 + i);
            if i == len {
                *dst.add(len) = b'"';
                b.set_len(start_len + len + 2);
                return true;
            }
        }
    }
    while i < len {
        // SAFETY: `i < len == s.len()`.
        let c = unsafe { *s.get_unchecked(i) };
        if c >= 0x20 && c < 0x80 && c != 0x22 && c != 0x5C {
            b.push(c as u8);
            i += 1;
            continue;
        }
        if c >= 0x80 {
            b.truncate(start_len);
            return false;
        }
        match c as u8 {
            8 => b.extend_from_slice(b"\\b"),
            9 => b.extend_from_slice(b"\\t"),
            10 => b.extend_from_slice(b"\\n"),
            12 => b.extend_from_slice(b"\\f"),
            13 => b.extend_from_slice(b"\\r"),
            0x22 => b.extend_from_slice(b"\\\""),
            0x5C => b.extend_from_slice(b"\\\\"),
            ctrl => push_u_escape_ascii(b, ctrl),
        }
        i += 1;
    }
    b.push(b'"');
    true
}

/// QuoteJSONString (§25.5.2.3) directly into `OutBuf`:
/// - In `OutBuf::Ascii`, scans & packs printable ASCII (`0x20..=0x7F`, excluding `"` and `\`)
///   8 UTF-16 code units at a time with SSE2; handles ASCII escapes in-place; on any code unit
///   `>= 0x80`, rewinds to before the opening quote, widens once to `OutBuf::Utf16`, and delegates
///   to `quote()`.
#[inline]
fn quote_out(s: &[u16], out: &mut OutBuf) {
    match out {
        OutBuf::Utf16(u) => quote(s, u),
        OutBuf::Ascii(b) => {
            if !quote_ascii_try(s, b) {
                let u = out.widen_to_utf16();
                quote(s, u);
            }
        }
    }
}

struct CachedShapeKeys {
    /// All pre-quoted `"key":` sequences packed contiguously in one UTF-16 buffer.
    buf: Vec<u16>,
    /// Pre-quoted ASCII `"key":` buffer when every key in the shape is ASCII (1 byte per char).
    buf_ascii: Option<Vec<u8>>,
    /// `(slot_idx, start, end)` into `buf` (and `buf_ascii` when `Some`) for each `PropKey::Atom`.
    entries: Vec<(usize, u32, u32)>,
}

impl CachedShapeKeys {
    #[inline(always)]
    fn write_key(&self, out: &mut OutBuf, start: u32, end: u32, any: bool) {
        let s = start as usize + usize::from(!any);
        let e = end as usize;
        match (&self.buf_ascii, out) {
            (Some(ab), OutBuf::Ascii(b)) => b.extend_from_slice(&ab[s..e]),
            (_, out) => out.extend_u16(&self.buf[s..e]),
        }
    }
}

struct CachedShape {
    /// Raw pointer to `Shape` (valid for the duration of `stringify` because shapes in the
    /// object graph stay live; cleared if we ever fall back to `ser_prop` where JS can run).
    ptr: usize,
    /// `true` iff this shape has no `toJSON` key and no `PropKey::Index` keys.
    ok: bool,
    keys: Rc<CachedShapeKeys>,
}

struct Ser {
    replacer: Option<Value>,
    allow: Option<Vec<PropKey>>,
    gap: Vec<u16>,
    stack: Vec<ObjId>,
    out: OutBuf,
    /// True when `replacer == None`, `allow == None`, `gap.is_empty()`, and
    /// `Object.prototype` / `Array.prototype` have no `toJSON` or host hooks.
    fast_protos: bool,
    /// Small MRU cache of recently serialized shapes with pre-quoted key slices.
    shape_cache: Vec<CachedShape>,
}

const U16_NULL: [u16; 4] = [b'n' as u16, b'u' as u16, b'l' as u16, b'l' as u16];
const U16_TRUE: [u16; 4] = [b't' as u16, b'r' as u16, b'u' as u16, b'e' as u16];
const U16_FALSE: [u16; 5] = [b'f' as u16, b'a' as u16, b'l' as u16, b's' as u16, b'e' as u16];

/// Two-digit lookup table for fast integer-to-UTF-16 / ASCII formatting.
const DEC2: &[u8; 200] = b"\
0001020304050607080910111213141516171819\
2021222324252627282930313233343536373839\
4041424344454647484950515253545556575859\
6061626364656667686970717273747576777879\
8081828384858687888990919293949596979899";

#[inline(always)]
fn push_u32_ascii(out: &mut Vec<u8>, mut v: u32) {
    if v < 10 {
        out.push(b'0' + v as u8);
        return;
    }
    if v < 100 {
        let d = (v as usize) * 2;
        out.push(DEC2[d]);
        out.push(DEC2[d + 1]);
        return;
    }
    let mut buf = [0u8; 10];
    let mut i = 10usize;
    while v >= 100 {
        let rem = ((v % 100) as usize) * 2;
        v /= 100;
        i -= 2;
        buf[i] = DEC2[rem];
        buf[i + 1] = DEC2[rem + 1];
    }
    if v >= 10 {
        let rem = (v as usize) * 2;
        i -= 2;
        buf[i] = DEC2[rem];
        buf[i + 1] = DEC2[rem + 1];
    } else {
        i -= 1;
        buf[i] = b'0' + v as u8;
    }
    out.extend_from_slice(&buf[i..]);
}

#[inline(always)]
fn push_u32_u16(out: &mut Vec<u16>, mut v: u32) {
    if v < 10 {
        out.push((b'0' + v as u8) as u16);
        return;
    }
    if v < 100 {
        let d = (v as usize) * 2;
        out.push(DEC2[d] as u16);
        out.push(DEC2[d + 1] as u16);
        return;
    }
    let mut buf = [0u16; 10];
    let mut i = 10usize;
    while v >= 100 {
        let rem = ((v % 100) as usize) * 2;
        v /= 100;
        i -= 2;
        buf[i] = DEC2[rem] as u16;
        buf[i + 1] = DEC2[rem + 1] as u16;
    }
    if v >= 10 {
        let rem = (v as usize) * 2;
        i -= 2;
        buf[i] = DEC2[rem] as u16;
        buf[i + 1] = DEC2[rem + 1] as u16;
    } else {
        i -= 1;
        buf[i] = (b'0' + v as u8) as u16;
    }
    out.extend_from_slice(&buf[i..]);
}

fn check_fast_protos(rt: &Runtime) -> bool {
    let op = rt.intr.object_proto;
    let ap = rt.intr.array_proto;
    let fp = rt.intr.function_proto;
    let op_obj = rt.heap.get(op);
    let ap_obj = rt.heap.get(ap);
    let fp_obj = rt.heap.get(fp);
    let tj = PropKey::Atom(atoms::TO_JSON);
    op_obj.proto.is_none()
        && !op_obj.has_host_hooks
        && !matches!(op_obj.kind, Kind::Proxy(_))
        && !op_obj.props.contains(tj)
        && ap_obj.proto == Some(op)
        && !ap_obj.has_host_hooks
        && !matches!(ap_obj.kind, Kind::Proxy(_))
        && !ap_obj.props.contains(tj)
        && fp_obj.proto == Some(op)
        && !fp_obj.has_host_hooks
        && !matches!(fp_obj.kind, Kind::Proxy(_))
        && !fp_obj.props.contains(tj)
}

#[inline]
fn ser_num_fast(out: &mut OutBuf, n: f64) {
    if !n.is_finite() {
        out.extend_ascii(b"null");
        return;
    }
    match out {
        OutBuf::Ascii(b) => {
            if n >= 0.0 && n < 4_294_967_296.0 {
                let u = n as u32;
                if u as f64 == n {
                    push_u32_ascii(b, u);
                    return;
                }
            }
            if crate::numconv::push_int_bytes(n, b) {
                return;
            }
            crate::numconv::push_nonint_finite_bytes(n, b);
        }
        OutBuf::Utf16(u_out) => {
            if n >= 0.0 && n < 4_294_967_296.0 {
                let u = n as u32;
                if u as f64 == n {
                    push_u32_u16(u_out, u);
                    return;
                }
            }
            if let Some((digits, i)) = crate::numconv::int_units(n) {
                u_out.extend_from_slice(&digits[i..]);
                return;
            }
            crate::numconv::push_num_units(n, u_out);
        }
    }
}

/// Look up or populate `s.shape_cache` for `sh`, returning its index in `s.shape_cache`.
#[inline]
fn cache_shape_idx(rt: &Runtime, s: &mut Ser, sh: &Shape) -> usize {
    let ptr = sh as *const Shape as usize;
    for (ci, entry) in s.shape_cache.iter().enumerate() {
        if entry.ptr == ptr {
            return ci;
        }
    }
    let mut ok = true;
    let mut buf = Vec::with_capacity(sh.len() * 12);
    let mut entries = Vec::with_capacity(sh.len());
    for (idx, k) in sh.keys().iter().enumerate() {
        match *k {
            PropKey::Atom(a) => {
                if a == atoms::TO_JSON {
                    ok = false;
                    break;
                }
                let raw = rt.interner.get(a).as_slice();
                let start = buf.len() as u32;
                buf.push(b',' as u16);
                quote(raw, &mut buf);
                buf.push(b':' as u16);
                let end = buf.len() as u32;
                entries.push((idx, start, end));
            }
            PropKey::Sym(_) => {}
            PropKey::Index(_) => {
                ok = false;
                break;
            }
        }
    }
    let buf_ascii = if ok && buf.iter().all(|&c| c < 0x80) {
        Some(buf.iter().map(|&c| c as u8).collect())
    } else {
        None
    };
    if s.shape_cache.len() >= 16 {
        s.shape_cache.pop();
    }
    let ci = s.shape_cache.len();
    s.shape_cache.push(CachedShape { ptr, ok, keys: Rc::new(CachedShapeKeys { buf, buf_ascii, entries }) });
    ci
}

/// Fast path for `JSON.stringify(value)` with no replacer, allow-list, or gap.
/// Handles primitives, plain dense arrays, and plain shaped objects directly without
/// `get_v`, `toJSON` prototype walks, `enumerable_own_keys` allocations, or `Value::clone()`.
/// Falls back cleanly to `ser_prop` for any exotic/custom object (re-checking `fast_protos` afterwards).
fn ser_fast_val(rt: &mut Runtime, s: &mut Ser, holder: &Value, key: PropKey, value: &Value) -> Result<bool, Value> {
    match value {
        Value::Null => {
            s.out.extend_ascii(b"null");
            Ok(true)
        }
        Value::Bool(b) => {
            s.out.extend_ascii(if *b { b"true" } else { b"false" });
            Ok(true)
        }
        Value::Number(n) => {
            ser_num_fast(&mut s.out, *n);
            Ok(true)
        }
        Value::String(st) => {
            quote_out(st.as_slice(), &mut s.out);
            Ok(true)
        }
        Value::Undefined | Value::Symbol(_) => Ok(false),
        Value::BigInt(_) => {
            s.fast_protos = false;
            s.shape_cache.clear();
            ser_prop(rt, s, holder, key)
        }
        Value::Object(o) => ser_fast_obj(rt, s, holder, key, *o),
    }
}

/// Inline leaf-object ASCII serializer for elements of a dense array (`ser_fast_obj` `fast_kind == 1`):
/// avoids recursive `ser_fast_obj` dispatch, repeated `cache_shape_idx`, `s.stack` push/pop, and double `heap.get`.
/// Returns `true` if `co` was completely serialized, or `false` (leaving `s.out` unchanged) to fall back.
#[inline(always)]
fn try_ser_leaf_shaped_ascii(
    rt: &Runtime,
    s: &mut Ser,
    parent: ObjId,
    co: ObjId,
    ap: ObjId,
    ci: usize,
) -> bool {
    let OutBuf::Ascii(b) = &mut s.out else {
        return false;
    };
    let keys = &s.shape_cache[ci].keys;
    let Some(ab) = keys.buf_ascii.as_deref() else {
        return false;
    };
    let Some((_, vals)) = rt.heap.get(co).props.shaped_vals() else {
        return false;
    };
    let saved_obj = b.len();
    b.reserve(ab.len() + 64);
    b.push(b'{');
    let mut any = false;
    for &(slot_idx, qstart, qend) in &keys.entries {
        let Some(Prop { slot: Slot::Data(v), flags }) = vals.get(slot_idx) else {
            continue;
        };
        if (*flags & E) == 0 {
            continue;
        }
        let ks = qstart as usize + usize::from(!any);
        let ke = qend as usize;
        match v {
            Value::Undefined | Value::Symbol(_) => {}
            Value::String(st) => {
                b.extend_from_slice(&ab[ks..ke]);
                if !quote_ascii_try(st.as_slice(), b) {
                    b.truncate(saved_obj);
                    return false;
                }
                any = true;
            }
            Value::Number(n) => {
                b.extend_from_slice(&ab[ks..ke]);
                if !n.is_finite() {
                    b.extend_from_slice(b"null");
                } else if *n >= 0.0 && *n < 4_294_967_296.0 && (*n as u32) as f64 == *n {
                    push_u32_ascii(b, *n as u32);
                } else if !crate::numconv::push_int_bytes(*n, b) {
                    crate::numconv::push_nonint_finite_bytes(*n, b);
                }
                any = true;
            }
            Value::Bool(bv) => {
                b.extend_from_slice(&ab[ks..ke]);
                b.extend_from_slice(if *bv { b"true" } else { b"false" });
                any = true;
            }
            Value::Null => {
                b.extend_from_slice(&ab[ks..ke]);
                b.extend_from_slice(b"null");
                any = true;
            }
            Value::Object(child) => {
                let cobj = rt.heap.get(*child);
                if *child != co
                    && (if s.stack.len() == 1 { *child != parent } else { !s.stack.contains(child) })
                    && cobj.proto == Some(ap)
                    && !cobj.has_host_hooks
                    && cobj.props.is_empty()
                {
                    if let Kind::Array(a) = &cobj.kind {
                        if a.sparse == 0 && a.elems.len() == a.len as usize {
                            b.extend_from_slice(&ab[ks..ke]);
                            b.push(b'[');
                            for (aei, elem) in a.elems.iter().enumerate() {
                                if aei > 0 {
                                    b.push(b',');
                                }
                                match elem {
                                    Some(Value::String(st)) => {
                                        if !quote_ascii_try(st.as_slice(), b) {
                                            b.truncate(saved_obj);
                                            return false;
                                        }
                                    }
                                    Some(Value::Number(n)) => {
                                        if !n.is_finite() {
                                            b.extend_from_slice(b"null");
                                        } else if *n >= 0.0 && *n < 4_294_967_296.0 && (*n as u32) as f64 == *n {
                                            push_u32_ascii(b, *n as u32);
                                        } else if !crate::numconv::push_int_bytes(*n, b) {
                                            crate::numconv::push_nonint_finite_bytes(*n, b);
                                        }
                                    }
                                    Some(Value::Bool(bv)) => {
                                        b.extend_from_slice(if *bv { b"true" } else { b"false" });
                                    }
                                    Some(Value::Null | Value::Undefined | Value::Symbol(_)) => {
                                        b.extend_from_slice(b"null");
                                    }
                                    _ => {
                                        b.truncate(saved_obj);
                                        return false;
                                    }
                                }
                            }
                            b.push(b']');
                            any = true;
                            continue;
                        }
                    }
                } else if cobj.is_callable()
                    && cobj.proto == Some(rt.intr.function_proto)
                    && !cobj.has_host_hooks
                    && !cobj.props.contains(PropKey::Atom(atoms::TO_JSON))
                {
                    continue;
                }
                b.truncate(saved_obj);
                return false;
            }
            Value::BigInt(_) => {
                b.truncate(saved_obj);
                return false;
            }
        }
    }
    b.push(b'}');
    true
}

fn ser_fast_obj(rt: &mut Runtime, s: &mut Ser, holder: &Value, key: PropKey, o: ObjId) -> Result<bool, Value> {
    let op = rt.intr.object_proto;
    let ap = rt.intr.array_proto;
    // Classify object: 0 = fallback, 1 = plain dense array, 2 = plain shaped object (with cache idx), 3 = empty object
    let mut shape_ci = 0usize;
    let fast_kind: u8 = if s.fast_protos {
        let obj = rt.heap.get(o);
        if obj.has_host_hooks {
            0
        } else {
            match &obj.kind {
                Kind::Array(a)
                    if obj.proto == Some(ap)
                        && obj.props.is_empty()
                        && a.sparse == 0
                        && a.elems.len() == a.len as usize =>
                {
                    1
                }
                Kind::Ordinary if obj.proto == Some(op) => {
                    if let Some((sh, vals)) = obj.props.shaped_vals() {
                        if sh.all_writable_data() || vals.iter().all(|p| matches!(p.slot, Slot::Data(_))) {
                            // Lookup/build pre-quoted shape entry (borrows `rt` immutably).
                            let sh_ptr = Rc::as_ptr(sh);
                            // SAFETY: `sh_ptr` is alive in `rt.heap` for the duration of this borrow.
                            let ci = cache_shape_idx(rt, s, unsafe { &*sh_ptr });
                            if s.shape_cache[ci].ok {
                                shape_ci = ci;
                                2
                            } else {
                                0
                            }
                        } else {
                            0
                        }
                    } else if obj.props.is_empty() {
                        3
                    } else {
                        0
                    }
                }
                _ => 0,
            }
        }
    } else {
        0
    };
    if fast_kind == 0 {
        // Arbitrary object (could have `toJSON`, getters, Proxy, etc. which might mutate protos/shapes).
        let r = ser_prop(rt, s, holder, key);
        s.shape_cache.clear();
        s.fast_protos = check_fast_protos(rt);
        return r;
    }
    if s.stack.contains(&o) {
        return Err(rt.type_error("Converting circular structure to JSON"));
    }
    if s.stack.len() > MAX_DEPTH {
        return Err(rt.range_error("JSON nesting too deep"));
    }
    if fast_kind == 3 {
        s.out.extend_ascii(b"{}");
        return Ok(true);
    }
    s.stack.push(o);
    if fast_kind == 1 {
        // Plain dense Array: inline primitives and leaf shaped objects directly without recursion.
        s.out.push_ascii(b'[');
        let len = match &rt.heap.get(o).kind {
            Kind::Array(a) => a.len as usize,
            _ => 0,
        };
        let mut last_sh_ptr: usize = 0;
        let mut last_ci: usize = 0;
        for i in 0..len {
            if i > 0 {
                s.out.push_ascii(b',');
            }
            // Borrow element directly from heap; only extract `ObjId` or non-fast case if needed.
            enum ElemAction {
                Done,
                Obj(ObjId),
                Hole,
                Fallback,
            }
            let action = match &rt.heap.get(o).kind {
                Kind::Array(a) => match a.elems.get(i) {
                    Some(Some(Value::String(st))) => {
                        quote_out(st.as_slice(), &mut s.out);
                        ElemAction::Done
                    }
                    Some(Some(Value::Number(n))) => {
                        ser_num_fast(&mut s.out, *n);
                        ElemAction::Done
                    }
                    Some(Some(Value::Bool(b))) => {
                        s.out.extend_ascii(if *b { b"true" } else { b"false" });
                        ElemAction::Done
                    }
                    Some(Some(Value::Null | Value::Undefined | Value::Symbol(_))) => {
                        s.out.extend_ascii(b"null");
                        ElemAction::Done
                    }
                    Some(Some(Value::Object(co))) => ElemAction::Obj(*co),
                    Some(Some(Value::BigInt(_))) => ElemAction::Fallback,
                    _ => ElemAction::Hole,
                },
                _ => ElemAction::Hole,
            };
            match action {
                ElemAction::Done => {}
                ElemAction::Obj(co) => {
                    let mut serialized = false;
                    if s.fast_protos
                        && matches!(&s.out, OutBuf::Ascii(_))
                        && s.stack.len() + 1 < MAX_DEPTH
                        && (if s.stack.len() == 1 { co != o } else { !s.stack.contains(&co) })
                    {
                        let ci_opt = {
                            let cobj = rt.heap.get(co);
                            if !cobj.has_host_hooks && matches!(cobj.kind, Kind::Ordinary) && cobj.proto == Some(op) {
                                if let Some((sh, _)) = cobj.props.shaped_vals() {
                                    let sh_raw = Rc::as_ptr(sh);
                                    let sh_ptr = sh_raw as usize;
                                    if sh_ptr == last_sh_ptr && sh_ptr != 0 {
                                        Some(last_ci)
                                    } else if sh.all_writable_data() {
                                        // SAFETY: `sh_raw` is alive in `rt.heap` during this immutable borrow.
                                        let ci = cache_shape_idx(rt, s, unsafe { &*sh_raw });
                                        if s.shape_cache[ci].ok {
                                            last_sh_ptr = sh_ptr;
                                            last_ci = ci;
                                            Some(ci)
                                        } else {
                                            None
                                        }
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        };
                        if let Some(ci) = ci_opt {
                            serialized = try_ser_leaf_shaped_ascii(rt, s, o, co, ap, ci);
                        }
                    }
                    if !serialized {
                        if !ser_fast_obj(rt, s, &Value::Object(o), PropKey::Index(i as u32), co)? {
                            s.out.extend_ascii(b"null");
                        }
                        last_sh_ptr = 0;
                    }
                }
                ElemAction::Hole | ElemAction::Fallback => {
                    if !ser_prop(rt, s, &Value::Object(o), PropKey::Index(i as u32))? {
                        s.out.extend_ascii(b"null");
                    }
                    s.shape_cache.clear();
                    s.fast_protos = check_fast_protos(rt);
                    last_sh_ptr = 0;
                }
            }
        }
        s.out.push_ascii(b']');
    } else {
        // Plain shaped Ordinary object with cached pre-quoted `,"key":` prefixes:
        // zero `Rc<Shape>` / `Rc<CachedShapeKeys>` clone and single `rt.heap.get(o)` for leaf objects!
        s.out.push_ascii(b'{');
        let mut any = false;
        let mut resume_idx: Option<usize> = None;
        {
            let keys = &s.shape_cache[shape_ci].keys;
            let vals = rt.heap.get(o).props.shaped_vals().map(|(_, v)| v).unwrap_or(&[]);
            if let (Some(ab), OutBuf::Ascii(b)) = (&keys.buf_ascii, &mut s.out) {
                // Specialized ASCII-only loop: eliminates `OutBuf` enum dispatch per key/value and
                // serializes leaf primitive arrays in a single pass.
                for (ei, &(slot_idx, qstart, qend)) in keys.entries.iter().enumerate() {
                    let Some(Prop { slot: Slot::Data(v), flags }) = vals.get(slot_idx) else {
                        continue;
                    };
                    if (*flags & E) == 0 {
                        continue;
                    }
                    let ks = qstart as usize + usize::from(!any);
                    let ke = qend as usize;
                    match v {
                        Value::Undefined | Value::Symbol(_) => {}
                        Value::String(st) => {
                            let saved = b.len();
                            b.extend_from_slice(&ab[ks..ke]);
                            if !quote_ascii_try(st.as_slice(), b) {
                                b.truncate(saved);
                                resume_idx = Some(ei);
                                break;
                            }
                            any = true;
                        }
                        Value::Number(n) => {
                            b.extend_from_slice(&ab[ks..ke]);
                            if !n.is_finite() {
                                b.extend_from_slice(b"null");
                            } else if *n >= 0.0 && *n < 4_294_967_296.0 && (*n as u32) as f64 == *n {
                                push_u32_ascii(b, *n as u32);
                            } else if !crate::numconv::push_int_bytes(*n, b) {
                                crate::numconv::push_nonint_finite_bytes(*n, b);
                            }
                            any = true;
                        }
                        Value::Bool(bv) => {
                            b.extend_from_slice(&ab[ks..ke]);
                            b.extend_from_slice(if *bv { b"true" } else { b"false" });
                            any = true;
                        }
                        Value::Null => {
                            b.extend_from_slice(&ab[ks..ke]);
                            b.extend_from_slice(b"null");
                            any = true;
                        }
                        Value::Object(co) => {
                            let cobj = rt.heap.get(*co);
                            if s.fast_protos
                                && cobj.proto == Some(ap)
                                && !cobj.has_host_hooks
                                && cobj.props.is_empty()
                                && s.stack.len() < MAX_DEPTH
                            {
                                if let Kind::Array(a) = &cobj.kind {
                                    if a.sparse == 0 && a.elems.len() == a.len as usize {
                                        let saved = b.len();
                                        b.extend_from_slice(&ab[ks..ke]);
                                        b.push(b'[');
                                        let mut arr_ok = true;
                                        for (aei, elem) in a.elems.iter().enumerate() {
                                            if aei > 0 {
                                                b.push(b',');
                                            }
                                            match elem {
                                                Some(Value::String(st)) => {
                                                    if !quote_ascii_try(st.as_slice(), b) {
                                                        arr_ok = false;
                                                        break;
                                                    }
                                                }
                                                Some(Value::Number(n)) => {
                                                    if !n.is_finite() {
                                                        b.extend_from_slice(b"null");
                                                    } else if *n >= 0.0 && *n < 4_294_967_296.0 && (*n as u32) as f64 == *n {
                                                        push_u32_ascii(b, *n as u32);
                                                    } else if !crate::numconv::push_int_bytes(*n, b) {
                                                        crate::numconv::push_nonint_finite_bytes(*n, b);
                                                    }
                                                }
                                                Some(Value::Bool(bv)) => {
                                                    b.extend_from_slice(if *bv { b"true" } else { b"false" });
                                                }
                                                Some(Value::Null | Value::Undefined | Value::Symbol(_)) => {
                                                    b.extend_from_slice(b"null");
                                                }
                                                _ => {
                                                    arr_ok = false;
                                                    break;
                                                }
                                            }
                                        }
                                        if arr_ok {
                                            b.push(b']');
                                            any = true;
                                            continue;
                                        }
                                        b.truncate(saved);
                                    }
                                }
                            } else if cobj.is_callable()
                                && cobj.proto == Some(rt.intr.function_proto)
                                && !cobj.has_host_hooks
                                && !cobj.props.contains(PropKey::Atom(atoms::TO_JSON))
                            {
                                continue;
                            }
                            resume_idx = Some(ei);
                            break;
                        }
                        Value::BigInt(_) => {
                            resume_idx = Some(ei);
                            break;
                        }
                    }
                }
            } else {
                for (ei, &(slot_idx, qstart, qend)) in keys.entries.iter().enumerate() {
                    let Some(Prop { slot: Slot::Data(v), flags }) = vals.get(slot_idx) else {
                        continue;
                    };
                    if (*flags & E) == 0 {
                        continue;
                    }
                    match v {
                        Value::Undefined | Value::Symbol(_) => {}
                        Value::String(st) => {
                            keys.write_key(&mut s.out, qstart, qend, any);
                            quote_out(st.as_slice(), &mut s.out);
                            any = true;
                        }
                        Value::Number(n) => {
                            keys.write_key(&mut s.out, qstart, qend, any);
                            ser_num_fast(&mut s.out, *n);
                            any = true;
                        }
                        Value::Bool(b) => {
                            keys.write_key(&mut s.out, qstart, qend, any);
                            s.out.extend_ascii(if *b { b"true" } else { b"false" });
                            any = true;
                        }
                        Value::Null => {
                            keys.write_key(&mut s.out, qstart, qend, any);
                            s.out.extend_ascii(b"null");
                            any = true;
                        }
                        Value::Object(co) => {
                            let cobj = rt.heap.get(*co);
                            if s.fast_protos
                                && cobj.proto == Some(ap)
                                && !cobj.has_host_hooks
                                && cobj.props.is_empty()
                                && s.stack.len() < MAX_DEPTH
                            {
                                if let Kind::Array(a) = &cobj.kind {
                                    if a.sparse == 0
                                        && a.elems.len() == a.len as usize
                                        && a.elems.iter().all(|e| {
                                            matches!(
                                                e,
                                                Some(
                                                    Value::String(_)
                                                        | Value::Number(_)
                                                        | Value::Bool(_)
                                                        | Value::Null
                                                        | Value::Undefined
                                                        | Value::Symbol(_)
                                                )
                                            )
                                        })
                                    {
                                        keys.write_key(&mut s.out, qstart, qend, any);
                                        s.out.push_ascii(b'[');
                                        for (aei, elem) in a.elems.iter().enumerate() {
                                            if aei > 0 {
                                                s.out.push_ascii(b',');
                                            }
                                            match elem {
                                                Some(Value::String(st)) => quote_out(st.as_slice(), &mut s.out),
                                                Some(Value::Number(n)) => ser_num_fast(&mut s.out, *n),
                                                Some(Value::Bool(b)) => s.out.extend_ascii(if *b { b"true" } else { b"false" }),
                                                _ => s.out.extend_ascii(b"null"),
                                            }
                                        }
                                        s.out.push_ascii(b']');
                                        any = true;
                                        continue;
                                    }
                                }
                            } else if cobj.is_callable()
                                && cobj.proto == Some(rt.intr.function_proto)
                                && !cobj.has_host_hooks
                                && !cobj.props.contains(PropKey::Atom(atoms::TO_JSON))
                            {
                                continue;
                            }
                            resume_idx = Some(ei);
                            break;
                        }
                        Value::BigInt(_) => {
                            resume_idx = Some(ei);
                            break;
                        }
                    }
                }
            }
        }
        if let Some(start_ei) = resume_idx {
            let keys = Rc::clone(&s.shape_cache[shape_ci].keys);
            for &(slot_idx, qstart, qend) in &keys.entries[start_ei..] {
                enum FieldAction {
                    Skip,
                    Done,
                    Obj(ObjId),
                    BigInt,
                }
                let action = match rt.heap.get(o).props.shaped_slot(slot_idx) {
                    Some(Prop { slot: Slot::Data(v), flags }) if (*flags & E) != 0 => match v {
                        Value::Undefined | Value::Symbol(_) => FieldAction::Skip,
                        Value::String(st) => {
                            keys.write_key(&mut s.out, qstart, qend, any);
                            quote_out(st.as_slice(), &mut s.out);
                            any = true;
                            FieldAction::Done
                        }
                        Value::Number(n) => {
                            keys.write_key(&mut s.out, qstart, qend, any);
                            ser_num_fast(&mut s.out, *n);
                            any = true;
                            FieldAction::Done
                        }
                        Value::Bool(b) => {
                            keys.write_key(&mut s.out, qstart, qend, any);
                            s.out.extend_ascii(if *b { b"true" } else { b"false" });
                            any = true;
                            FieldAction::Done
                        }
                        Value::Null => {
                            keys.write_key(&mut s.out, qstart, qend, any);
                            s.out.extend_ascii(b"null");
                            any = true;
                            FieldAction::Done
                        }
                        Value::Object(co) => {
                            let co = *co;
                            let cobj = rt.heap.get(co);
                            if s.fast_protos
                                && cobj.proto == Some(ap)
                                && !cobj.has_host_hooks
                                && cobj.props.is_empty()
                                && s.stack.len() < MAX_DEPTH
                            {
                                if let Kind::Array(a) = &cobj.kind {
                                    if a.sparse == 0
                                        && a.elems.len() == a.len as usize
                                        && a.elems.iter().all(|e| {
                                            matches!(
                                                e,
                                                Some(
                                                    Value::String(_)
                                                        | Value::Number(_)
                                                        | Value::Bool(_)
                                                        | Value::Null
                                                        | Value::Undefined
                                                        | Value::Symbol(_)
                                                )
                                            )
                                        })
                                    {
                                        keys.write_key(&mut s.out, qstart, qend, any);
                                        s.out.push_ascii(b'[');
                                        for (ei, elem) in a.elems.iter().enumerate() {
                                            if ei > 0 {
                                                s.out.push_ascii(b',');
                                            }
                                            match elem {
                                                Some(Value::String(st)) => quote_out(st.as_slice(), &mut s.out),
                                                Some(Value::Number(n)) => ser_num_fast(&mut s.out, *n),
                                                Some(Value::Bool(b)) => s.out.extend_ascii(if *b { b"true" } else { b"false" }),
                                                _ => s.out.extend_ascii(b"null"),
                                            }
                                        }
                                        s.out.push_ascii(b']');
                                        any = true;
                                        FieldAction::Done
                                    } else {
                                        FieldAction::Obj(co)
                                    }
                                } else {
                                    FieldAction::Obj(co)
                                }
                            } else if cobj.is_callable()
                                && cobj.proto == Some(rt.intr.function_proto)
                                && !cobj.has_host_hooks
                                && !cobj.props.contains(PropKey::Atom(atoms::TO_JSON))
                            {
                                FieldAction::Skip
                            } else {
                                FieldAction::Obj(co)
                            }
                        }
                        Value::BigInt(_) => FieldAction::BigInt,
                    },
                    _ => FieldAction::Skip,
                };
                match action {
                    FieldAction::Skip | FieldAction::Done => {}
                    FieldAction::Obj(co) => {
                        let mark = s.out.len();
                        keys.write_key(&mut s.out, qstart, qend, any);
                        let prop_key = rt.heap.get(o).props.shape().and_then(|sh| sh.keys().get(slot_idx).copied()).unwrap_or(PropKey::Atom(atoms::EMPTY));
                        if ser_fast_obj(rt, s, &Value::Object(o), prop_key, co)? {
                            any = true;
                        } else {
                            s.out.truncate(mark);
                        }
                    }
                    FieldAction::BigInt => {
                        let mark = s.out.len();
                        keys.write_key(&mut s.out, qstart, qend, any);
                        s.fast_protos = false;
                        s.shape_cache.clear();
                        let prop_key = rt.heap.get(o).props.shape().and_then(|sh| sh.keys().get(slot_idx).copied()).unwrap_or(PropKey::Atom(atoms::EMPTY));
                        if ser_prop(rt, s, &Value::Object(o), prop_key)? {
                            any = true;
                        } else {
                            s.out.truncate(mark);
                        }
                        s.fast_protos = check_fast_protos(rt);
                    }
                }
            }
        }
        s.out.push_ascii(b'}');
    }
    s.stack.pop();
    Ok(true)
}

fn newline(s: &mut Ser, depth: usize) {
    if !s.gap.is_empty() {
        s.out.push_ascii(10);
        for _ in 0..depth {
            s.out.extend_u16(&s.gap);
        }
    }
}

/// SerializeJSONProperty: returns false when the value is not serialisable (undefined).
fn ser_prop(rt: &mut Runtime, s: &mut Ser, holder: &Value, key: PropKey) -> Result<bool, Value> {
    let mut value = rt.get_v(holder, key)?;
    if value.is_object() || matches!(value, Value::BigInt(_)) {
        let tj = rt.get_v(&value, PropKey::Atom(atoms::TO_JSON))?;
        if rt.is_callable(&tj) {
            let kv = rt.key_to_value(key);
            value = rt.call_value(&tj, &value, &[kv])?;
        }
    }
    if let Some(r) = &s.replacer {
        let kv = rt.key_to_value(key);
        let r = r.clone();
        value = rt.call_value(&r, holder, &[kv, value])?;
    }
    if let Value::Object(o) = &value {
        match &rt.heap.get(*o).kind {
            Kind::Number(_) => value = Value::Number(rt.to_num(&value)?),
            Kind::String(_) => value = Value::String(rt.to_js_string(&value)?),
            Kind::Boolean(b) => value = Value::Bool(*b),
            Kind::BigInt(b) => value = Value::BigInt(b.clone()),
            _ => {}
        }
    }
    if let Value::BigInt(_) = value {
        return Err(rt.type_error("Do not know how to serialize a BigInt"));
    }
    match &value {
        Value::Null => s.out.extend_ascii(b"null"),
        Value::Bool(b) => s.out.extend_ascii(if *b { b"true" } else { b"false" }),
        Value::String(st) => quote_out(st.as_slice(), &mut s.out),
        Value::Number(n) => ser_num_fast(&mut s.out, *n),
        Value::Object(o) if !rt.heap.get(*o).is_callable() => {
            let o = *o;
            if s.stack.contains(&o) {
                return Err(rt.type_error("Converting circular structure to JSON"));
            }
            if s.stack.len() > MAX_DEPTH {
                return Err(rt.range_error("JSON nesting too deep"));
            }
            s.stack.push(o);
            let depth = s.stack.len();
            if rt.is_array(&value)? {
                s.out.push_ascii(b'[');
                let len = rt.length_of(o)?;
                let mut i = 0.0;
                while i < len {
                    if i > 0.0 {
                        s.out.push_ascii(b',');
                    }
                    newline(s, depth);
                    let k = rt.index_key(i);
                    if !ser_prop(rt, s, &value, k)? {
                        s.out.extend_ascii(b"null");
                    }
                    i += 1.0;
                }
                if len > 0.0 {
                    newline(s, depth - 1);
                }
                s.out.push_ascii(b']');
            } else {
                s.out.push_ascii(b'{');
                let keys = match &s.allow {
                    Some(a) => a.clone(),
                    None => rt.enumerable_own_keys(o)?,
                };
                let mut any = false;
                for k in keys {
                    let mark = s.out.len();
                    if any {
                        s.out.push_ascii(b',');
                    }
                    newline(s, depth);
                    let ks = rt.interner.key_to_str(k);
                    quote_out(ks.as_slice(), &mut s.out);
                    s.out.push_ascii(b':');
                    if !s.gap.is_empty() {
                        s.out.push_ascii(b' ');
                    }
                    if ser_prop(rt, s, &value, k)? {
                        any = true;
                    } else {
                        s.out.truncate(mark);
                    }
                }
                if any {
                    newline(s, depth - 1);
                }
                s.out.push_ascii(b'}');
            }
            s.stack.pop();
        }
        _ => return Ok(false),
    }
    Ok(true)
}

pub(crate) fn stringify(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let value = arg(args, 0);
    let replacer = arg(args, 1);
    let space = arg(args, 2);
    let mut init_buf = JSON_SER_BUF.with(|c| c.take());
    init_buf.clear();
    let mut s = Ser {
        replacer: None,
        allow: None,
        gap: Vec::new(),
        stack: Vec::new(),
        out: OutBuf::Ascii(init_buf),
        fast_protos: false,
        shape_cache: Vec::new(),
    };
    if let Value::Object(o) = &value {
        if let Kind::Array(a) = &rt.heap.get(*o).kind {
            if a.len >= 64 {
                s.out.reserve((a.len as usize).saturating_mul(32).min(16 << 20));
            }
        }
    }
    if rt.is_callable(&replacer) {
        s.replacer = Some(replacer);
    } else if rt.is_array(&replacer)? {
        let ro = replacer.as_object().unwrap_or_default();
        let len = rt.length_of(ro)?;
        let mut list: Vec<PropKey> = Vec::new();
        let mut i = 0.0;
        while i < len {
            let k = rt.index_key(i);
            let v = rt.get_o(ro, k)?;
            let item = match &v {
                Value::String(_) | Value::Number(_) => Some(rt.to_js_string(&v)?),
                Value::Object(o) if matches!(rt.heap.get(*o).kind, Kind::String(_) | Kind::Number(_)) => Some(rt.to_js_string(&v)?),
                _ => None,
            };
            if let Some(item) = item {
                let key = rt.interner.key(&item);
                if !list.contains(&key) {
                    list.push(key);
                }
            }
            i += 1.0;
        }
        s.allow = Some(list);
    }
    let space = match &space {
        Value::Object(o) => match &rt.heap.get(*o).kind {
            Kind::Number(_) => Value::Number(rt.to_num(&space)?),
            Kind::String(_) => Value::String(rt.to_js_string(&space)?),
            _ => space,
        },
        _ => space,
    };
    match &space {
        Value::Number(n) => {
            let n = n.trunc().clamp(0.0, 10.0) as usize;
            s.gap = vec![b' ' as u16; n];
        }
        Value::String(st) => {
            let u = st.as_slice();
            s.gap = u[..u.len().min(10)].to_vec();
        }
        _ => {}
    }
    let wrapper = rt.new_plain_object();
    rt.raw_set(wrapper, PropKey::Atom(atoms::EMPTY), value.clone(), WEC);
    let ok = if s.replacer.is_none() && s.allow.is_none() && s.gap.is_empty() && check_fast_protos(rt) {
        s.fast_protos = true;
        ser_fast_val(rt, &mut s, &Value::Object(wrapper), PropKey::Atom(atoms::EMPTY), &value)?
    } else {
        ser_prop(rt, &mut s, &Value::Object(wrapper), PropKey::Atom(atoms::EMPTY))?
    };
    if !ok {
        return Ok(Value::Undefined);
    }
    Ok(Value::String(s.out.into_js_str()))
}

/// Cold fallback for JSON numbers that exceed 19 significant digits, land on an
/// Eisel-Lemire midpoint ambiguity, or overflow/underflow into subnormals/infinity.
#[cold]
#[inline(never)]
fn parse_number_fallback(slice: &[u16]) -> f64 {
    let mut buf = [0u8; 64];
    if slice.len() <= buf.len() {
        for (dst, &u) in buf.iter_mut().zip(slice) {
            *dst = u as u8;
        }
        // SAFETY: every code unit in a validated JSON number is ASCII (`0x2B..=0x65`).
        let text = unsafe { std::str::from_utf8_unchecked(&buf[..slice.len()]) };
        return text.parse().unwrap_or(f64::NAN);
    }
    let text: String = slice.iter().map(|&u| u as u8 as char).collect();
    text.parse().unwrap_or(f64::NAN)
}

/// Eisel-Lemire 64-bit fast-float conversion for `w * 10^q` (`w != 0`, up to 19 significant
/// digits, `q` in `-342..=308`). Returns `Some(f64)` only when the IEEE-754 round-to-nearest-even
/// normal result is mathematically guaranteed to be bit-exact; returns `None` on subnormals,
/// overflow, or midpoint ambiguity so the caller falls back to `parse_number_fallback`.
#[inline]
fn eisel_lemire(w: u64, q: i32) -> Option<f64> {
    if !(-342..=308).contains(&q) {
        return None;
    }
    let lz = w.leading_zeros();
    let w_norm = w << lz;
    // SAFETY: `q in -342..=308` => `(q + 342) in 0..651 == POWER_OF_FIVE_HI.len()`.
    let hi = unsafe { *POWER_OF_FIVE_HI.get_unchecked((q + 342) as usize) };
    let upper = (((w_norm as u128) * (hi as u128)) >> 64) as u64;
    let upperbit = (upper >> 63) as u32;
    let shift = upperbit + 9;
    let mask = (1u64 << shift) - 1;
    let rem = upper & mask;
    let mut m = upper >> shift;
    if rem == mask || (rem == 0 && (m & 1) == 1) {
        return None;
    }
    m += m & 1;
    m >>= 1;
    let mut exp2 = (((217_706i64 * (q as i64)) >> 16) as i32) + 63 - (lz as i32) + (upperbit as i32);
    if m >= (1u64 << 53) {
        m >>= 1;
        exp2 += 1;
    }
    let biased = exp2 + 1023;
    if biased <= 0 || biased >= 2047 {
        return None;
    }
    let bits = ((biased as u64) << 52) | (m & ((1u64 << 52) - 1));
    Some(f64::from_bits(bits))
}

/// Top 64 bits (truncated toward zero, MSB = 1) of `5^q` for `q` in `-342..=308`.
const POWER_OF_FIVE_HI: [u64; 651] = [
    0xeef453d6923bd65a, 0x9558b4661b6565f8, 0xbaaee17fa23ebf76, 0xe95a99df8ace6f53,
    0x91d8a02bb6c10594, 0xb64ec836a47146f9, 0xe3e27a444d8d98b7, 0x8e6d8c6ab0787f72,
    0xb208ef855c969f4f, 0xde8b2b66b3bc4723, 0x8b16fb203055ac76, 0xaddcb9e83c6b1793,
    0xd953e8624b85dd78, 0x87d4713d6f33aa6b, 0xa9c98d8ccb009506, 0xd43bf0effdc0ba48,
    0x84a57695fe98746d, 0xa5ced43b7e3e9188, 0xcf42894a5dce35ea, 0x818995ce7aa0e1b2,
    0xa1ebfb4219491a1f, 0xca66fa129f9b60a6, 0xfd00b897478238d0, 0x9e20735e8cb16382,
    0xc5a890362fddbc62, 0xf712b443bbd52b7b, 0x9a6bb0aa55653b2d, 0xc1069cd4eabe89f8,
    0xf148440a256e2c76, 0x96cd2a865764dbca, 0xbc807527ed3e12bc, 0xeba09271e88d976b,
    0x93445b8731587ea3, 0xb8157268fdae9e4c, 0xe61acf033d1a45df, 0x8fd0c16206306bab,
    0xb3c4f1ba87bc8696, 0xe0b62e2929aba83c, 0x8c71dcd9ba0b4925, 0xaf8e5410288e1b6f,
    0xdb71e91432b1a24a, 0x892731ac9faf056e, 0xab70fe17c79ac6ca, 0xd64d3d9db981787d,
    0x85f0468293f0eb4e, 0xa76c582338ed2621, 0xd1476e2c07286faa, 0x82cca4db847945ca,
    0xa37fce126597973c, 0xcc5fc196fefd7d0c, 0xff77b1fcbebcdc4f, 0x9faacf3df73609b1,
    0xc795830d75038c1d, 0xf97ae3d0d2446f25, 0x9becce62836ac577, 0xc2e801fb244576d5,
    0xf3a20279ed56d48a, 0x9845418c345644d6, 0xbe5691ef416bd60c, 0xedec366b11c6cb8f,
    0x94b3a202eb1c3f39, 0xb9e08a83a5e34f07, 0xe858ad248f5c22c9, 0x91376c36d99995be,
    0xb58547448ffffb2d, 0xe2e69915b3fff9f9, 0x8dd01fad907ffc3b, 0xb1442798f49ffb4a,
    0xdd95317f31c7fa1d, 0x8a7d3eef7f1cfc52, 0xad1c8eab5ee43b66, 0xd863b256369d4a40,
    0x873e4f75e2224e68, 0xa90de3535aaae202, 0xd3515c2831559a83, 0x8412d9991ed58091,
    0xa5178fff668ae0b6, 0xce5d73ff402d98e3, 0x80fa687f881c7f8e, 0xa139029f6a239f72,
    0xc987434744ac874e, 0xfbe9141915d7a922, 0x9d71ac8fada6c9b5, 0xc4ce17b399107c22,
    0xf6019da07f549b2b, 0x99c102844f94e0fb, 0xc0314325637a1939, 0xf03d93eebc589f88,
    0x96267c7535b763b5, 0xbbb01b9283253ca2, 0xea9c227723ee8bcb, 0x92a1958a7675175f,
    0xb749faed14125d36, 0xe51c79a85916f484, 0x8f31cc0937ae58d2, 0xb2fe3f0b8599ef07,
    0xdfbdcece67006ac9, 0x8bd6a141006042bd, 0xaecc49914078536d, 0xda7f5bf590966848,
    0x888f99797a5e012d, 0xaab37fd7d8f58178, 0xd5605fcdcf32e1d6, 0x855c3be0a17fcd26,
    0xa6b34ad8c9dfc06f, 0xd0601d8efc57b08b, 0x823c12795db6ce57, 0xa2cb1717b52481ed,
    0xcb7ddcdda26da268, 0xfe5d54150b090b02, 0x9efa548d26e5a6e1, 0xc6b8e9b0709f109a,
    0xf867241c8cc6d4c0, 0x9b407691d7fc44f8, 0xc21094364dfb5636, 0xf294b943e17a2bc4,
    0x979cf3ca6cec5b5a, 0xbd8430bd08277231, 0xece53cec4a314ebd, 0x940f4613ae5ed136,
    0xb913179899f68584, 0xe757dd7ec07426e5, 0x9096ea6f3848984f, 0xb4bca50b065abe63,
    0xe1ebce4dc7f16dfb, 0x8d3360f09cf6e4bd, 0xb080392cc4349dec, 0xdca04777f541c567,
    0x89e42caaf9491b60, 0xac5d37d5b79b6239, 0xd77485cb25823ac7, 0x86a8d39ef77164bc,
    0xa8530886b54dbdeb, 0xd267caa862a12d66, 0x8380dea93da4bc60, 0xa46116538d0deb78,
    0xcd795be870516656, 0x806bd9714632dff6, 0xa086cfcd97bf97f3, 0xc8a883c0fdaf7df0,
    0xfad2a4b13d1b5d6c, 0x9cc3a6eec6311a63, 0xc3f490aa77bd60fc, 0xf4f1b4d515acb93b,
    0x991711052d8bf3c5, 0xbf5cd54678eef0b6, 0xef340a98172aace4, 0x9580869f0e7aac0e,
    0xbae0a846d2195712, 0xe998d258869facd7, 0x91ff83775423cc06, 0xb67f6455292cbf08,
    0xe41f3d6a7377eeca, 0x8e938662882af53e, 0xb23867fb2a35b28d, 0xdec681f9f4c31f31,
    0x8b3c113c38f9f37e, 0xae0b158b4738705e, 0xd98ddaee19068c76, 0x87f8a8d4cfa417c9,
    0xa9f6d30a038d1dbc, 0xd47487cc8470652b, 0x84c8d4dfd2c63f3b, 0xa5fb0a17c777cf09,
    0xcf79cc9db955c2cc, 0x81ac1fe293d599bf, 0xa21727db38cb002f, 0xca9cf1d206fdc03b,
    0xfd442e4688bd304a, 0x9e4a9cec15763e2e, 0xc5dd44271ad3cdba, 0xf7549530e188c128,
    0x9a94dd3e8cf578b9, 0xc13a148e3032d6e7, 0xf18899b1bc3f8ca1, 0x96f5600f15a7b7e5,
    0xbcb2b812db11a5de, 0xebdf661791d60f56, 0x936b9fcebb25c995, 0xb84687c269ef3bfb,
    0xe65829b3046b0afa, 0x8ff71a0fe2c2e6dc, 0xb3f4e093db73a093, 0xe0f218b8d25088b8,
    0x8c974f7383725573, 0xafbd2350644eeacf, 0xdbac6c247d62a583, 0x894bc396ce5da772,
    0xab9eb47c81f5114f, 0xd686619ba27255a2, 0x8613fd0145877585, 0xa798fc4196e952e7,
    0xd17f3b51fca3a7a0, 0x82ef85133de648c4, 0xa3ab66580d5fdaf5, 0xcc963fee10b7d1b3,
    0xffbbcfe994e5c61f, 0x9fd561f1fd0f9bd3, 0xc7caba6e7c5382c8, 0xf9bd690a1b68637b,
    0x9c1661a651213e2d, 0xc31bfa0fe5698db8, 0xf3e2f893dec3f126, 0x986ddb5c6b3a76b7,
    0xbe89523386091465, 0xee2ba6c0678b597f, 0x94db483840b717ef, 0xba121a4650e4ddeb,
    0xe896a0d7e51e1566, 0x915e2486ef32cd60, 0xb5b5ada8aaff80b8, 0xe3231912d5bf60e6,
    0x8df5efabc5979c8f, 0xb1736b96b6fd83b3, 0xddd0467c64bce4a0, 0x8aa22c0dbef60ee4,
    0xad4ab7112eb3929d, 0xd89d64d57a607744, 0x87625f056c7c4a8b, 0xa93af6c6c79b5d2d,
    0xd389b47879823479, 0x843610cb4bf160cb, 0xa54394fe1eedb8fe, 0xce947a3da6a9273e,
    0x811ccc668829b887, 0xa163ff802a3426a8, 0xc9bcff6034c13052, 0xfc2c3f3841f17c67,
    0x9d9ba7832936edc0, 0xc5029163f384a931, 0xf64335bcf065d37d, 0x99ea0196163fa42e,
    0xc06481fb9bcf8d39, 0xf07da27a82c37088, 0x964e858c91ba2655, 0xbbe226efb628afea,
    0xeadab0aba3b2dbe5, 0x92c8ae6b464fc96f, 0xb77ada0617e3bbcb, 0xe55990879ddcaabd,
    0x8f57fa54c2a9eab6, 0xb32df8e9f3546564, 0xdff9772470297ebd, 0x8bfbea76c619ef36,
    0xaefae51477a06b03, 0xdab99e59958885c4, 0x88b402f7fd75539b, 0xaae103b5fcd2a881,
    0xd59944a37c0752a2, 0x857fcae62d8493a5, 0xa6dfbd9fb8e5b88e, 0xd097ad07a71f26b2,
    0x825ecc24c873782f, 0xa2f67f2dfa90563b, 0xcbb41ef979346bca, 0xfea126b7d78186bc,
    0x9f24b832e6b0f436, 0xc6ede63fa05d3143, 0xf8a95fcf88747d94, 0x9b69dbe1b548ce7c,
    0xc24452da229b021b, 0xf2d56790ab41c2a2, 0x97c560ba6b0919a5, 0xbdb6b8e905cb600f,
    0xed246723473e3813, 0x9436c0760c86e30b, 0xb94470938fa89bce, 0xe7958cb87392c2c2,
    0x90bd77f3483bb9b9, 0xb4ecd5f01a4aa828, 0xe2280b6c20dd5232, 0x8d590723948a535f,
    0xb0af48ec79ace837, 0xdcdb1b2798182244, 0x8a08f0f8bf0f156b, 0xac8b2d36eed2dac5,
    0xd7adf884aa879177, 0x86ccbb52ea94baea, 0xa87fea27a539e9a5, 0xd29fe4b18e88640e,
    0x83a3eeeef9153e89, 0xa48ceaaab75a8e2b, 0xcdb02555653131b6, 0x808e17555f3ebf11,
    0xa0b19d2ab70e6ed6, 0xc8de047564d20a8b, 0xfb158592be068d2e, 0x9ced737bb6c4183d,
    0xc428d05aa4751e4c, 0xf53304714d9265df, 0x993fe2c6d07b7fab, 0xbf8fdb78849a5f96,
    0xef73d256a5c0f77c, 0x95a8637627989aad, 0xbb127c53b17ec159, 0xe9d71b689dde71af,
    0x9226712162ab070d, 0xb6b00d69bb55c8d1, 0xe45c10c42a2b3b05, 0x8eb98a7a9a5b04e3,
    0xb267ed1940f1c61c, 0xdf01e85f912e37a3, 0x8b61313bbabce2c6, 0xae397d8aa96c1b77,
    0xd9c7dced53c72255, 0x881cea14545c7575, 0xaa242499697392d2, 0xd4ad2dbfc3d07787,
    0x84ec3c97da624ab4, 0xa6274bbdd0fadd61, 0xcfb11ead453994ba, 0x81ceb32c4b43fcf4,
    0xa2425ff75e14fc31, 0xcad2f7f5359a3b3e, 0xfd87b5f28300ca0d, 0x9e74d1b791e07e48,
    0xc612062576589dda, 0xf79687aed3eec551, 0x9abe14cd44753b52, 0xc16d9a0095928a27,
    0xf1c90080baf72cb1, 0x971da05074da7bee, 0xbce5086492111aea, 0xec1e4a7db69561a5,
    0x9392ee8e921d5d07, 0xb877aa3236a4b449, 0xe69594bec44de15b, 0x901d7cf73ab0acd9,
    0xb424dc35095cd80f, 0xe12e13424bb40e13, 0x8cbccc096f5088cb, 0xafebff0bcb24aafe,
    0xdbe6fecebdedd5be, 0x89705f4136b4a597, 0xabcc77118461cefc, 0xd6bf94d5e57a42bc,
    0x8637bd05af6c69b5, 0xa7c5ac471b478423, 0xd1b71758e219652b, 0x83126e978d4fdf3b,
    0xa3d70a3d70a3d70a, 0xcccccccccccccccc, 0x8000000000000000, 0xa000000000000000,
    0xc800000000000000, 0xfa00000000000000, 0x9c40000000000000, 0xc350000000000000,
    0xf424000000000000, 0x9896800000000000, 0xbebc200000000000, 0xee6b280000000000,
    0x9502f90000000000, 0xba43b74000000000, 0xe8d4a51000000000, 0x9184e72a00000000,
    0xb5e620f480000000, 0xe35fa931a0000000, 0x8e1bc9bf04000000, 0xb1a2bc2ec5000000,
    0xde0b6b3a76400000, 0x8ac7230489e80000, 0xad78ebc5ac620000, 0xd8d726b7177a8000,
    0x878678326eac9000, 0xa968163f0a57b400, 0xd3c21bcecceda100, 0x84595161401484a0,
    0xa56fa5b99019a5c8, 0xcecb8f27f4200f3a, 0x813f3978f8940984, 0xa18f07d736b90be5,
    0xc9f2c9cd04674ede, 0xfc6f7c4045812296, 0x9dc5ada82b70b59d, 0xc5371912364ce305,
    0xf684df56c3e01bc6, 0x9a130b963a6c115c, 0xc097ce7bc90715b3, 0xf0bdc21abb48db20,
    0x96769950b50d88f4, 0xbc143fa4e250eb31, 0xeb194f8e1ae525fd, 0x92efd1b8d0cf37be,
    0xb7abc627050305ad, 0xe596b7b0c643c719, 0x8f7e32ce7bea5c6f, 0xb35dbf821ae4f38b,
    0xe0352f62a19e306e, 0x8c213d9da502de45, 0xaf298d050e4395d6, 0xdaf3f04651d47b4c,
    0x88d8762bf324cd0f, 0xab0e93b6efee0053, 0xd5d238a4abe98068, 0x85a36366eb71f041,
    0xa70c3c40a64e6c51, 0xd0cf4b50cfe20765, 0x82818f1281ed449f, 0xa321f2d7226895c7,
    0xcbea6f8ceb02bb39, 0xfee50b7025c36a08, 0x9f4f2726179a2245, 0xc722f0ef9d80aad6,
    0xf8ebad2b84e0d58b, 0x9b934c3b330c8577, 0xc2781f49ffcfa6d5, 0xf316271c7fc3908a,
    0x97edd871cfda3a56, 0xbde94e8e43d0c8ec, 0xed63a231d4c4fb27, 0x945e455f24fb1cf8,
    0xb975d6b6ee39e436, 0xe7d34c64a9c85d44, 0x90e40fbeea1d3a4a, 0xb51d13aea4a488dd,
    0xe264589a4dcdab14, 0x8d7eb76070a08aec, 0xb0de65388cc8ada8, 0xdd15fe86affad912,
    0x8a2dbf142dfcc7ab, 0xacb92ed9397bf996, 0xd7e77a8f87daf7fb, 0x86f0ac99b4e8dafd,
    0xa8acd7c0222311bc, 0xd2d80db02aabd62b, 0x83c7088e1aab65db, 0xa4b8cab1a1563f52,
    0xcde6fd5e09abcf26, 0x80b05e5ac60b6178, 0xa0dc75f1778e39d6, 0xc913936dd571c84c,
    0xfb5878494ace3a5f, 0x9d174b2dcec0e47b, 0xc45d1df942711d9a, 0xf5746577930d6500,
    0x9968bf6abbe85f20, 0xbfc2ef456ae276e8, 0xefb3ab16c59b14a2, 0x95d04aee3b80ece5,
    0xbb445da9ca61281f, 0xea1575143cf97226, 0x924d692ca61be758, 0xb6e0c377cfa2e12e,
    0xe498f455c38b997a, 0x8edf98b59a373fec, 0xb2977ee300c50fe7, 0xdf3d5e9bc0f653e1,
    0x8b865b215899f46c, 0xae67f1e9aec07187, 0xda01ee641a708de9, 0x884134fe908658b2,
    0xaa51823e34a7eede, 0xd4e5e2cdc1d1ea96, 0x850fadc09923329e, 0xa6539930bf6bff45,
    0xcfe87f7cef46ff16, 0x81f14fae158c5f6e, 0xa26da3999aef7749, 0xcb090c8001ab551c,
    0xfdcb4fa002162a63, 0x9e9f11c4014dda7e, 0xc646d63501a1511d, 0xf7d88bc24209a565,
    0x9ae757596946075f, 0xc1a12d2fc3978937, 0xf209787bb47d6b84, 0x9745eb4d50ce6332,
    0xbd176620a501fbff, 0xec5d3fa8ce427aff, 0x93ba47c980e98cdf, 0xb8a8d9bbe123f017,
    0xe6d3102ad96cec1d, 0x9043ea1ac7e41392, 0xb454e4a179dd1877, 0xe16a1dc9d8545e94,
    0x8ce2529e2734bb1d, 0xb01ae745b101e9e4, 0xdc21a1171d42645d, 0x899504ae72497eba,
    0xabfa45da0edbde69, 0xd6f8d7509292d603, 0x865b86925b9bc5c2, 0xa7f26836f282b732,
    0xd1ef0244af2364ff, 0x8335616aed761f1f, 0xa402b9c5a8d3a6e7, 0xcd036837130890a1,
    0x802221226be55a64, 0xa02aa96b06deb0fd, 0xc83553c5c8965d3d, 0xfa42a8b73abbf48c,
    0x9c69a97284b578d7, 0xc38413cf25e2d70d, 0xf46518c2ef5b8cd1, 0x98bf2f79d5993802,
    0xbeeefb584aff8603, 0xeeaaba2e5dbf6784, 0x952ab45cfa97a0b2, 0xba756174393d88df,
    0xe912b9d1478ceb17, 0x91abb422ccb812ee, 0xb616a12b7fe617aa, 0xe39c49765fdf9d94,
    0x8e41ade9fbebc27d, 0xb1d219647ae6b31c, 0xde469fbd99a05fe3, 0x8aec23d680043bee,
    0xada72ccc20054ae9, 0xd910f7ff28069da4, 0x87aa9aff79042286, 0xa99541bf57452b28,
    0xd3fa922f2d1675f2, 0x847c9b5d7c2e09b7, 0xa59bc234db398c25, 0xcf02b2c21207ef2e,
    0x8161afb94b44f57d, 0xa1ba1ba79e1632dc, 0xca28a291859bbf93, 0xfcb2cb35e702af78,
    0x9defbf01b061adab, 0xc56baec21c7a1916, 0xf6c69a72a3989f5b, 0x9a3c2087a63f6399,
    0xc0cb28a98fcf3c7f, 0xf0fdf2d3f3c30b9f, 0x969eb7c47859e743, 0xbc4665b596706114,
    0xeb57ff22fc0c7959, 0x9316ff75dd87cbd8, 0xb7dcbf5354e9bece, 0xe5d3ef282a242e81,
    0x8fa475791a569d10, 0xb38d92d760ec4455, 0xe070f78d3927556a, 0x8c469ab843b89562,
    0xaf58416654a6babb, 0xdb2e51bfe9d0696a, 0x88fcf317f22241e2, 0xab3c2fddeeaad25a,
    0xd60b3bd56a5586f1, 0x85c7056562757456, 0xa738c6bebb12d16c, 0xd106f86e69d785c7,
    0x82a45b450226b39c, 0xa34d721642b06084, 0xcc20ce9bd35c78a5, 0xff290242c83396ce,
    0x9f79a169bd203e41, 0xc75809c42c684dd1, 0xf92e0c3537826145, 0x9bbcc7a142b17ccb,
    0xc2abf989935ddbfe, 0xf356f7ebf83552fe, 0x98165af37b2153de, 0xbe1bf1b059e9a8d6,
    0xeda2ee1c7064130c, 0x9485d4d1c63e8be7, 0xb9a74a0637ce2ee1, 0xe8111c87c5c1ba99,
    0x910ab1d4db9914a0, 0xb54d5e4a127f59c8, 0xe2a0b5dc971f303a, 0x8da471a9de737e24,
    0xb10d8e1456105dad, 0xdd50f1996b947518, 0x8a5296ffe33cc92f, 0xace73cbfdc0bfb7b,
    0xd8210befd30efa5a, 0x8714a775e3e95c78, 0xa8d9d1535ce3b396, 0xd31045a8341ca07c,
    0x83ea2b892091e44d, 0xa4e4b66b68b65d60, 0xce1de40642e3f4b9, 0x80d2ae83e9ce78f3,
    0xa1075a24e4421730, 0xc94930ae1d529cfc, 0xfb9b7cd9a4a7443c, 0x9d412e0806e88aa5,
    0xc491798a08a2ad4e, 0xf5b5d7ec8acb58a2, 0x9991a6f3d6bf1765, 0xbff610b0cc6edd3f,
    0xeff394dcff8a948e, 0x95f83d0a1fb69cd9, 0xbb764c4ca7a4440f, 0xea53df5fd18d5513,
    0x92746b9be2f8552c, 0xb7118682dbb66a77, 0xe4d5e82392a40515, 0x8f05b1163ba6832d,
    0xb2c71d5bca9023f8, 0xdf78e4b2bd342cf6, 0x8bab8eefb6409c1a, 0xae9672aba3d0c320,
    0xda3c0f568cc4f3e8, 0x8865899617fb1871, 0xaa7eebfb9df9de8d, 0xd51ea6fa85785631,
    0x8533285c936b35de, 0xa67ff273b8460356, 0xd01fef10a657842c, 0x8213f56a67f6b29b,
    0xa298f2c501f45f42, 0xcb3f2f7642717713, 0xfe0efb53d30dd4d7, 0x9ec95d1463e8a506,
    0xc67bb4597ce2ce48, 0xf81aa16fdc1b81da, 0x9b10a4e5e9913128, 0xc1d4ce1f63f57d72,
    0xf24a01a73cf2dccf, 0x976e41088617ca01, 0xbd49d14aa79dbc82, 0xec9c459d51852ba2,
    0x93e1ab8252f33b45, 0xb8da1662e7b00a17, 0xe7109bfba19c0c9d, 0x906a617d450187e2,
    0xb484f9dc9641e9da, 0xe1a63853bbd26451, 0x8d07e33455637eb2, 0xb049dc016abc5e5f,
    0xdc5c5301c56b75f7, 0x89b9b3e11b6329ba, 0xac2820d9623bf429, 0xd732290fbacaf133,
    0x867f59a9d4bed6c0, 0xa81f301449ee8c70, 0xd226fc195c6a2f8c, 0x83585d8fd9c25db7,
    0xa42e74f3d032f525, 0xcd3a1230c43fb26f, 0x80444b5e7aa7cf85, 0xa0555e361951c366,
    0xc86ab5c39fa63440, 0xfa856334878fc150, 0x9c935e00d4b9d8d2, 0xc3b8358109e84f07,
    0xf4a642e14c6262c8, 0x98e7e9cccfbd7dbd, 0xbf21e44003acdd2c, 0xeeea5d5004981478,
    0x95527a5202df0ccb, 0xbaa718e68396cffd, 0xe950df20247c83fd, 0x91d28b7416cdd27e,
    0xb6472e511c81471d, 0xe3d8f9e563a198e5, 0x8e679c2f5e44ff8f,
];
