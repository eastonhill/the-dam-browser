//! JavaScript values, UTF-16 strings (with lazy concatenation) and property keys.

use std::cell::{OnceCell, RefCell, UnsafeCell};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

/// Handle to a garbage-collected object. Only meaningful for the [`crate::Runtime`]
/// that created it; see the crate docs for when a handle stays valid.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub struct ObjId(pub(crate) u32);

/// A symbol. Symbols live as long as the runtime.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub struct Symbol(pub(crate) u32);

/// An interned property name.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub struct Atom(pub(crate) u32);

/// A JavaScript value. Cloning is cheap (a reference count at most).
///
/// The layout is fixed (`repr(u8)`: the tag in byte 0, the payload after
/// it at its own alignment) because the interpreter's hot paths store
/// values whole; see [`store`].
#[repr(u8)]
pub enum Value {
    Undefined,
    Null,
    Bool(bool),
    Number(f64),
    String(JsStr),
    Symbol(Symbol),
    Object(ObjId),
    BigInt(Rc<crate::bigint::BigInt>),
}

impl Clone for Value {
    // Written out (and always inlined) so that copying a number or object
    // handle in the interpreter loop is a register move rather than a call
    // through memory.
    #[inline(always)]
    fn clone(&self) -> Value {
        match self {
            Value::Undefined => Value::Undefined,
            Value::Null => Value::Null,
            Value::Bool(b) => Value::Bool(*b),
            Value::Number(n) => Value::Number(*n),
            Value::String(s) => Value::String(s.clone()),
            Value::Symbol(s) => Value::Symbol(*s),
            Value::Object(o) => Value::Object(*o),
            Value::BigInt(b) => Value::BigInt(b.clone()),
        }
    }
}

impl Value {
    pub fn is_undefined(&self) -> bool {
        matches!(self, Value::Undefined)
    }
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }
    pub fn is_nullish(&self) -> bool {
        matches!(self, Value::Undefined | Value::Null)
    }
    pub fn is_object(&self) -> bool {
        matches!(self, Value::Object(_))
    }
    pub fn is_string(&self) -> bool {
        matches!(self, Value::String(_))
    }
    pub fn is_number(&self) -> bool {
        matches!(self, Value::Number(_))
    }
    pub fn as_object(&self) -> Option<ObjId> {
        match self {
            Value::Object(o) => Some(*o),
            _ => None,
        }
    }
    pub fn as_number(&self) -> Option<f64> {
        match self {
            Value::Number(n) => Some(*n),
            _ => None,
        }
    }
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }
    /// The string contents if this is a string primitive.
    pub fn as_string(&self) -> Option<String> {
        match self {
            Value::String(s) => Some(s.to_rust_string()),
            _ => None,
        }
    }
    pub fn str(s: &str) -> Value {
        Value::String(JsStr::new(s))
    }
}

impl fmt::Debug for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Undefined => write!(f, "undefined"),
            Value::Null => write!(f, "null"),
            Value::Bool(b) => write!(f, "{b}"),
            Value::Number(n) => write!(f, "{}", crate::numconv::num_to_string(*n)),
            Value::String(s) => write!(f, "{:?}", s.to_rust_string()),
            Value::Symbol(s) => write!(f, "Symbol#{}", s.0),
            Value::Object(o) => write!(f, "Object#{}", o.0),
            Value::BigInt(b) => write!(f, "{}n", b.to_string_radix(10)),
        }
    }
}

impl From<f64> for Value {
    fn from(n: f64) -> Value {
        Value::Number(n)
    }
}
impl From<i32> for Value {
    fn from(n: i32) -> Value {
        Value::Number(n as f64)
    }
}
impl From<u32> for Value {
    fn from(n: u32) -> Value {
        Value::Number(n as f64)
    }
}
impl From<usize> for Value {
    fn from(n: usize) -> Value {
        Value::Number(n as f64)
    }
}
impl From<bool> for Value {
    fn from(b: bool) -> Value {
        Value::Bool(b)
    }
}
impl From<&str> for Value {
    fn from(s: &str) -> Value {
        Value::String(JsStr::new(s))
    }
}
impl From<String> for Value {
    fn from(s: String) -> Value {
        Value::String(JsStr::new(&s))
    }
}
impl From<JsStr> for Value {
    fn from(s: JsStr) -> Value {
        Value::String(s)
    }
}
impl From<ObjId> for Value {
    fn from(o: ObjId) -> Value {
        Value::Object(o)
    }
}
impl From<Symbol> for Value {
    fn from(s: Symbol) -> Value {
        Value::Symbol(s)
    }
}

/// An immutable sequence of UTF-16 code units. Concatenation is lazy (a rope
/// that is flattened on first read), so building a long string piecewise is linear.
#[repr(transparent)]
pub struct JsStr(std::mem::ManuallyDrop<Rc<StrInner>>);

thread_local! {
    /// Bytes of string storage allocated on this thread (monotonic); the
    /// runtime samples it to decide when to collect and to enforce its memory limit.
    static STR_ALLOC: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Thread-local pool of recycled inline `Rc<StrInner>` allocations (eliminates
    /// per-string heap malloc/free churn and `RefCell` borrow checks for short temporary strings).
    static STR_POOL: UnsafeCell<Vec<Rc<StrInner>>> = const { UnsafeCell::new(Vec::new()) };
    /// Thread-local pool of recycled small `Flat::Buf` (`cap <= 64`) `Rc<StrInner>` allocations.
    static STR_BUF_POOL: UnsafeCell<Vec<Rc<StrInner>>> = const { UnsafeCell::new(Vec::new()) };
    /// 4-slot thread-local cache of large `Vec<u16>` buffers (`4096..=1_048_576` units)
    /// to avoid repeated OS `mmap`/`munmap` + demand-zero page faults in `s += ...`, `Array.join`,
    /// and `JSON.stringify` when multiple large buffers of different sizes alternate.
    static STR_LARGE_VEC: UnsafeCell<Vec<Vec<u16>>> = const { UnsafeCell::new(Vec::new()) };
}

#[inline(always)]
fn pop_inline_str() -> Option<Rc<StrInner>> {
    STR_POOL.with(|p| {
        // SAFETY: thread-local; `Vec::pop` cannot drop or re-enter `STR_POOL`.
        unsafe { (&mut *p.get()).pop() }
    })
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
pub(crate) fn str_pool_vec_ptr() -> *mut Vec<Rc<StrInner>> {
    STR_POOL.with(|p| p.get())
}

/// Pre-populates `STR_POOL` with `count` empty `Flat::Inline` `Rc<StrInner>`s when the pool is
/// empty, amortizing C-ABI calls in Tier-2A inline `arr.push(prefix + i)` loops.
#[cfg(target_arch = "x86_64")]
#[inline]
pub(crate) fn refill_inline_str_pool(count: usize) {
    STR_POOL.with(|p| {
        // SAFETY: thread-local; `Vec::push` cannot drop or re-enter `STR_POOL`.
        let v = unsafe { &mut *p.get() };
        if v.is_empty() {
            v.reserve(count);
            for _ in 0..count {
                let flat = OnceCell::new();
                let _ = flat.set(Flat::Inline(0, [0u16; INLINE]));
                v.push(Rc::new(StrInner {
                    len: 0,
                    hash: std::cell::Cell::new(0),
                    nodes: 0,
                    flat,
                    rope: RefCell::new(None),
                }));
            }
            charge(count * 64);
        }
    });
}

/// Probes byte offsets from an `Rc<StrInner>` raw pointer (as stored in `STR_POOL` and `Value::String`)
/// to `(len, hash, nodes, inline_len, inline_buf)` for inline `Flat::Inline` strings.
#[cfg(target_arch = "x86_64")]
pub(crate) fn probe_inline_str_layout() -> (i32, i32, i32, i32, i32) {
    let s = JsStr::from_slice(&[0x1234, 0x5678, 0x9ABC]);
    // SAFETY: `JsStr` is `#[repr(transparent)]` around `ManuallyDrop<Rc<StrInner>>`, a single pointer.
    let rc_ptr: usize = unsafe { *(&s as *const JsStr as *const usize) };
    let inner: &StrInner = &s.0;
    let len_off = (&inner.len as *const usize as usize).wrapping_sub(rc_ptr) as i32;
    let hash_off = (&inner.hash as *const std::cell::Cell<u64> as usize).wrapping_sub(rc_ptr) as i32;
    let nodes_off = (&inner.nodes as *const u32 as usize).wrapping_sub(rc_ptr) as i32;
    let (inline_len_off, inline_buf_off) = match inner.flat.get() {
        Some(Flat::Inline(n, buf)) => (
            (n as *const u8 as usize).wrapping_sub(rc_ptr) as i32,
            (buf.as_ptr() as usize).wrapping_sub(rc_ptr) as i32,
        ),
        _ => panic!("expected Flat::Inline"),
    };
    let v = Value::String(s);
    // SAFETY: `Value` is 16 bytes; reading its raw representation to verify tag & pointer offsets.
    let raw_bytes: [u8; 16] = unsafe { *(&v as *const Value as *const [u8; 16]) };
    assert_eq!(raw_bytes[0], 4);
    let payload_ptr = usize::from_ne_bytes(raw_bytes[8..16].try_into().unwrap());
    assert_eq!(payload_ptr, rc_ptr);
    drop(v);
    (len_off, hash_off, nodes_off, inline_len_off, inline_buf_off)
}

#[inline(always)]
fn recycle_inline_str(rc: Rc<StrInner>) {
    let mut overflow: Option<Rc<StrInner>> = None;
    let _ = STR_POOL.try_with(|p| {
        // SAFETY: thread-local; `Vec::push` cannot drop, and overflow is dropped outside this borrow.
        let v = unsafe { &mut *p.get() };
        if v.len() < 32_768 {
            v.push(rc);
        } else {
            overflow = Some(rc);
        }
    });
    drop(overflow);
}

#[inline(always)]
fn pop_buf_str() -> Option<Rc<StrInner>> {
    STR_BUF_POOL.with(|p| {
        // SAFETY: thread-local; `Vec::pop` cannot drop or re-enter `STR_BUF_POOL`.
        unsafe { (&mut *p.get()).pop() }
    })
}

#[inline(always)]
fn recycle_buf_str(rc: Rc<StrInner>) {
    let mut overflow: Option<Rc<StrInner>> = None;
    let _ = STR_BUF_POOL.try_with(|p| {
        // SAFETY: thread-local; `Vec::push` cannot drop, and overflow is dropped outside this borrow.
        let v = unsafe { &mut *p.get() };
        if v.len() < 64 {
            v.push(rc);
        } else {
            overflow = Some(rc);
        }
    });
    drop(overflow);
}

#[inline(always)]
fn recycle_large_u16_buf(mut buf: Vec<u16>) {
    buf.clear();
    let mut evicted: Option<Vec<u16>> = None;
    let _ = STR_LARGE_VEC.try_with(|c| {
        // SAFETY: thread-local; no re-entrancy inside this leaf block, and `evicted` drops outside.
        let pool = unsafe { &mut *c.get() };
        if pool.len() < 4 {
            pool.push(buf);
        } else if let Some((min_i, min_cap)) = pool.iter().enumerate().map(|(i, v)| (i, v.capacity())).min_by_key(|&(_, cap)| cap) {
            if buf.capacity() > min_cap {
                evicted = Some(std::mem::replace(&mut pool[min_i], buf));
            } else {
                evicted = Some(buf);
            }
        } else {
            evicted = Some(buf);
        }
    });
    drop(evicted);
}

#[cold]
#[inline(never)]
fn grow_flat_buf(vec: &mut Vec<u16>, additional: usize) {
    let old_cap = vec.capacity();
    let needed = vec.len().saturating_add(additional);
    if old_cap >= 2048 && needed <= 1_048_576 {
        let reused = STR_LARGE_VEC.with(|c| {
            // SAFETY: thread-local leaf pop; cannot re-enter.
            let pool = unsafe { &mut *c.get() };
            let best = pool
                .iter()
                .enumerate()
                .filter(|(_, v)| v.capacity() >= needed && v.capacity() <= 1_048_576)
                .min_by_key(|(_, v)| v.capacity())
                .map(|(i, _)| i);
            best.map(|i| pool.swap_remove(i))
        });
        if let Some(mut big) = reused {
            big.clear();
            big.extend_from_slice(vec);
            let old = std::mem::replace(vec, big);
            if old.capacity() >= 4096 {
                recycle_large_u16_buf(old);
            }
            return;
        }
    }
    vec.reserve(additional);
    let new_cap = vec.capacity();
    if new_cap > old_cap {
        charge((new_cap - old_cap) * 2);
    }
}

pub(crate) fn str_alloc_total() -> usize {
    STR_ALLOC.with(|c| c.get())
}

fn charge(bytes: usize) {
    STR_ALLOC.with(|c| c.set(c.get().wrapping_add(bytes)));
}

pub(crate) struct StrInner {
    pub(crate) len: usize,
    /// Cached 64-bit fast hash (0 = uncomputed), for O(1) repeated Map/Set lookups.
    hash: std::cell::Cell<u64>,
    /// Rope nodes below this string (0 when flat).
    nodes: u32,
    flat: OnceCell<Flat>,
    rope: RefCell<Option<Box<(JsStr, JsStr)>>>,
}

/// Code units stored inline (no second allocation) up to this length:
/// most strings - property names, numbers, short keys - are this short.
/// `Flat::Buf(Vec<u16>)` already makes `size_of::<Flat>() == 32`, so 15 `u16`s
/// plus the 1-byte length and 1-byte enum tag fit in the exact same 32 bytes.
pub(crate) const INLINE: usize = 15;

enum Flat {
    Inline(u8, [u16; INLINE]),
    Heap(Box<[u16]>),
    /// Growable backing buffer for uniquely-owned strings appended in place (`s += ...`).
    Buf(Vec<u16>),
    /// Code units `start..start + len` of another flat string, shared rather than
    /// copied: `src = src.slice(n)` in a tokenizer is then O(1), not O(length).
    /// The parent is never itself a slice, and is never appended to in place
    /// while shared (that needs `Rc::get_mut`).
    Slice(JsStr, u32, u32),
}

impl Flat {
    #[inline]
    fn from_vec(v: Vec<u16>) -> Flat {
        if v.len() <= INLINE {
            let mut buf = [0u16; INLINE];
            buf[..v.len()].copy_from_slice(&v);
            Flat::Inline(v.len() as u8, buf)
        } else {
            Flat::Heap(v.into_boxed_slice())
        }
    }
    #[inline]
    fn as_slice(&self) -> &[u16] {
        match self {
            Flat::Inline(n, buf) => &buf[..*n as usize],
            Flat::Heap(b) => b,
            Flat::Buf(v) => v.as_slice(),
            Flat::Slice(p, start, len) => {
                let (start, len) = (*start as usize, *len as usize);
                // The parent is flat (see `JsStr::substring`).
                match p.0.flat.get() {
                    Some(f) => &f.as_slice()[start..start + len],
                    None => &[],
                }
            }
        }
    }
}

/// Substrings at least this long share their parent's storage.
const SLICE_MIN: usize = 24;

/// Below this length concatenation copies eagerly.
const ROPE_MIN: usize = 48;

/// Precomputed UTF-16 two-digit decimal pairs (`"00"`..`"99"`) for 32-bit bulk writes.
const DEC2_U16: [[u16; 2]; 100] = {
    let mut t = [[0u16; 2]; 100];
    let mut i = 0;
    while i < 100 {
        t[i] = [(b'0' + (i / 10) as u8) as u16, (b'0' + (i % 10) as u8) as u16];
        i += 1;
    }
    t
};

#[inline(always)]
fn u32_dlen(v: u32) -> usize {
    if v < 10_000 {
        if v < 100 {
            if v < 10 { 1 } else { 2 }
        } else if v < 1_000 {
            3
        } else {
            4
        }
    } else if v < 100_000 {
        5
    } else if v < 1_000_000 {
        6
    } else if v < 10_000_000 {
        7
    } else if v < 100_000_000 {
        8
    } else if v < 1_000_000_000 {
        9
    } else {
        10
    }
}

/// Copies a short UTF-16 slice into `dst` (which must have room for `src.len()` units),
/// specializing 1- and 2-unit prefixes to single-instruction moves.
#[inline(always)]
unsafe fn copy_short_u16(src: &[u16], dst: *mut u16) {
    let len = src.len();
    unsafe {
        if len == 1 {
            *dst = *src.get_unchecked(0);
        } else if len == 2 {
            std::ptr::copy_nonoverlapping(src.as_ptr(), dst, 2);
        } else if len != 0 {
            std::ptr::copy_nonoverlapping(src.as_ptr(), dst, len);
        }
    }
}

/// Writes decimal UTF-16 digits of `v` into `dst` (which must have room for at least `u32_dlen(v)` units)
/// and returns the number of digits written (`1..=10`).
#[inline(always)]
unsafe fn write_u32_utf16_len(dst: *mut u16, mut v: u32) -> usize {
    if v < 10_000 {
        if v < 100 {
            if v < 10 {
                unsafe { *dst = (b'0' + v as u8) as u16 };
                1
            } else {
                unsafe { std::ptr::copy_nonoverlapping(DEC2_U16.get_unchecked(v as usize).as_ptr(), dst, 2) };
                2
            }
        } else if v < 1_000 {
            let q = v / 100;
            let r = (v - q * 100) as usize;
            unsafe {
                *dst = (b'0' + q as u8) as u16;
                std::ptr::copy_nonoverlapping(DEC2_U16.get_unchecked(r).as_ptr(), dst.add(1), 2);
            }
            3
        } else {
            let q = (v / 100) as usize;
            let r = (v as usize) - q * 100;
            unsafe {
                std::ptr::copy_nonoverlapping(DEC2_U16.get_unchecked(q).as_ptr(), dst, 2);
                std::ptr::copy_nonoverlapping(DEC2_U16.get_unchecked(r).as_ptr(), dst.add(2), 2);
            }
            4
        }
    } else if v < 100_000 {
        let q1 = v / 10_000;
        let rem = v - q1 * 10_000;
        let q2 = (rem / 100) as usize;
        let r2 = (rem as usize) - q2 * 100;
        unsafe {
            *dst = (b'0' + q1 as u8) as u16;
            std::ptr::copy_nonoverlapping(DEC2_U16.get_unchecked(q2).as_ptr(), dst.add(1), 2);
            std::ptr::copy_nonoverlapping(DEC2_U16.get_unchecked(r2).as_ptr(), dst.add(3), 2);
        }
        5
    } else {
        let dlen = u32_dlen(v);
        let mut pos = dlen;
        while v >= 100 {
            let r = (v % 100) as usize;
            v /= 100;
            pos -= 2;
            unsafe { std::ptr::copy_nonoverlapping(DEC2_U16.get_unchecked(r).as_ptr(), dst.add(pos), 2) };
        }
        if v >= 10 {
            pos -= 2;
            unsafe { std::ptr::copy_nonoverlapping(DEC2_U16.get_unchecked(v as usize).as_ptr(), dst.add(pos), 2) };
        } else {
            unsafe { *dst.add(pos - 1) = (b'0' + v as u8) as u16 };
        }
        dlen
    }
}

/// Writes `1..=3` packed Latin-1 prefix code units from `packed_prefix_and_key` (bits `32..56`,
/// length in bits `56..64`) into `dst` (which must have room for at least `plen` units).
#[inline(always)]
unsafe fn write_short_prefix_u16(packed_prefix_and_key: u64, plen: usize, dst: *mut u16) {
    debug_assert!((1..=3).contains(&plen));
    unsafe {
        *dst = ((packed_prefix_and_key >> 32) & 0xFF) as u16;
        if plen >= 2 {
            *dst.add(1) = ((packed_prefix_and_key >> 40) & 0xFF) as u16;
            if plen == 3 {
                *dst.add(2) = ((packed_prefix_and_key >> 48) & 0xFF) as u16;
            }
        }
    }
}

thread_local! {
    /// Pre-interned 128-entry ASCII single-char `JsStr` table (zero heap allocation).
    static ASCII_CHARS: [JsStr; 128] = std::array::from_fn(|b| {
        let mut buf = [0u16; INLINE];
        buf[0] = b as u16;
        let flat = OnceCell::new();
        let _ = flat.set(Flat::Inline(1, buf));
        let h = JsStr::hash_units(&buf[..1]);
        JsStr::wrap(Rc::new(StrInner {
            len: 1,
            hash: std::cell::Cell::new(h),
            nodes: 0,
            flat,
            rope: RefCell::new(None),
        }))
    });
}

impl Clone for JsStr {
    #[inline(always)]
    fn clone(&self) -> JsStr {
        JsStr(std::mem::ManuallyDrop::new(Rc::clone(&self.0)))
    }
}

impl Drop for JsStr {
    #[inline]
    fn drop(&mut self) {
        if Rc::strong_count(&self.0) == 1 {
            // Move `Rc` directly into the thread-local pools without a refcount clone/drop cycle.
            let mut rc = unsafe { std::mem::ManuallyDrop::take(&mut self.0) };
            let mut large_buf: Option<Vec<u16>> = None;
            let kind = Rc::get_mut(&mut rc).map_or(0u8, |inner| {
                if inner.rope.get_mut().is_none() {
                    match inner.flat.get_mut() {
                        Some(Flat::Inline(..)) => 1,
                        Some(Flat::Buf(vec)) if vec.capacity() <= 64 => 2,
                        Some(Flat::Buf(vec)) if vec.capacity() >= 4096 && vec.capacity() <= 1_048_576 => {
                            let buf = std::mem::take(vec);
                            large_buf = Some(buf);
                            3
                        }
                        _ => 0,
                    }
                } else {
                    0
                }
            });
            if kind == 1 {
                recycle_inline_str(rc);
            } else if kind == 2 {
                recycle_buf_str(rc);
            } else if let Some(buf) = large_buf {
                recycle_large_u16_buf(buf);
            }
        } else {
            unsafe {
                std::mem::ManuallyDrop::drop(&mut self.0);
            }
        }
    }
}

impl Drop for StrInner {
    // Iterative, so that dropping a long left-leaning rope cannot overflow the stack.
    fn drop(&mut self) {
        if let Some(pair) = self.rope.get_mut().take() {
            let (a, b) = *pair;
            let mut stack = vec![a, b];
            while let Some(mut s) = stack.pop() {
                if let Some(inner) = Rc::get_mut(&mut s.0) {
                    if let Some(pair) = inner.rope.get_mut().take() {
                        let (a, b) = *pair;
                        stack.push(a);
                        stack.push(b);
                    }
                }
            }
        }
    }
}

impl JsStr {
    #[inline(always)]
    fn wrap(rc: Rc<StrInner>) -> JsStr {
        JsStr(std::mem::ManuallyDrop::new(rc))
    }
    pub fn from_units(v: Vec<u16>) -> JsStr {
        let flat = OnceCell::new();
        let len = v.len();
        charge(len * 2 + 48);
        let _ = flat.set(Flat::from_vec(v));
        JsStr::wrap(Rc::new(StrInner { len, hash: std::cell::Cell::new(0), nodes: 0, flat, rope: RefCell::new(None) }))
    }
    /// Wraps a `Vec<u16>` directly as `Flat::Buf` when longer than `INLINE`,
    /// avoiding `into_boxed_slice()` shrink-realloc copies on large outputs (e.g. `JSON.stringify`).
    pub fn from_vec_buf(v: Vec<u16>) -> JsStr {
        let len = v.len();
        if len <= INLINE {
            return JsStr::from_slice(&v);
        }
        charge(v.capacity() * 2 + 48);
        let flat = OnceCell::new();
        let _ = flat.set(Flat::Buf(v));
        JsStr::wrap(Rc::new(StrInner { len, hash: std::cell::Cell::new(0), nodes: 0, flat, rope: RefCell::new(None) }))
    }
    /// Returns a pre-interned single-character ASCII `JsStr` with zero heap allocation.
    #[inline(always)]
    pub fn ascii_char(b: u8) -> JsStr {
        debug_assert!(b < 128);
        ASCII_CHARS.with(|tbl| tbl[b as usize].clone())
    }
    #[inline]
    pub fn from_slice(v: &[u16]) -> JsStr {
        let len = v.len();
        if len == 1 && v[0] < 128 {
            return JsStr::ascii_char(v[0] as u8);
        }
        if len <= INLINE {
            if let Some(mut rc) = pop_inline_str() {
                if let Some(inner) = Rc::get_mut(&mut rc) {
                    inner.len = len;
                    inner.hash.set(0);
                    inner.nodes = 0;
                    if let Some(Flat::Inline(n, buf)) = inner.flat.get_mut() {
                        *n = len as u8;
                        buf[..len].copy_from_slice(v);
                        return JsStr::wrap(rc);
                    }
                }
            }
            let mut buf = [0u16; INLINE];
            buf[..len].copy_from_slice(v);
            let flat = OnceCell::new();
            charge(len * 2 + 48);
            let _ = flat.set(Flat::Inline(len as u8, buf));
            return JsStr::wrap(Rc::new(StrInner { len, hash: std::cell::Cell::new(0), nodes: 0, flat, rope: RefCell::new(None) }));
        }
        if len <= 64 {
            if let Some(mut rc) = pop_buf_str() {
                if let Some(inner) = Rc::get_mut(&mut rc) {
                    if let Some(Flat::Buf(vec)) = inner.flat.get_mut() {
                        vec.clear();
                        vec.extend_from_slice(v);
                        inner.len = len;
                        inner.hash.set(0);
                        inner.nodes = 0;
                        return JsStr::wrap(rc);
                    }
                }
            }
            let mut vec = Vec::with_capacity(len.max(32));
            vec.extend_from_slice(v);
            let flat = OnceCell::new();
            charge(vec.capacity() * 2 + 48);
            let _ = flat.set(Flat::Buf(vec));
            return JsStr::wrap(Rc::new(StrInner { len, hash: std::cell::Cell::new(0), nodes: 0, flat, rope: RefCell::new(None) }));
        }
        JsStr::from_units(v.to_vec())
    }
    /// If this string is already stored inline (`Flat::Inline`), returns `(len, &buf)` so callers
    /// like `Array.prototype.join` can perform fixed-width SIMD/register copies with zero `memcpy` call.
    #[inline(always)]
    pub(crate) fn as_inline_buf(&self) -> Option<(usize, &[u16; INLINE])> {
        match self.0.flat.get() {
            Some(Flat::Inline(n, buf)) => Some((*n as usize, buf)),
            _ => None,
        }
    }
    /// Builds `prefix + decimal(v)` directly into a recycled inline `StrInner` buffer when
    /// the combined length fits in `INLINE` (15 UTF-16 units), avoiding intermediate copies.
    #[inline]
    pub fn from_prefix_u32(prefix: &[u16], v: u32) -> JsStr {
        let plen = prefix.len();
        if plen <= INLINE - 10 {
            // Fast path: `plen + dlen <= INLINE` for every `u32` — single pass without `u32_dlen`.
            if let Some(mut rc) = pop_inline_str() {
                if let Some(inner) = Rc::get_mut(&mut rc) {
                    if let Some(Flat::Inline(n, buf)) = inner.flat.get_mut() {
                        // SAFETY: `plen + dlen <= plen + 10 <= INLINE`.
                        let total = unsafe {
                            let dst = buf.as_mut_ptr();
                            copy_short_u16(prefix, dst);
                            plen + write_u32_utf16_len(dst.add(plen), v)
                        };
                        inner.len = total;
                        inner.hash.set(0);
                        inner.nodes = 0;
                        *n = total as u8;
                        return JsStr::wrap(rc);
                    }
                }
            }
            let mut buf = [0u16; INLINE];
            // SAFETY: `plen + dlen <= plen + 10 <= INLINE`.
            let total = unsafe {
                let dst = buf.as_mut_ptr();
                copy_short_u16(prefix, dst);
                plen + write_u32_utf16_len(dst.add(plen), v)
            };
            let flat = OnceCell::new();
            charge(total * 2 + 48);
            let _ = flat.set(Flat::Inline(total as u8, buf));
            return JsStr::wrap(Rc::new(StrInner { len: total, hash: std::cell::Cell::new(0), nodes: 0, flat, rope: RefCell::new(None) }));
        }
        let dlen = u32_dlen(v);
        let total = plen + dlen;
        if total <= INLINE {
            let write_into = |buf: &mut [u16; INLINE]| {
                // SAFETY: `plen + dlen == total <= INLINE`.
                unsafe {
                    let dst = buf.as_mut_ptr();
                    copy_short_u16(prefix, dst);
                    let _ = write_u32_utf16_len(dst.add(plen), v);
                }
            };
            if let Some(mut rc) = pop_inline_str() {
                if let Some(inner) = Rc::get_mut(&mut rc) {
                    inner.len = total;
                    inner.hash.set(0);
                    inner.nodes = 0;
                    if let Some(Flat::Inline(n, buf)) = inner.flat.get_mut() {
                        *n = total as u8;
                        write_into(buf);
                        return JsStr::wrap(rc);
                    }
                }
            }
            let mut buf = [0u16; INLINE];
            write_into(&mut buf);
            let flat = OnceCell::new();
            charge(total * 2 + 48);
            let _ = flat.set(Flat::Inline(total as u8, buf));
            return JsStr::wrap(Rc::new(StrInner { len: total, hash: std::cell::Cell::new(0), nodes: 0, flat, rope: RefCell::new(None) }));
        }
        let mut out = Vec::with_capacity(total);
        // SAFETY: `out.capacity() >= total == plen + dlen`.
        unsafe {
            let dst = out.as_mut_ptr();
            copy_short_u16(prefix, dst);
            let _ = write_u32_utf16_len(dst.add(plen), v);
            out.set_len(total);
        }
        JsStr::from_units(out)
    }
    /// Borrows a recycled large `Vec<u16>` (`>= min_cap`, `<= min_cap * 4`) from the thread-local
    /// cache when available, avoiding OS `mmap` + demand-zero page faults on repeated large outputs.
    #[inline]
    pub(crate) fn take_large_u16_buf(min_cap: usize) -> Vec<u16> {
        if min_cap >= 4096 && min_cap <= 1_048_576 {
            let max_cap = min_cap.saturating_mul(4);
            let reused = STR_LARGE_VEC.with(|c| {
                // SAFETY: thread-local leaf pop; cannot re-enter.
                let pool = unsafe { &mut *c.get() };
                let best = pool
                    .iter()
                    .enumerate()
                    .filter(|(_, v)| v.capacity() >= min_cap && v.capacity() <= max_cap)
                    .min_by_key(|(_, v)| v.capacity())
                    .map(|(i, _)| i);
                best.map(|i| pool.swap_remove(i))
            });
            if let Some(mut buf) = reused {
                buf.clear();
                return buf;
            }
        }
        Vec::with_capacity(min_cap)
    }
    /// Builds `short_latin1_prefix (1..=3 bytes) + decimal(v)` directly into a recycled inline
    /// `StrInner` buffer without touching `consts_ptr` or `prefix.as_slice()`.
    #[inline]
    pub fn from_short_prefix_u32(packed_prefix_and_key: u64) -> JsStr {
        let plen = (packed_prefix_and_key >> 56) as usize;
        let v = packed_prefix_and_key as u32;
        debug_assert!((1..=3).contains(&plen));
        if let Some(mut rc) = pop_inline_str() {
            if let Some(inner) = Rc::get_mut(&mut rc) {
                if let Some(Flat::Inline(n, buf)) = inner.flat.get_mut() {
                    // SAFETY: `plen <= 3` and `dlen <= 10`, so `plen + dlen <= 13 <= INLINE (15)`.
                    let total = unsafe {
                        let dst = buf.as_mut_ptr();
                        write_short_prefix_u16(packed_prefix_and_key, plen, dst);
                        plen + write_u32_utf16_len(dst.add(plen), v)
                    };
                    inner.len = total;
                    inner.hash.set(0);
                    inner.nodes = 0;
                    *n = total as u8;
                    return JsStr::wrap(rc);
                }
            }
        }
        let mut buf = [0u16; INLINE];
        // SAFETY: `plen <= 3` and `dlen <= 10`, so `plen + dlen <= 13 <= INLINE (15)`.
        let total = unsafe {
            let dst = buf.as_mut_ptr();
            write_short_prefix_u16(packed_prefix_and_key, plen, dst);
            plen + write_u32_utf16_len(dst.add(plen), v)
        };
        let flat = OnceCell::new();
        charge(total * 2 + 48);
        let _ = flat.set(Flat::Inline(total as u8, buf));
        JsStr::wrap(Rc::new(StrInner { len: total, hash: std::cell::Cell::new(0), nodes: 0, flat, rope: RefCell::new(None) }))
    }
    /// Non-zero 64-bit fast hash of a UTF-16 code-unit slice (shared with `MapData` stack-key lookup).
    #[inline]
    pub(crate) fn hash_units(sl: &[u16]) -> u64 {
        const SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;
        let len = sl.len();
        let mut acc = (len as u64).wrapping_mul(SEED);
        let bytes = unsafe { std::slice::from_raw_parts(sl.as_ptr() as *const u8, len * 2) };
        let mut p = 0usize;
        while p + 8 <= bytes.len() {
            let w = unsafe { (bytes.as_ptr().add(p) as *const u64).read_unaligned() };
            acc = (acc.rotate_left(5) ^ w).wrapping_mul(SEED);
            p += 8;
        }
        if p < bytes.len() {
            let mut tail = 0u64;
            let rem = bytes.len() - p;
            unsafe {
                std::ptr::copy_nonoverlapping(bytes.as_ptr().add(p), &mut tail as *mut u64 as *mut u8, rem);
            }
            acc = (acc.rotate_left(5) ^ tail).wrapping_mul(SEED);
        }
        acc ^= acc >> 33;
        acc = acc.wrapping_mul(0xff51_afd7_ed55_8ccd);
        acc ^= acc >> 33;
        if acc == 0 { 1 } else { acc }
    }
    /// Cached 64-bit non-zero hash of the UTF-16 code units (for O(1) repeated Map/Set lookups).
    #[inline]
    pub(crate) fn fast_hash(&self) -> u64 {
        let cached = self.0.hash.get();
        if cached != 0 {
            return cached;
        }
        let h = JsStr::hash_units(self.as_slice());
        self.0.hash.set(h);
        h
    }
    /// Pre-populates the cached 64-bit non-zero hash when the caller already computed `hash_units`.
    #[inline]
    pub(crate) fn set_hash(&self, h: u64) {
        self.0.hash.set(h);
    }
    pub fn new(s: &str) -> JsStr {
        if s.len() <= INLINE {
            // At most one UTF-16 unit per UTF-8 byte.
            let mut buf = [0u16; INLINE];
            let mut n = 0;
            for u in s.encode_utf16() {
                buf[n] = u;
                n += 1;
            }
            return JsStr::from_slice(&buf[..n]);
        }
        JsStr::from_units(s.encode_utf16().collect())
    }
    pub fn empty() -> JsStr {
        JsStr::from_units(Vec::new())
    }
    /// Length in UTF-16 code units.
    #[inline(always)]
    pub fn len(&self) -> usize {
        self.0.len
    }
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.0.len == 0
    }
    #[inline(always)]
    pub fn as_slice(&self) -> &[u16] {
        if let Some(f) = self.0.flat.get() {
            return f.as_slice();
        }
        self.as_slice_slow()
    }
    #[cold]
    fn as_slice_slow(&self) -> &[u16] {
        let f = self.0.flat.get_or_init(|| Flat::Heap(self.flatten())).as_slice();
        // The children are no longer needed.
        let old = self.0.rope.borrow_mut().take();
        drop(old);
        f
    }
    fn flatten(&self) -> Box<[u16]> {
        charge(self.0.len * 2);
        let mut out = Vec::with_capacity(self.0.len);
        let mut stack: Vec<JsStr> = Vec::new();
        if let Some(pair) = &*self.0.rope.borrow() {
            stack.push(pair.1.clone());
            stack.push(pair.0.clone());
        }
        while let Some(s) = stack.pop() {
            if let Some(f) = s.0.flat.get() {
                out.extend_from_slice(f.as_slice());
            } else if let Some(pair) = &*s.0.rope.borrow() {
                stack.push(pair.1.clone());
                stack.push(pair.0.clone());
            }
        }
        out.into_boxed_slice()
    }
    /// The code units `start..end` (clamped) as a string. Long results share
    /// this string's storage instead of copying it.
    pub fn substring(&self, start: usize, end: usize) -> JsStr {
        let len = self.len();
        let end = end.min(len);
        let start = start.min(end);
        let n = end - start;
        if n == len {
            return self.clone();
        }
        if n < SLICE_MIN || len > u32::MAX as usize {
            return JsStr::from_slice(&self.as_slice()[start..end]);
        }
        // Make sure this string is flat, then point at its storage (or at
        // the storage this one is itself a slice of).
        let _ = self.as_slice();
        let (parent, base) = match self.0.flat.get() {
            Some(Flat::Slice(p, s, _)) => (p.clone(), *s as usize),
            _ => (self.clone(), 0),
        };
        let flat = OnceCell::new();
        charge(48);
        let _ = flat.set(Flat::Slice(parent, (base + start) as u32, n as u32));
        JsStr::wrap(Rc::new(StrInner { len: n, hash: std::cell::Cell::new(0), nodes: 0, flat, rope: RefCell::new(None) }))
    }
    pub fn ascii_digit(d: usize) -> JsStr {
        thread_local! {
            static DIGITS: [JsStr; 10] = std::array::from_fn(|i| JsStr::from_slice(&[(b'0' + i as u8) as u16]));
        }
        DIGITS.with(|arr| arr[d].clone())
    }
    /// Appends a single UTF-16 code unit in place when this string is uniquely owned,
    /// avoiding refcount/Option churn and TLS `charge()` calls on the common `Flat::Buf` path.
    #[inline(always)]
    pub fn push_unit_in_place(&mut self, u: u16) {
        if let Some(inner) = Rc::get_mut(&mut self.0) {
            if inner.rope.get_mut().is_none() {
                if let Some(Flat::Buf(vec)) = inner.flat.get_mut() {
                    let len = vec.len();
                    if len < vec.capacity() {
                        // SAFETY: `len < vec.capacity()`.
                        unsafe {
                            vec.as_mut_ptr().add(len).write(u);
                            vec.set_len(len + 1);
                        }
                        inner.len = len + 1;
                        inner.hash.set(0);
                        return;
                    }
                }
            }
        }
        let prev = std::mem::replace(self, JsStr::empty());
        *self = prev.append_units_owned(&[u]);
    }
    /// Appends UTF-16 `units` in place when this string is uniquely owned.
    #[inline]
    pub fn push_units_in_place(&mut self, units: &[u16]) {
        if units.is_empty() {
            return;
        }
        if let Some(inner) = Rc::get_mut(&mut self.0) {
            if inner.rope.get_mut().is_none() {
                if let Some(Flat::Buf(vec)) = inner.flat.get_mut() {
                    let len = vec.len();
                    let add = units.len();
                    if len + add <= vec.capacity() {
                        // SAFETY: `len + add <= vec.capacity()`.
                        unsafe {
                            std::ptr::copy_nonoverlapping(units.as_ptr(), vec.as_mut_ptr().add(len), add);
                            vec.set_len(len + add);
                        }
                        inner.len = len + add;
                        inner.hash.set(0);
                        return;
                    }
                }
            }
        }
        let prev = std::mem::replace(self, JsStr::empty());
        *self = prev.append_units_owned(units);
    }
    /// Appends `prefix + decimal(v)` directly into this string's backing buffer when uniquely
    /// owned, avoiding any intermediate stack copy or `Rc` refcount traffic.
    #[inline]
    pub fn push_prefix_u32_in_place(&mut self, prefix: &[u16], v: u32) {
        let plen = prefix.len();
        if let Some(inner) = Rc::get_mut(&mut self.0) {
            if inner.rope.get_mut().is_none() {
                if let Some(Flat::Buf(vec)) = inner.flat.get_mut() {
                    let len = vec.len();
                    if vec.capacity() - len < plen + 10 {
                        grow_flat_buf(vec, plen + 10);
                    }
                    // SAFETY: `vec.capacity() >= len + plen + 10 >= len + plen + dlen`.
                    let add = unsafe {
                        let dst = vec.as_mut_ptr().add(len);
                        copy_short_u16(prefix, dst);
                        plen + write_u32_utf16_len(dst.add(plen), v)
                    };
                    // SAFETY: `len + add <= vec.capacity()` and initialized above.
                    unsafe { vec.set_len(len + add) };
                    inner.len = len + add;
                    inner.hash.set(0);
                    return;
                }
            }
        }
        let mut buf = [0u16; 48];
        if plen + 10 <= buf.len() {
            // SAFETY: `plen + dlen <= plen + 10 <= 48`.
            let add = unsafe {
                let dst = buf.as_mut_ptr();
                copy_short_u16(prefix, dst);
                plen + write_u32_utf16_len(dst.add(plen), v)
            };
            let prev = std::mem::replace(self, JsStr::empty());
            *self = prev.append_units_owned(&buf[..add]);
        } else {
            let suffix = JsStr::from_prefix_u32(prefix, v);
            let prev = std::mem::replace(self, JsStr::empty());
            *self = prev.append_units_owned(suffix.as_slice());
        }
    }
    /// Appends `short_latin1_prefix (1..=3 bytes) + decimal(v)` directly into this string's
    /// uniquely-owned `Flat::Buf` without touching `consts_ptr`, `prefix.as_slice()`, or `u32_dlen`.
    #[inline]
    pub fn push_short_prefix_u32_in_place(&mut self, packed_prefix_and_key: u64) {
        let plen = (packed_prefix_and_key >> 56) as usize;
        let v = packed_prefix_and_key as u32;
        debug_assert!((1..=3).contains(&plen));
        if let Some(inner) = Rc::get_mut(&mut self.0) {
            if inner.rope.get_mut().is_none() {
                if let Some(Flat::Buf(vec)) = inner.flat.get_mut() {
                    let len = vec.len();
                    if vec.capacity() - len < plen + 10 {
                        grow_flat_buf(vec, plen + 10);
                    }
                    // SAFETY: `vec.capacity() >= len + plen + 10 >= len + plen + dlen`.
                    let add = unsafe {
                        let dst = vec.as_mut_ptr().add(len);
                        write_short_prefix_u16(packed_prefix_and_key, plen, dst);
                        plen + write_u32_utf16_len(dst.add(plen), v)
                    };
                    // SAFETY: `len + add <= vec.capacity()` and initialized above.
                    unsafe { vec.set_len(len + add) };
                    inner.len = len + add;
                    inner.hash.set(0);
                    return;
                }
            }
        }
        let mut pbuf = [0u16; 3];
        // SAFETY: `plen in 1..=3`.
        unsafe { write_short_prefix_u16(packed_prefix_and_key, plen, pbuf.as_mut_ptr()) };
        self.push_prefix_u32_in_place(&pbuf[..plen], v);
    }
    /// Ensures this string is a uniquely-owned (`Rc::strong_count == 1`), flat `Flat::Buf`
    /// and returns `(buf_ptr, len, capacity)` for in-place Tier-2A appends.
    #[inline]
    pub(crate) fn ensure_unique_flat_buf(&mut self) -> (*mut u16, usize, usize) {
        if let Some(inner) = Rc::get_mut(&mut self.0) {
            if inner.rope.get_mut().is_none() {
                if let Some(Flat::Buf(vec)) = inner.flat.get_mut() {
                    return (vec.as_mut_ptr(), vec.len(), vec.capacity());
                }
            }
        }
        let sl = self.as_slice();
        let len = sl.len();
        let cap = (len + 64).next_power_of_two().max(64);
        if let Some(mut rc) = pop_buf_str() {
            if let Some(inner) = Rc::get_mut(&mut rc) {
                if let Some(Flat::Buf(v)) = inner.flat.get_mut() {
                    v.clear();
                    if v.capacity() < cap {
                        let old_c = v.capacity();
                        v.reserve(cap - v.len());
                        charge((v.capacity() - old_c) * 2);
                    }
                    v.extend_from_slice(sl);
                    inner.len = len;
                    inner.hash.set(0);
                    inner.nodes = 0;
                    let res = (v.as_mut_ptr(), v.len(), v.capacity());
                    *self = JsStr::wrap(rc);
                    return res;
                }
            }
        }
        let mut vec = Vec::with_capacity(cap);
        vec.extend_from_slice(sl);
        charge(vec.capacity() * 2 + 48);
        let res = (vec.as_mut_ptr(), vec.len(), vec.capacity());
        let flat = OnceCell::new();
        let _ = flat.set(Flat::Buf(vec));
        *self = JsStr::wrap(Rc::new(StrInner {
            len,
            hash: std::cell::Cell::new(0),
            nodes: 0,
            flat,
            rope: RefCell::new(None),
        }));
        res
    }
    /// Commits a new length written in-place into this string's uniquely-owned `Flat::Buf`.
    /// # Safety
    /// Caller must have initialized `vec[old_len..new_len]` and guaranteed `new_len <= vec.capacity()`.
    #[inline]
    pub(crate) unsafe fn commit_flat_buf_len(&mut self, new_len: usize) {
        if let Some(inner) = Rc::get_mut(&mut self.0) {
            if let Some(Flat::Buf(vec)) = inner.flat.get_mut() {
                debug_assert!(new_len <= vec.capacity());
                unsafe { vec.set_len(new_len) };
                inner.len = new_len;
                inner.hash.set(0);
            }
        }
    }
    /// Appends UTF-16 `units` in place when this string is uniquely owned (`Rc::strong_count == 1`),
    /// avoiding rope nodes and per-character allocations in `s += ...` loops while preserving
    /// full immutability whenever the string is shared.
    #[inline]
    pub fn append_units_owned(mut self, units: &[u16]) -> JsStr {
        if units.is_empty() {
            return self;
        }
        if self.is_empty() {
            return JsStr::from_slice(units);
        }
        if let Some(inner) = Rc::get_mut(&mut self.0) {
            if inner.rope.get_mut().is_none() {
                if let Some(flat) = inner.flat.get_mut() {
                    let add = units.len();
                    match flat {
                        Flat::Buf(vec) => {
                            let old_cap = vec.capacity();
                            vec.extend_from_slice(units);
                            let new_cap = vec.capacity();
                            if new_cap > old_cap {
                                charge((new_cap - old_cap) * 2);
                            }
                            inner.len = vec.len();
                            inner.hash.set(0);
                            return self;
                        }
                        Flat::Inline(n, buf) => {
                            let cur = *n as usize;
                            if cur + add <= INLINE {
                                buf[cur..cur + add].copy_from_slice(units);
                                *n = (cur + add) as u8;
                                inner.len = cur + add;
                                inner.hash.set(0);
                                return self;
                            }
                            let cap = (cur + add).next_power_of_two().max(64);
                            let mut vec = Vec::with_capacity(cap);
                            vec.extend_from_slice(&buf[..cur]);
                            vec.extend_from_slice(units);
                            charge(vec.capacity() * 2);
                            inner.len = vec.len();
                            inner.hash.set(0);
                            *flat = Flat::Buf(vec);
                            return self;
                        }
                        Flat::Slice(..) => {
                            let old = flat.as_slice();
                            let cur = old.len();
                            let cap = (cur + add).next_power_of_two().max(64);
                            let mut vec = Vec::with_capacity(cap);
                            vec.extend_from_slice(old);
                            vec.extend_from_slice(units);
                            charge(vec.capacity() * 2);
                            inner.len = vec.len();
                            inner.hash.set(0);
                            *flat = Flat::Buf(vec);
                            return self;
                        }
                        Flat::Heap(b) => {
                            let cur = b.len();
                            let cap = (cur + add).next_power_of_two().max(64);
                            let mut vec = Vec::with_capacity(cap);
                            vec.extend_from_slice(b);
                            vec.extend_from_slice(units);
                            charge((vec.capacity().saturating_sub(cur)) * 2);
                            inner.len = vec.len();
                            inner.hash.set(0);
                            *flat = Flat::Buf(vec);
                            return self;
                        }
                    }
                }
            }
        }
        if units.len() == 1 && units[0] >= b'0' as u16 && units[0] <= b'9' as u16 {
            JsStr::concat(&self, &JsStr::ascii_digit((units[0] - b'0' as u16) as usize))
        } else {
            JsStr::concat(&self, &JsStr::from_slice(units))
        }
    }
    /// Concatenates `b` onto `a`, appending in place when `a` is uniquely owned and `b` is small or `a` is a buffer.
    #[inline]
    pub fn concat_owned(a: JsStr, b: &JsStr) -> JsStr {
        if a.is_empty() {
            return b.clone();
        }
        if b.is_empty() {
            return a;
        }
        if Rc::strong_count(&a.0) == 1 && (b.len() <= 256 || matches!(a.0.flat.get(), Some(Flat::Buf(_)))) {
            return a.append_units_owned(b.as_slice());
        }
        JsStr::concat(&a, b)
    }
    pub fn concat(a: &JsStr, b: &JsStr) -> JsStr {
        if a.is_empty() {
            return b.clone();
        }
        if b.is_empty() {
            return a.clone();
        }
        let len = a.len() + b.len();
        if len <= INLINE {
            let mut buf = [0u16; INLINE];
            buf[..a.len()].copy_from_slice(a.as_slice());
            buf[a.len()..len].copy_from_slice(b.as_slice());
            return JsStr::from_slice(&buf[..len]);
        }
        if len < ROPE_MIN {
            let mut v = Vec::with_capacity(len);
            v.extend_from_slice(a.as_slice());
            v.extend_from_slice(b.as_slice());
            return JsStr::from_units(v);
        }
        let nodes = a.0.nodes.saturating_add(b.0.nodes).saturating_add(1);
        // Keep ropes from fragmenting: `s += 'x'` in a loop would otherwise
        // cost a node per character.
        if nodes > 64 && nodes as usize > len / 64 {
            let mut v = Vec::with_capacity(len);
            v.extend_from_slice(a.as_slice());
            v.extend_from_slice(b.as_slice());
            return JsStr::from_units(v);
        }
        charge(96 + (len >> 4));
        let live_nodes = |s: &JsStr| if s.0.flat.get().is_some() { 0 } else { s.0.nodes };
        let nodes = live_nodes(a).saturating_add(live_nodes(b)).saturating_add(1);
        JsStr::wrap(Rc::new(StrInner { len, hash: std::cell::Cell::new(0), nodes, flat: OnceCell::new(), rope: RefCell::new(Some(Box::new((a.clone(), b.clone())))) }))
    }
    /// Lossy conversion: lone surrogates become U+FFFD.
    pub fn to_rust_string(&self) -> String {
        String::from_utf16_lossy(self.as_slice())
    }
    /// Identity of the underlying storage (for memory accounting).
    pub(crate) fn addr(&self) -> usize {
        Rc::as_ptr(&self.0) as usize
    }
    pub(crate) fn rope_nodes(&self) -> usize {
        if self.0.flat.get().is_some() { 0 } else { self.0.nodes as usize }
    }
    #[inline(always)]
    pub fn ptr_eq(&self, other: &JsStr) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
    pub fn eq_str(&self, s: &str) -> bool {
        let a = self.as_slice();
        let mut it = s.encode_utf16();
        for &u in a {
            if it.next() != Some(u) {
                return false;
            }
        }
        it.next().is_none()
    }
}

impl PartialEq for JsStr {
    #[inline(always)]
    fn eq(&self, other: &JsStr) -> bool {
        self.ptr_eq(other) || (self.len() == other.len() && self.as_slice() == other.as_slice())
    }
}
impl Eq for JsStr {}
// Hashes and compares like its code units, so tables keyed by `JsStr` can be
// searched with a plain slice.
impl std::borrow::Borrow<[u16]> for JsStr {
    fn borrow(&self) -> &[u16] {
        self.as_slice()
    }
}
impl Hash for JsStr {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_slice().hash(state)
    }
}
impl fmt::Debug for JsStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.to_rust_string())
    }
}
impl fmt::Display for JsStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_rust_string())
    }
}
impl From<&str> for JsStr {
    fn from(s: &str) -> JsStr {
        JsStr::new(s)
    }
}

/// A property key as seen by host code ([`crate::HostHooks`]).
#[derive(Clone, Debug, PartialEq)]
pub enum PropertyKey {
    /// A canonical array index (`"0"`, `"17"`, ...).
    Index(u32),
    String(JsStr),
    Symbol(Symbol),
}

impl PropertyKey {
    /// The key as text; `None` for symbols.
    pub fn as_string(&self) -> Option<String> {
        match self {
            PropertyKey::Index(i) => Some(i.to_string()),
            PropertyKey::String(s) => Some(s.to_rust_string()),
            PropertyKey::Symbol(_) => None,
        }
    }
    pub fn as_index(&self) -> Option<u32> {
        match self {
            PropertyKey::Index(i) => Some(*i),
            _ => None,
        }
    }
}

/// Internal property key: array index, interned name or symbol.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub enum PropKey {
    Index(u32),
    Atom(Atom),
    Sym(Symbol),
}

impl From<Atom> for PropKey {
    fn from(a: Atom) -> PropKey {
        PropKey::Atom(a)
    }
}
impl From<Symbol> for PropKey {
    fn from(s: Symbol) -> PropKey {
        PropKey::Sym(s)
    }
}

/// Parses a canonical array index ("0", "42"; no leading zeros; < 2^32 - 1).
pub fn parse_index(s: &[u16]) -> Option<u32> {
    if s.is_empty() || s.len() > 10 {
        return None;
    }
    if s[0] == b'0' as u16 {
        return if s.len() == 1 { Some(0) } else { None };
    }
    let mut n: u64 = 0;
    for &u in s {
        if !(b'0' as u16..=b'9' as u16).contains(&u) {
            return None;
        }
        n = n * 10 + (u - b'0' as u16) as u64;
    }
    if n < u32::MAX as u64 { Some(n as u32) } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::hash::BuildHasher;

    fn units(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn inline_and_heap_strings_agree() {
        let h = |s: &JsStr| crate::fxhash::FxBuildHasher::default().hash_one(s);
        for text in ["", "a", "0123456789", "01234567890", "012345678901", "héllo wörld", "a much longer string than the inline limit"] {
            let ways = [
                JsStr::new(text),
                JsStr::from_units(units(text)),
                JsStr::from_slice(&units(text)),
                // Built by concatenation across the inline / heap / rope boundaries.
                text.char_indices().fold(JsStr::empty(), |acc, (i, c)| JsStr::concat(&acc, &JsStr::new(&text[i..i + c.len_utf8()]))),
            ];
            for w in &ways {
                assert_eq!(w.as_slice(), units(text).as_slice(), "{text:?}");
                assert_eq!(w.len(), units(text).len());
                assert_eq!(w, &ways[0]);
                assert_eq!(h(w), h(&ways[0]), "{text:?}");
                assert_eq!(w.to_rust_string(), text);
            }
        }
        let long = JsStr::new("x".repeat(100).as_str());
        let r = JsStr::concat(&long, &JsStr::new("tail"));
        assert_eq!(r.substring(98, 104).to_rust_string(), "xxtail");
        assert_eq!(r.substring(100, 102).to_rust_string(), "ta");
    }
}

/// Whole-value stores for the interpreter's hot paths.
///
/// A `Value` is 16 bytes: a tag byte and a payload. Written the usual way
/// (`*slot = Value::Number(x)`) that is two stores, one of the tag and one
/// of the payload, and the next instruction of the script, which reads the
/// value back as one 16-byte load, cannot take it from the processor's
/// store buffer: it waits for both stores to reach the cache, a dozen
/// cycles each time. These functions write all 16 bytes with one store, so
/// that the load is forwarded. (Measured: such stalls were a fifth of the
/// time of a counting loop.)
pub(crate) mod store {
    use super::{ObjId, Value};

    const TAG_BOOL: u64 = 2;
    const TAG_NUMBER: u64 = 3;
    const TAG_OBJECT: u64 = 6;

    const _: () = assert!(std::mem::size_of::<Value>() == 16 && std::mem::size_of::<Option<Value>>() == 16);

    #[cfg(target_arch = "x86_64")]
    #[inline(always)]
    unsafe fn words(dst: *mut Value, low: u64, high: u64) {
        use std::arch::x86_64::{__m128i, _mm_set_epi64x, _mm_storeu_si128};
        // SAFETY: the caller's; SSE2 is part of x86-64.
        unsafe { _mm_storeu_si128(dst as *mut __m128i, _mm_set_epi64x(high as i64, low as i64)) }
    }

    /// Writes `Value::Number(x)` to `dst` without dropping what is there.
    ///
    /// # Safety
    /// `dst` is valid for a write of a `Value`, and holds nothing that
    /// needs dropping (it is uninitialised, or a number, boolean, ...).
    #[inline(always)]
    pub(crate) unsafe fn number(dst: *mut Value, x: f64) {
        #[cfg(target_arch = "x86_64")]
        unsafe {
            words(dst, TAG_NUMBER, x.to_bits())
        }
        #[cfg(not(target_arch = "x86_64"))]
        unsafe {
            dst.write(Value::Number(x))
        }
    }

    /// Writes `Value::Bool(b)`; see [`number`] for the contract.
    #[inline(always)]
    pub(crate) unsafe fn boolean(dst: *mut Value, b: bool) {
        #[cfg(target_arch = "x86_64")]
        unsafe {
            words(dst, TAG_BOOL | (b as u64) << 8, 0)
        }
        #[cfg(not(target_arch = "x86_64"))]
        unsafe {
            dst.write(Value::Bool(b))
        }
    }

    /// Writes `Value::Object(o)`; see [`number`] for the contract.
    #[inline(always)]
    pub(crate) unsafe fn object(dst: *mut Value, o: ObjId) {
        #[cfg(target_arch = "x86_64")]
        unsafe {
            words(dst, TAG_OBJECT | (o.0 as u64) << 32, 0)
        }
        #[cfg(not(target_arch = "x86_64"))]
        unsafe {
            dst.write(Value::Object(o))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// The hand-made bit patterns are the values they claim to be.
        #[test]
        fn stores_make_the_values_they_say() {
            let mut slot = std::mem::MaybeUninit::<Value>::uninit();
            for x in [0.0, -0.0, 1.5, f64::NAN, f64::INFINITY, 4294967296.0] {
                unsafe { number(slot.as_mut_ptr(), x) };
                match unsafe { slot.assume_init_ref() } {
                    Value::Number(y) => assert_eq!(x.to_bits(), y.to_bits()),
                    _ => panic!("not a number"),
                }
            }
            for b in [false, true] {
                unsafe { boolean(slot.as_mut_ptr(), b) };
                assert!(matches!(unsafe { slot.assume_init_ref() }, Value::Bool(v) if *v == b));
            }
            for id in [0u32, 1, 0xdead_beef, u32::MAX] {
                unsafe { object(slot.as_mut_ptr(), ObjId(id)) };
                assert!(matches!(unsafe { slot.assume_init_ref() }, Value::Object(o) if o.0 == id));
            }
            // An `Option<Value>` slot (a register, an environment slot) that
            // is `Some` has the value's own bytes.
            let mut opt: Option<Value> = Some(Value::Undefined);
            unsafe { number(&mut opt as *mut Option<Value> as *mut Value, 7.0) };
            assert!(matches!(opt, Some(Value::Number(n)) if n == 7.0));
        }
    }
}
