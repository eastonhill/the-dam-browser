//! The interpreter's instructions: what function bodies are translated to.
//!
//! A function's frame is a row of 64-bit slots: its parameters, its other
//! locals, then its operand stack. The validator knows how high the stack
//! is before every instruction, so every operand has a fixed slot, and an
//! instruction names the slots it reads and writes (`R3`) instead of
//! pushing and popping. Structured control flow becomes jumps to
//! instruction indices. The numeric instructions are listed once, in
//! `numeric_instructions!`, with their opcode, signature and meaning; the
//! list gives the validator its types and the interpreter its code.

use crate::module::ValType;
use crate::store::Trap;

/// The slots a numeric instruction uses: the result goes to `d`, the
/// operands come from `a` and `b`. An instruction of three operands reads
/// the first from `d` (which is where it sits on the stack).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct R3 {
    pub d: u32,
    pub a: u32,
    pub b: u32,
}

/// A v128 value: its 16 bytes as one little-endian number.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct V(pub u128);

/// A value of a type as the interpreter keeps it, in the slots of a
/// frame. `i32` and `f32` use the low half of a slot (the high half is
/// zero); a reference is 0 for null, else an address plus one or the
/// embedder's handle for an externref; a `v128` takes two slots.
pub(crate) trait Val: Copy {
    const TY: ValType;
    /// # Safety
    /// `regs + i` (and the next slot for a v128) must be in the frame.
    unsafe fn get(regs: *const u64, i: u32) -> Self;
    /// # Safety
    /// As for `get`.
    unsafe fn put(self, regs: *mut u64, i: u32);
}

macro_rules! val {
    ($t:ty, $ty:ident, |$v:ident| $from:expr, |$s:ident| $to:expr) => {
        impl Val for $t {
            const TY: ValType = ValType::$ty;
            #[inline(always)]
            unsafe fn get(regs: *const u64, i: u32) -> $t {
                let $v = unsafe { *regs.add(i as usize) };
                $from
            }
            #[inline(always)]
            unsafe fn put(self, regs: *mut u64, i: u32) {
                let $s = self;
                unsafe { *regs.add(i as usize) = $to };
            }
        }
    };
}
val!(i32, I32, |v| v as i32, |s| s as u32 as u64);
val!(u32, I32, |v| v as u32, |s| s as u64);
val!(bool, I32, |v| v as u32 != 0, |s| s as u64);
val!(i64, I64, |v| v as i64, |s| s as u64);
val!(u64, I64, |v| v, |s| s);
val!(f32, F32, |v| f32::from_bits(v as u32), |s| s.to_bits() as u64);
val!(f64, F64, |v| f64::from_bits(v), |s| s.to_bits());

impl Val for V {
    const TY: ValType = ValType::V128;
    #[inline(always)]
    unsafe fn get(regs: *const u64, i: u32) -> V {
        let (lo, hi) = unsafe { (*regs.add(i as usize), *regs.add(i as usize + 1)) };
        V(u128::from(lo) | (u128::from(hi) << 64))
    }
    #[inline(always)]
    unsafe fn put(self, regs: *mut u64, i: u32) {
        unsafe {
            *regs.add(i as usize) = self.0 as u64;
            *regs.add(i as usize + 1) = (self.0 >> 64) as u64;
        }
    }
}

// ----- Lanes of a v128 -------------------------------------------------------------------------

pub(crate) trait Lane: Copy + Default {
    const BYTES: usize;
    fn read(b: &[u8]) -> Self;
    fn write(self, b: &mut [u8]);
}
macro_rules! lane {
    ($($t:ty),*) => {$(
        impl Lane for $t {
            const BYTES: usize = size_of::<$t>();
            #[inline(always)]
            fn read(b: &[u8]) -> $t {
                <$t>::from_le_bytes(b.try_into().expect("lane"))
            }
            #[inline(always)]
            fn write(self, b: &mut [u8]) {
                b.copy_from_slice(&self.to_le_bytes());
            }
        }
    )*};
}
lane!(i8, u8, i16, u16, i32, u32, i64, u64, f32, f64);

impl V {
    #[inline(always)]
    pub(crate) fn lanes<T: Lane, const N: usize>(self) -> [T; N] {
        let b = self.0.to_le_bytes();
        std::array::from_fn(|i| T::read(&b[i * T::BYTES..(i + 1) * T::BYTES]))
    }
    #[inline(always)]
    pub(crate) fn from_lanes<T: Lane, const N: usize>(l: [T; N]) -> V {
        let mut b = [0u8; 16];
        for (i, x) in l.iter().enumerate() {
            x.write(&mut b[i * T::BYTES..(i + 1) * T::BYTES]);
        }
        V(u128::from_le_bytes(b))
    }
}

#[inline(always)]
fn map<T: Lane, const N: usize>(a: V, f: impl Fn(T) -> T) -> V {
    V::from_lanes::<T, N>(a.lanes::<T, N>().map(f))
}
#[inline(always)]
fn zip<T: Lane, const N: usize>(a: V, b: V, f: impl Fn(T, T) -> T) -> V {
    let (x, y) = (a.lanes::<T, N>(), b.lanes::<T, N>());
    V::from_lanes::<T, N>(std::array::from_fn(|i| f(x[i], y[i])))
}
/// A comparison, lane by lane: all ones where it holds.
#[inline(always)]
fn cmp<T: Lane, const N: usize>(a: V, b: V, f: impl Fn(T, T) -> bool) -> V {
    let (x, y) = (a.lanes::<T, N>(), b.lanes::<T, N>());
    let mut out = [0u8; 16];
    for i in 0..N {
        if f(x[i], y[i]) {
            out[i * T::BYTES..(i + 1) * T::BYTES].fill(0xff);
        }
    }
    V(u128::from_le_bytes(out))
}
#[inline(always)]
fn splat<T: Lane, const N: usize>(x: T) -> V {
    V::from_lanes::<T, N>([x; N])
}
/// Shift every lane by `s` modulo the lane's width.
#[inline(always)]
fn shift<T: Lane, const N: usize>(a: V, s: u32, f: impl Fn(T, u32) -> T) -> V {
    let bits = (T::BYTES * 8) as u32;
    map::<T, N>(a, |x| f(x, s % bits))
}
#[inline(always)]
fn all_true<T: Lane + PartialEq, const N: usize>(a: V) -> bool {
    a.lanes::<T, N>().iter().all(|x| *x != T::default())
}
/// The top bit of every lane, lane 0 in bit 0.
#[inline(always)]
fn bitmask<T: Lane, const N: usize>(a: V) -> u32 {
    let b = a.0.to_le_bytes();
    (0..N).fold(0, |m, i| m | (u32::from(b[(i + 1) * T::BYTES - 1] >> 7) << i))
}
/// Build N lanes from a function of the lane index.
#[inline(always)]
fn build<T: Lane, const N: usize>(f: impl Fn(usize) -> T) -> V {
    V::from_lanes::<T, N>(std::array::from_fn(f))
}
fn sat_i8(x: i32) -> i8 {
    x.clamp(-128, 127) as i8
}
fn sat_u8(x: i32) -> u8 {
    x.clamp(0, 255) as u8
}
fn sat_i16(x: i32) -> i16 {
    x.clamp(-32768, 32767) as i16
}
fn sat_u16(x: i32) -> u16 {
    x.clamp(0, 65535) as u16
}
fn q15mulr(a: i16, b: i16) -> i16 {
    sat_i16((i32::from(a) * i32::from(b) + 0x4000) >> 15)
}
/// Rounding that keeps a NaN quiet: a signalling NaN comes out quiet (an
/// arithmetic NaN), whatever the library routine does with it.
fn trunc32(a: f32) -> f32 {
    if a.is_nan() { f32::from_bits(a.to_bits() | 0x0040_0000) } else { a.trunc() }
}
fn nearest32(a: f32) -> f32 {
    if a.is_nan() { f32::from_bits(a.to_bits() | 0x0040_0000) } else { a.round_ties_even() }
}
fn trunc64(a: f64) -> f64 {
    if a.is_nan() { f64::from_bits(a.to_bits() | 0x0008_0000_0000_0000) } else { a.trunc() }
}
fn nearest64(a: f64) -> f64 {
    if a.is_nan() { f64::from_bits(a.to_bits() | 0x0008_0000_0000_0000) } else { a.round_ties_even() }
}
fn f32_pmin(a: f32, b: f32) -> f32 {
    if b < a { b } else { a }
}
fn f32_pmax(a: f32, b: f32) -> f32 {
    if a < b { b } else { a }
}
fn f64_pmin(a: f64, b: f64) -> f64 {
    if b < a { b } else { a }
}
fn f64_pmax(a: f64, b: f64) -> f64 {
    if a < b { b } else { a }
}
fn f32_min(a: f32, b: f32) -> f32 {
    fmin(a, b, a.is_nan(), b.is_nan(), a.is_sign_negative())
}
fn f32_max(a: f32, b: f32) -> f32 {
    fmax(a, b, a.is_nan(), b.is_nan(), a.is_sign_negative())
}
fn f64_min(a: f64, b: f64) -> f64 {
    fmin(a, b, a.is_nan(), b.is_nan(), a.is_sign_negative())
}
fn f64_max(a: f64, b: f64) -> f64 {
    fmax(a, b, a.is_nan(), b.is_nan(), a.is_sign_negative())
}
fn swizzle(a: V, s: V) -> V {
    let (x, i) = (a.lanes::<u8, 16>(), s.lanes::<u8, 16>());
    build::<u8, 16>(|n| if i[n] < 16 { x[i[n] as usize] } else { 0 })
}
fn bitselect(a: V, b: V, c: V) -> V {
    V((a.0 & c.0) | (b.0 & !c.0))
}

// ----- The instructions -------------------------------------------------------------------------

macro_rules! numeric_body {
    ($regs:ident, $r:ident, ($a:ident : $ta:ty) -> $res:ty $body:block) => {{
        let $a = unsafe { <$ta as Val>::get($regs, $r.a) };
        let v: $res = $body;
        unsafe { v.put($regs, $r.d) };
    }};
    ($regs:ident, $r:ident, ($a:ident : $ta:ty, $b:ident : $tb:ty) -> $res:ty $body:block) => {{
        let $a = unsafe { <$ta as Val>::get($regs, $r.a) };
        let $b = unsafe { <$tb as Val>::get($regs, $r.b) };
        let v: $res = $body;
        unsafe { v.put($regs, $r.d) };
    }};
    ($regs:ident, $r:ident, ($a:ident : $ta:ty, $b:ident : $tb:ty, $c:ident : $tc:ty) -> $res:ty $body:block) => {{
        let $a = unsafe { <$ta as Val>::get($regs, $r.d) };
        let $b = unsafe { <$tb as Val>::get($regs, $r.a) };
        let $c = unsafe { <$tc as Val>::get($regs, $r.b) };
        let v: $res = $body;
        unsafe { v.put($regs, $r.d) };
    }};
}

macro_rules! numeric_instructions {
    ($( $code:literal $name:ident ($($arg:ident : $t:ty),+) -> $r:ty $body:block )*) => {
        #[derive(Clone, Copy, Debug, PartialEq)]
        pub enum Instr {
            Unreachable,
            Jump(u32),
            /// Jump to `t` if slot `c` (an i32) is not zero.
            JumpIfNz { c: u32, t: u32 },
            JumpIfZ { c: u32, t: u32 },
            /// Jump to `t` if 64-bit reference slot `c` is null (0) or non-null.
            JumpIfRefNull { c: u32, t: u32 },
            JumpIfRefNonNull { c: u32, t: u32 },
            /// Jump by slot `c` through branch table `table`; the values
            /// the label takes start at slot `from`.
            BrTable { c: u32, table: u32, from: u32 },
            /// Return the `n` slots from `from` on.
            Return { from: u32, n: u32 },
            /// Call function `f` with its frame at slot `base`, where the
            /// arguments are and the results will be.
            Call { f: u32, base: u32 },
            /// Call through `site` of the function's indirect call sites.
            CallIndirect { site: u32, base: u32 },
            ReturnCall { f: u32, base: u32 },
            ReturnCallIndirect { site: u32, base: u32 },
            CallRef { fref: u32, base: u32 },
            ReturnCallRef { fref: u32, base: u32 },
            Copy { d: u32, s: u32 },
            Copy2 { d: u32, s: u32 },
            Const { d: u32, lo: u32, hi: u32 },
            /// A v128 constant from the function's list.
            ConstV128 { d: u32, k: u32 },
            /// `d` keeps its value if slot `c` is not zero, else gets `b`'s.
            Select { d: u32, b: u32, c: u32 },
            Select2 { d: u32, b: u32, c: u32 },
            GlobalGet { d: u32, g: u32 },
            GlobalSet { s: u32, g: u32 },
            GlobalGet2 { d: u32, g: u32 },
            GlobalSet2 { s: u32, g: u32 },
            TableGet { d: u32, i: u32, t: u32 },
            TableSet { i: u32, v: u32, t: u32 },
            // Loads and stores of memory 0 with an offset below 2^32: the
            // address is in slot `a`, the value in `d` / `v`.
            I32Load { d: u32, a: u32, o: u32 },
            I64Load { d: u32, a: u32, o: u32 },
            F32Load { d: u32, a: u32, o: u32 },
            F64Load { d: u32, a: u32, o: u32 },
            I32Load8S { d: u32, a: u32, o: u32 },
            I32Load8U { d: u32, a: u32, o: u32 },
            I32Load16S { d: u32, a: u32, o: u32 },
            I32Load16U { d: u32, a: u32, o: u32 },
            I64Load8S { d: u32, a: u32, o: u32 },
            I64Load8U { d: u32, a: u32, o: u32 },
            I64Load16S { d: u32, a: u32, o: u32 },
            I64Load16U { d: u32, a: u32, o: u32 },
            I64Load32S { d: u32, a: u32, o: u32 },
            I64Load32U { d: u32, a: u32, o: u32 },
            V128Load { d: u32, a: u32, o: u32 },
            I32Store { a: u32, v: u32, o: u32 },
            I64Store { a: u32, v: u32, o: u32 },
            I32Store8 { a: u32, v: u32, o: u32 },
            I32Store16 { a: u32, v: u32, o: u32 },
            I64Store8 { a: u32, v: u32, o: u32 },
            I64Store16 { a: u32, v: u32, o: u32 },
            I64Store32 { a: u32, v: u32, o: u32 },
            V128Store { a: u32, v: u32, o: u32 },
            /// Any other memory access: what it is, and its memory and
            /// offset, are in the function's list of sites.
            MemAccess { x: u32, a: u32, site: u32 },
            /// An atomic instruction (the threads proposal): its operands
            /// are in the slots from `base` on, its result goes to `base`,
            /// and the rest is in the function's list of sites.
            Atomic { base: u32, site: u32 },
            AtomicFence,
            MemorySize { d: u32, mem: u32 },
            MemoryGrow { d: u32, s: u32, mem: u32 },
            // Bulk operations: their operands are in the slots from `base` on.
            MemoryInit { base: u32, seg: u32, mem: u32 },
            DataDrop(u32),
            MemoryCopy { base: u32, dst: u32, src: u32 },
            MemoryFill { base: u32, mem: u32 },
            TableInit { base: u32, elem: u32, table: u32 },
            ElemDrop(u32),
            TableCopy { base: u32, dst: u32, src: u32 },
            /// (value, delta) at `base`; the old size goes to `base`.
            TableGrow { base: u32, t: u32 },
            TableSize { d: u32, t: u32 },
            TableFill { base: u32, t: u32 },
            RefIsNull { d: u32, a: u32 },
            RefFunc { d: u32, f: u32 },
            RefEq { d: u32, a: u32, b: u32 },
            RefAsNonNull { d: u32, a: u32 },
            // GC struct, array, cast, and i31 operations (0xfb).
            StructNew { base: u32, ty: u32 },
            StructNewDefault { d: u32, ty: u32 },
            StructGet { d: u32, a: u32, off: u32 },
            StructGet2 { d: u32, a: u32, off: u32 },
            StructGetS8 { d: u32, a: u32, off: u32 },
            StructGetU8 { d: u32, a: u32, off: u32 },
            StructGetS16 { d: u32, a: u32, off: u32 },
            StructGetU16 { d: u32, a: u32, off: u32 },
            StructSet { a: u32, v: u32, off: u32 },
            StructSet2 { a: u32, v: u32, off: u32 },
            StructSet8 { a: u32, v: u32, off: u32 },
            StructSet16 { a: u32, v: u32, off: u32 },
            ArrayNewDefault { d: u32, len: u32, ty: u32 },
            /// Initializer at `base`, length at `base + elem_slots`; result at `base`.
            ArrayNew { base: u32, ty: u32 },
            /// `n` elements at `base..`; result at `base`.
            ArrayNewFixed { base: u32, ty: u32, n: u32 },
            ArrayNewData { base: u32, ty: u32, seg: u32 },
            ArrayNewElem { base: u32, ty: u32, elem: u32 },
            ArrayGet { d: u32, a: u32, i: u32 },
            ArrayGet2 { d: u32, a: u32, i: u32 },
            ArrayGetS8 { d: u32, a: u32, i: u32 },
            ArrayGetU8 { d: u32, a: u32, i: u32 },
            ArrayGetS16 { d: u32, a: u32, i: u32 },
            ArrayGetU16 { d: u32, a: u32, i: u32 },
            ArraySet { a: u32, i: u32, v: u32 },
            ArraySet2 { a: u32, i: u32, v: u32 },
            ArrayLen { d: u32, a: u32 },
            ArrayFill { base: u32 },
            ArrayCopy { base: u32 },
            ArrayInitData { base: u32, seg: u32 },
            ArrayInitElem { base: u32, elem: u32 },
            RefTest { d: u32, a: u32, site: u32 },
            RefCast { d: u32, a: u32, site: u32 },
            BrOnCast { a: u32, t: u32, site: u32 },
            BrOnCastFail { a: u32, t: u32, site: u32 },
            RefI31 { d: u32, a: u32 },
            I31GetS { d: u32, a: u32 },
            I31GetU { d: u32, a: u32 },
            /// Throw tag `tag` with the payload in the slots from `base` on.
            Throw { tag: u32, base: u32 },
            ThrowRef { s: u32 },
            /// `l` is the lane and what kind of lane (see exec.rs).
            ExtractLane { d: u32, a: u32, l: u32 },
            /// `d` holds the vector; the lane's new value is in `b`.
            ReplaceLane { d: u32, b: u32, l: u32 },
            /// `d` holds the first vector; the lanes are constant `k`.
            Shuffle { d: u32, b: u32, k: u32 },
            /// i64.add128 and the like: operands and results from `base` on.
            Wide { base: u32, op: u32 },
            // Fused instructions (see compile.rs): an operand is a constant.
            I32AddImm { d: u32, a: u32, k: u32 },
            I32AndImm { d: u32, a: u32, k: u32 },
            I32ShlImm { d: u32, a: u32, k: u32 },
            I32ShrSImm { d: u32, a: u32, k: u32 },
            I32ShrUImm { d: u32, a: u32, k: u32 },
            I64AddImm { d: u32, a: u32, k: u32 },
            /// Jump to `t` if the i32 comparison of slots `a` and `b` holds
            /// (or does not, for the `Not` forms).
            BrI32Eq { a: u32, b: u32, t: u32 },
            BrI32Ne { a: u32, b: u32, t: u32 },
            BrI32LtS { a: u32, b: u32, t: u32 },
            BrI32LtU { a: u32, b: u32, t: u32 },
            BrI32GtS { a: u32, b: u32, t: u32 },
            BrI32GtU { a: u32, b: u32, t: u32 },
            BrI32LeS { a: u32, b: u32, t: u32 },
            BrI32LeU { a: u32, b: u32, t: u32 },
            BrI32GeS { a: u32, b: u32, t: u32 },
            BrI32GeU { a: u32, b: u32, t: u32 },
            $($name(R3),)*
        }

        /// The numeric instruction with this opcode (`0xfc00 + n` for the
        /// ones behind the 0xfc prefix, `0xfd0000 + n` for SIMD), with its
        /// operand and result types.
        pub(crate) fn numeric(code: u32) -> Option<(fn(R3) -> Instr, &'static [ValType], ValType)> {
            Some(match code {
                $($code => {
                    const PARAMS: &[ValType] = &[$(<$t as Val>::TY),+];
                    (Instr::$name as fn(R3) -> Instr, PARAMS, <$r as Val>::TY)
                })*
                _ => return None,
            })
        }

        impl Instr {
            /// The slot a numeric instruction writes.
            pub(crate) fn numeric_dest(&mut self) -> Option<&mut u32> {
                match self {
                    $(Instr::$name(r) => Some(&mut r.d),)*
                    _ => None,
                }
            }
        }

        /// Run a numeric instruction on the frame at `regs`.
        #[inline(always)]
        pub(crate) fn exec_numeric(instr: Instr, regs: *mut u64) -> Result<(), Trap> {
            match instr {
                $(Instr::$name(r) => numeric_body!(regs, r, ($($arg : $t),+) -> $r $body),)*
                _ => unreachable!("not a numeric instruction"),
            }
            Ok(())
        }
    };
}

/// Float to integer, trapping: `lo < x < hi` (as f64, where both bounds
/// are exact) is the range whose truncation fits.
macro_rules! trunc {
    ($x:expr, $lo:expr, $hi:expr, $t:ty) => {{
        let x = $x as f64;
        if x.is_nan() {
            return Err(Trap::InvalidConversion);
        }
        if !(x > $lo && x < $hi) {
            return Err(Trap::IntegerOverflow);
        }
        x as $t
    }};
}

fn fmin<T: PartialOrd + Copy + std::ops::Add<Output = T>>(a: T, b: T, a_nan: bool, b_nan: bool, a_neg: bool) -> T {
    if a_nan || b_nan {
        a + b
    } else if a < b || (a == b && a_neg) {
        a
    } else {
        b
    }
}
fn fmax<T: PartialOrd + Copy + std::ops::Add<Output = T>>(a: T, b: T, a_nan: bool, b_nan: bool, a_neg: bool) -> T {
    if a_nan || b_nan {
        a + b
    } else if a > b || (a == b && !a_neg) {
        a
    } else {
        b
    }
}

const I32_LO: f64 = -2147483649.0;
const I32_HI: f64 = 2147483648.0;
const U32_HI: f64 = 4294967296.0;
// Just below -2^63 there is no f64, so the bound is the next one down.
const I64_LO: f64 = -9223372036854777856.0;
const I64_HI: f64 = 9223372036854775808.0;
const U64_HI: f64 = 18446744073709551616.0;

numeric_instructions! {
    0x45 I32Eqz(a: u32) -> bool { a == 0 }
    0x46 I32Eq(a: u32, b: u32) -> bool { a == b }
    0x47 I32Ne(a: u32, b: u32) -> bool { a != b }
    0x48 I32LtS(a: i32, b: i32) -> bool { a < b }
    0x49 I32LtU(a: u32, b: u32) -> bool { a < b }
    0x4a I32GtS(a: i32, b: i32) -> bool { a > b }
    0x4b I32GtU(a: u32, b: u32) -> bool { a > b }
    0x4c I32LeS(a: i32, b: i32) -> bool { a <= b }
    0x4d I32LeU(a: u32, b: u32) -> bool { a <= b }
    0x4e I32GeS(a: i32, b: i32) -> bool { a >= b }
    0x4f I32GeU(a: u32, b: u32) -> bool { a >= b }
    0x50 I64Eqz(a: u64) -> bool { a == 0 }
    0x51 I64Eq(a: u64, b: u64) -> bool { a == b }
    0x52 I64Ne(a: u64, b: u64) -> bool { a != b }
    0x53 I64LtS(a: i64, b: i64) -> bool { a < b }
    0x54 I64LtU(a: u64, b: u64) -> bool { a < b }
    0x55 I64GtS(a: i64, b: i64) -> bool { a > b }
    0x56 I64GtU(a: u64, b: u64) -> bool { a > b }
    0x57 I64LeS(a: i64, b: i64) -> bool { a <= b }
    0x58 I64LeU(a: u64, b: u64) -> bool { a <= b }
    0x59 I64GeS(a: i64, b: i64) -> bool { a >= b }
    0x5a I64GeU(a: u64, b: u64) -> bool { a >= b }
    0x5b F32Eq(a: f32, b: f32) -> bool { a == b }
    0x5c F32Ne(a: f32, b: f32) -> bool { a != b }
    0x5d F32Lt(a: f32, b: f32) -> bool { a < b }
    0x5e F32Gt(a: f32, b: f32) -> bool { a > b }
    0x5f F32Le(a: f32, b: f32) -> bool { a <= b }
    0x60 F32Ge(a: f32, b: f32) -> bool { a >= b }
    0x61 F64Eq(a: f64, b: f64) -> bool { a == b }
    0x62 F64Ne(a: f64, b: f64) -> bool { a != b }
    0x63 F64Lt(a: f64, b: f64) -> bool { a < b }
    0x64 F64Gt(a: f64, b: f64) -> bool { a > b }
    0x65 F64Le(a: f64, b: f64) -> bool { a <= b }
    0x66 F64Ge(a: f64, b: f64) -> bool { a >= b }

    0x67 I32Clz(a: u32) -> u32 { a.leading_zeros() }
    0x68 I32Ctz(a: u32) -> u32 { a.trailing_zeros() }
    0x69 I32Popcnt(a: u32) -> u32 { a.count_ones() }
    0x6a I32Add(a: u32, b: u32) -> u32 { a.wrapping_add(b) }
    0x6b I32Sub(a: u32, b: u32) -> u32 { a.wrapping_sub(b) }
    0x6c I32Mul(a: u32, b: u32) -> u32 { a.wrapping_mul(b) }
    0x6d I32DivS(a: i32, b: i32) -> i32 {
        if b == 0 {
            return Err(Trap::DivisionByZero);
        }
        match a.checked_div(b) {
            Some(v) => v,
            None => return Err(Trap::IntegerOverflow),
        }
    }
    0x6e I32DivU(a: u32, b: u32) -> u32 {
        if b == 0 {
            return Err(Trap::DivisionByZero);
        }
        a / b
    }
    0x6f I32RemS(a: i32, b: i32) -> i32 {
        if b == 0 {
            return Err(Trap::DivisionByZero);
        }
        a.wrapping_rem(b)
    }
    0x70 I32RemU(a: u32, b: u32) -> u32 {
        if b == 0 {
            return Err(Trap::DivisionByZero);
        }
        a % b
    }
    0x71 I32And(a: u32, b: u32) -> u32 { a & b }
    0x72 I32Or(a: u32, b: u32) -> u32 { a | b }
    0x73 I32Xor(a: u32, b: u32) -> u32 { a ^ b }
    0x74 I32Shl(a: u32, b: u32) -> u32 { a.wrapping_shl(b) }
    0x75 I32ShrS(a: i32, b: u32) -> i32 { a.wrapping_shr(b) }
    0x76 I32ShrU(a: u32, b: u32) -> u32 { a.wrapping_shr(b) }
    0x77 I32Rotl(a: u32, b: u32) -> u32 { a.rotate_left(b & 31) }
    0x78 I32Rotr(a: u32, b: u32) -> u32 { a.rotate_right(b & 31) }

    0x79 I64Clz(a: u64) -> u64 { u64::from(a.leading_zeros()) }
    0x7a I64Ctz(a: u64) -> u64 { u64::from(a.trailing_zeros()) }
    0x7b I64Popcnt(a: u64) -> u64 { u64::from(a.count_ones()) }
    0x7c I64Add(a: u64, b: u64) -> u64 { a.wrapping_add(b) }
    0x7d I64Sub(a: u64, b: u64) -> u64 { a.wrapping_sub(b) }
    0x7e I64Mul(a: u64, b: u64) -> u64 { a.wrapping_mul(b) }
    0x7f I64DivS(a: i64, b: i64) -> i64 {
        if b == 0 {
            return Err(Trap::DivisionByZero);
        }
        match a.checked_div(b) {
            Some(v) => v,
            None => return Err(Trap::IntegerOverflow),
        }
    }
    0x80 I64DivU(a: u64, b: u64) -> u64 {
        if b == 0 {
            return Err(Trap::DivisionByZero);
        }
        a / b
    }
    0x81 I64RemS(a: i64, b: i64) -> i64 {
        if b == 0 {
            return Err(Trap::DivisionByZero);
        }
        a.wrapping_rem(b)
    }
    0x82 I64RemU(a: u64, b: u64) -> u64 {
        if b == 0 {
            return Err(Trap::DivisionByZero);
        }
        a % b
    }
    0x83 I64And(a: u64, b: u64) -> u64 { a & b }
    0x84 I64Or(a: u64, b: u64) -> u64 { a | b }
    0x85 I64Xor(a: u64, b: u64) -> u64 { a ^ b }
    0x86 I64Shl(a: u64, b: u64) -> u64 { a.wrapping_shl(b as u32) }
    0x87 I64ShrS(a: i64, b: u64) -> i64 { a.wrapping_shr(b as u32) }
    0x88 I64ShrU(a: u64, b: u64) -> u64 { a.wrapping_shr(b as u32) }
    0x89 I64Rotl(a: u64, b: u64) -> u64 { a.rotate_left((b & 63) as u32) }
    0x8a I64Rotr(a: u64, b: u64) -> u64 { a.rotate_right((b & 63) as u32) }

    0x8b F32Abs(a: f32) -> f32 { a.abs() }
    0x8c F32Neg(a: f32) -> f32 { -a }
    0x8d F32Ceil(a: f32) -> f32 { a.ceil() }
    0x8e F32Floor(a: f32) -> f32 { a.floor() }
    0x8f F32Trunc(a: f32) -> f32 { trunc32(a) }
    0x90 F32Nearest(a: f32) -> f32 { nearest32(a) }
    0x91 F32Sqrt(a: f32) -> f32 { a.sqrt() }
    0x92 F32Add(a: f32, b: f32) -> f32 { a + b }
    0x93 F32Sub(a: f32, b: f32) -> f32 { a - b }
    0x94 F32Mul(a: f32, b: f32) -> f32 { a * b }
    0x95 F32Div(a: f32, b: f32) -> f32 { a / b }
    0x96 F32Min(a: f32, b: f32) -> f32 { fmin(a, b, a.is_nan(), b.is_nan(), a.is_sign_negative()) }
    0x97 F32Max(a: f32, b: f32) -> f32 { fmax(a, b, a.is_nan(), b.is_nan(), a.is_sign_negative()) }
    0x98 F32Copysign(a: f32, b: f32) -> f32 { a.copysign(b) }

    0x99 F64Abs(a: f64) -> f64 { a.abs() }
    0x9a F64Neg(a: f64) -> f64 { -a }
    0x9b F64Ceil(a: f64) -> f64 { a.ceil() }
    0x9c F64Floor(a: f64) -> f64 { a.floor() }
    0x9d F64Trunc(a: f64) -> f64 { trunc64(a) }
    0x9e F64Nearest(a: f64) -> f64 { nearest64(a) }
    0x9f F64Sqrt(a: f64) -> f64 { a.sqrt() }
    0xa0 F64Add(a: f64, b: f64) -> f64 { a + b }
    0xa1 F64Sub(a: f64, b: f64) -> f64 { a - b }
    0xa2 F64Mul(a: f64, b: f64) -> f64 { a * b }
    0xa3 F64Div(a: f64, b: f64) -> f64 { a / b }
    0xa4 F64Min(a: f64, b: f64) -> f64 { fmin(a, b, a.is_nan(), b.is_nan(), a.is_sign_negative()) }
    0xa5 F64Max(a: f64, b: f64) -> f64 { fmax(a, b, a.is_nan(), b.is_nan(), a.is_sign_negative()) }
    0xa6 F64Copysign(a: f64, b: f64) -> f64 { a.copysign(b) }

    0xa7 I32WrapI64(a: u64) -> u32 { a as u32 }
    0xa8 I32TruncF32S(a: f32) -> i32 { trunc!(a, I32_LO, I32_HI, i32) }
    0xa9 I32TruncF32U(a: f32) -> u32 { trunc!(a, -1.0, U32_HI, u32) }
    0xaa I32TruncF64S(a: f64) -> i32 { trunc!(a, I32_LO, I32_HI, i32) }
    0xab I32TruncF64U(a: f64) -> u32 { trunc!(a, -1.0, U32_HI, u32) }
    0xac I64ExtendI32S(a: i32) -> i64 { i64::from(a) }
    0xad I64ExtendI32U(a: u32) -> u64 { u64::from(a) }
    0xae I64TruncF32S(a: f32) -> i64 { trunc!(a, I64_LO, I64_HI, i64) }
    0xaf I64TruncF32U(a: f32) -> u64 { trunc!(a, -1.0, U64_HI, u64) }
    0xb0 I64TruncF64S(a: f64) -> i64 { trunc!(a, I64_LO, I64_HI, i64) }
    0xb1 I64TruncF64U(a: f64) -> u64 { trunc!(a, -1.0, U64_HI, u64) }
    0xb2 F32ConvertI32S(a: i32) -> f32 { a as f32 }
    0xb3 F32ConvertI32U(a: u32) -> f32 { a as f32 }
    0xb4 F32ConvertI64S(a: i64) -> f32 { a as f32 }
    0xb5 F32ConvertI64U(a: u64) -> f32 { a as f32 }
    0xb6 F32DemoteF64(a: f64) -> f32 { a as f32 }
    0xb7 F64ConvertI32S(a: i32) -> f64 { f64::from(a) }
    0xb8 F64ConvertI32U(a: u32) -> f64 { f64::from(a) }
    0xb9 F64ConvertI64S(a: i64) -> f64 { a as f64 }
    0xba F64ConvertI64U(a: u64) -> f64 { a as f64 }
    0xbb F64PromoteF32(a: f32) -> f64 { f64::from(a) }
    0xbc I32ReinterpretF32(a: f32) -> u32 { a.to_bits() }
    0xbd I64ReinterpretF64(a: f64) -> u64 { a.to_bits() }
    0xbe F32ReinterpretI32(a: u32) -> f32 { f32::from_bits(a) }
    0xbf F64ReinterpretI64(a: u64) -> f64 { f64::from_bits(a) }
    0xc0 I32Extend8S(a: u32) -> i32 { i32::from(a as i8) }
    0xc1 I32Extend16S(a: u32) -> i32 { i32::from(a as i16) }
    0xc2 I64Extend8S(a: u64) -> i64 { i64::from(a as i8) }
    0xc3 I64Extend16S(a: u64) -> i64 { i64::from(a as i16) }
    0xc4 I64Extend32S(a: u64) -> i64 { i64::from(a as i32) }

    // Saturating conversions: Rust's `as` is exactly this.
    0xfc00 I32TruncSatF32S(a: f32) -> i32 { a as i32 }
    0xfc01 I32TruncSatF32U(a: f32) -> u32 { a as u32 }
    0xfc02 I32TruncSatF64S(a: f64) -> i32 { a as i32 }
    0xfc03 I32TruncSatF64U(a: f64) -> u32 { a as u32 }
    0xfc04 I64TruncSatF32S(a: f32) -> i64 { a as i64 }
    0xfc05 I64TruncSatF32U(a: f32) -> u64 { a as u64 }
    0xfc06 I64TruncSatF64S(a: f64) -> i64 { a as i64 }
    0xfc07 I64TruncSatF64U(a: f64) -> u64 { a as u64 }

    // ----- SIMD (0xfd prefix) -----
    0xfd000e I8x16Swizzle(a: V, s: V) -> V { swizzle(a, s) }
    0xfd000f I8x16Splat(x: u32) -> V { splat::<u8, 16>(x as u8) }
    0xfd0010 I16x8Splat(x: u32) -> V { splat::<u16, 8>(x as u16) }
    0xfd0011 I32x4Splat(x: u32) -> V { splat::<u32, 4>(x) }
    0xfd0012 I64x2Splat(x: u64) -> V { splat::<u64, 2>(x) }
    0xfd0013 F32x4Splat(x: f32) -> V { splat::<f32, 4>(x) }
    0xfd0014 F64x2Splat(x: f64) -> V { splat::<f64, 2>(x) }

    0xfd0023 I8x16Eq(a: V, b: V) -> V { cmp::<i8, 16>(a, b, |x, y| x == y) }
    0xfd0024 I8x16Ne(a: V, b: V) -> V { cmp::<i8, 16>(a, b, |x, y| x != y) }
    0xfd0025 I8x16LtS(a: V, b: V) -> V { cmp::<i8, 16>(a, b, |x, y| x < y) }
    0xfd0026 I8x16LtU(a: V, b: V) -> V { cmp::<u8, 16>(a, b, |x, y| x < y) }
    0xfd0027 I8x16GtS(a: V, b: V) -> V { cmp::<i8, 16>(a, b, |x, y| x > y) }
    0xfd0028 I8x16GtU(a: V, b: V) -> V { cmp::<u8, 16>(a, b, |x, y| x > y) }
    0xfd0029 I8x16LeS(a: V, b: V) -> V { cmp::<i8, 16>(a, b, |x, y| x <= y) }
    0xfd002a I8x16LeU(a: V, b: V) -> V { cmp::<u8, 16>(a, b, |x, y| x <= y) }
    0xfd002b I8x16GeS(a: V, b: V) -> V { cmp::<i8, 16>(a, b, |x, y| x >= y) }
    0xfd002c I8x16GeU(a: V, b: V) -> V { cmp::<u8, 16>(a, b, |x, y| x >= y) }
    0xfd002d I16x8Eq(a: V, b: V) -> V { cmp::<i16, 8>(a, b, |x, y| x == y) }
    0xfd002e I16x8Ne(a: V, b: V) -> V { cmp::<i16, 8>(a, b, |x, y| x != y) }
    0xfd002f I16x8LtS(a: V, b: V) -> V { cmp::<i16, 8>(a, b, |x, y| x < y) }
    0xfd0030 I16x8LtU(a: V, b: V) -> V { cmp::<u16, 8>(a, b, |x, y| x < y) }
    0xfd0031 I16x8GtS(a: V, b: V) -> V { cmp::<i16, 8>(a, b, |x, y| x > y) }
    0xfd0032 I16x8GtU(a: V, b: V) -> V { cmp::<u16, 8>(a, b, |x, y| x > y) }
    0xfd0033 I16x8LeS(a: V, b: V) -> V { cmp::<i16, 8>(a, b, |x, y| x <= y) }
    0xfd0034 I16x8LeU(a: V, b: V) -> V { cmp::<u16, 8>(a, b, |x, y| x <= y) }
    0xfd0035 I16x8GeS(a: V, b: V) -> V { cmp::<i16, 8>(a, b, |x, y| x >= y) }
    0xfd0036 I16x8GeU(a: V, b: V) -> V { cmp::<u16, 8>(a, b, |x, y| x >= y) }
    0xfd0037 I32x4Eq(a: V, b: V) -> V { cmp::<i32, 4>(a, b, |x, y| x == y) }
    0xfd0038 I32x4Ne(a: V, b: V) -> V { cmp::<i32, 4>(a, b, |x, y| x != y) }
    0xfd0039 I32x4LtS(a: V, b: V) -> V { cmp::<i32, 4>(a, b, |x, y| x < y) }
    0xfd003a I32x4LtU(a: V, b: V) -> V { cmp::<u32, 4>(a, b, |x, y| x < y) }
    0xfd003b I32x4GtS(a: V, b: V) -> V { cmp::<i32, 4>(a, b, |x, y| x > y) }
    0xfd003c I32x4GtU(a: V, b: V) -> V { cmp::<u32, 4>(a, b, |x, y| x > y) }
    0xfd003d I32x4LeS(a: V, b: V) -> V { cmp::<i32, 4>(a, b, |x, y| x <= y) }
    0xfd003e I32x4LeU(a: V, b: V) -> V { cmp::<u32, 4>(a, b, |x, y| x <= y) }
    0xfd003f I32x4GeS(a: V, b: V) -> V { cmp::<i32, 4>(a, b, |x, y| x >= y) }
    0xfd0040 I32x4GeU(a: V, b: V) -> V { cmp::<u32, 4>(a, b, |x, y| x >= y) }
    0xfd0041 F32x4Eq(a: V, b: V) -> V { cmp::<f32, 4>(a, b, |x, y| x == y) }
    0xfd0042 F32x4Ne(a: V, b: V) -> V { cmp::<f32, 4>(a, b, |x, y| x != y) }
    0xfd0043 F32x4Lt(a: V, b: V) -> V { cmp::<f32, 4>(a, b, |x, y| x < y) }
    0xfd0044 F32x4Gt(a: V, b: V) -> V { cmp::<f32, 4>(a, b, |x, y| x > y) }
    0xfd0045 F32x4Le(a: V, b: V) -> V { cmp::<f32, 4>(a, b, |x, y| x <= y) }
    0xfd0046 F32x4Ge(a: V, b: V) -> V { cmp::<f32, 4>(a, b, |x, y| x >= y) }
    0xfd0047 F64x2Eq(a: V, b: V) -> V { cmp::<f64, 2>(a, b, |x, y| x == y) }
    0xfd0048 F64x2Ne(a: V, b: V) -> V { cmp::<f64, 2>(a, b, |x, y| x != y) }
    0xfd0049 F64x2Lt(a: V, b: V) -> V { cmp::<f64, 2>(a, b, |x, y| x < y) }
    0xfd004a F64x2Gt(a: V, b: V) -> V { cmp::<f64, 2>(a, b, |x, y| x > y) }
    0xfd004b F64x2Le(a: V, b: V) -> V { cmp::<f64, 2>(a, b, |x, y| x <= y) }
    0xfd004c F64x2Ge(a: V, b: V) -> V { cmp::<f64, 2>(a, b, |x, y| x >= y) }

    0xfd004d V128Not(a: V) -> V { V(!a.0) }
    0xfd004e V128And(a: V, b: V) -> V { V(a.0 & b.0) }
    0xfd004f V128AndNot(a: V, b: V) -> V { V(a.0 & !b.0) }
    0xfd0050 V128Or(a: V, b: V) -> V { V(a.0 | b.0) }
    0xfd0051 V128Xor(a: V, b: V) -> V { V(a.0 ^ b.0) }
    0xfd0052 V128Bitselect(a: V, b: V, c: V) -> V { bitselect(a, b, c) }
    0xfd0053 V128AnyTrue(a: V) -> bool { a.0 != 0 }

    0xfd005e F32x4DemoteF64x2Zero(a: V) -> V { let x = a.lanes::<f64, 2>(); V::from_lanes::<f32, 4>([x[0] as f32, x[1] as f32, 0.0, 0.0]) }
    0xfd005f F64x2PromoteLowF32x4(a: V) -> V { let x = a.lanes::<f32, 4>(); V::from_lanes::<f64, 2>([f64::from(x[0]), f64::from(x[1])]) }

    0xfd0060 I8x16Abs(a: V) -> V { map::<i8, 16>(a, |x| x.wrapping_abs()) }
    0xfd0061 I8x16Neg(a: V) -> V { map::<i8, 16>(a, |x| x.wrapping_neg()) }
    0xfd0062 I8x16Popcnt(a: V) -> V { map::<u8, 16>(a, |x| x.count_ones() as u8) }
    0xfd0063 I8x16AllTrue(a: V) -> bool { all_true::<u8, 16>(a) }
    0xfd0064 I8x16Bitmask(a: V) -> u32 { bitmask::<u8, 16>(a) }
    0xfd0065 I8x16NarrowI16x8S(a: V, b: V) -> V { let (x, y) = (a.lanes::<i16, 8>(), b.lanes::<i16, 8>()); build::<i8, 16>(|i| sat_i8(i32::from(if i < 8 { x[i] } else { y[i - 8] }))) }
    0xfd0066 I8x16NarrowI16x8U(a: V, b: V) -> V { let (x, y) = (a.lanes::<i16, 8>(), b.lanes::<i16, 8>()); build::<u8, 16>(|i| sat_u8(i32::from(if i < 8 { x[i] } else { y[i - 8] }))) }
    0xfd0067 F32x4Ceil(a: V) -> V { map::<f32, 4>(a, f32::ceil) }
    0xfd0068 F32x4Floor(a: V) -> V { map::<f32, 4>(a, f32::floor) }
    0xfd0069 F32x4Trunc(a: V) -> V { map::<f32, 4>(a, trunc32) }
    0xfd006a F32x4Nearest(a: V) -> V { map::<f32, 4>(a, nearest32) }
    0xfd006b I8x16Shl(a: V, s: u32) -> V { shift::<u8, 16>(a, s, |x, s| x << s) }
    0xfd006c I8x16ShrS(a: V, s: u32) -> V { shift::<i8, 16>(a, s, |x, s| x >> s) }
    0xfd006d I8x16ShrU(a: V, s: u32) -> V { shift::<u8, 16>(a, s, |x, s| x >> s) }
    0xfd006e I8x16Add(a: V, b: V) -> V { zip::<u8, 16>(a, b, u8::wrapping_add) }
    0xfd006f I8x16AddSatS(a: V, b: V) -> V { zip::<i8, 16>(a, b, i8::saturating_add) }
    0xfd0070 I8x16AddSatU(a: V, b: V) -> V { zip::<u8, 16>(a, b, u8::saturating_add) }
    0xfd0071 I8x16Sub(a: V, b: V) -> V { zip::<u8, 16>(a, b, u8::wrapping_sub) }
    0xfd0072 I8x16SubSatS(a: V, b: V) -> V { zip::<i8, 16>(a, b, i8::saturating_sub) }
    0xfd0073 I8x16SubSatU(a: V, b: V) -> V { zip::<u8, 16>(a, b, u8::saturating_sub) }
    0xfd0074 F64x2Ceil(a: V) -> V { map::<f64, 2>(a, f64::ceil) }
    0xfd0075 F64x2Floor(a: V) -> V { map::<f64, 2>(a, f64::floor) }
    0xfd0076 I8x16MinS(a: V, b: V) -> V { zip::<i8, 16>(a, b, i8::min) }
    0xfd0077 I8x16MinU(a: V, b: V) -> V { zip::<u8, 16>(a, b, u8::min) }
    0xfd0078 I8x16MaxS(a: V, b: V) -> V { zip::<i8, 16>(a, b, i8::max) }
    0xfd0079 I8x16MaxU(a: V, b: V) -> V { zip::<u8, 16>(a, b, u8::max) }
    0xfd007a F64x2Trunc(a: V) -> V { map::<f64, 2>(a, trunc64) }
    0xfd007b I8x16AvgrU(a: V, b: V) -> V { zip::<u8, 16>(a, b, |x, y| ((u16::from(x) + u16::from(y) + 1) / 2) as u8) }
    0xfd007c I16x8ExtaddPairwiseI8x16S(a: V) -> V { let x = a.lanes::<i8, 16>(); build::<i16, 8>(|i| i16::from(x[2 * i]) + i16::from(x[2 * i + 1])) }
    0xfd007d I16x8ExtaddPairwiseI8x16U(a: V) -> V { let x = a.lanes::<u8, 16>(); build::<u16, 8>(|i| u16::from(x[2 * i]) + u16::from(x[2 * i + 1])) }
    0xfd007e I32x4ExtaddPairwiseI16x8S(a: V) -> V { let x = a.lanes::<i16, 8>(); build::<i32, 4>(|i| i32::from(x[2 * i]) + i32::from(x[2 * i + 1])) }
    0xfd007f I32x4ExtaddPairwiseI16x8U(a: V) -> V { let x = a.lanes::<u16, 8>(); build::<u32, 4>(|i| u32::from(x[2 * i]) + u32::from(x[2 * i + 1])) }

    0xfd0080 I16x8Abs(a: V) -> V { map::<i16, 8>(a, |x| x.wrapping_abs()) }
    0xfd0081 I16x8Neg(a: V) -> V { map::<i16, 8>(a, |x| x.wrapping_neg()) }
    0xfd0082 I16x8Q15mulrSatS(a: V, b: V) -> V { zip::<i16, 8>(a, b, q15mulr) }
    0xfd0083 I16x8AllTrue(a: V) -> bool { all_true::<u16, 8>(a) }
    0xfd0084 I16x8Bitmask(a: V) -> u32 { bitmask::<u16, 8>(a) }
    0xfd0085 I16x8NarrowI32x4S(a: V, b: V) -> V { let (x, y) = (a.lanes::<i32, 4>(), b.lanes::<i32, 4>()); build::<i16, 8>(|i| sat_i16(if i < 4 { x[i] } else { y[i - 4] })) }
    0xfd0086 I16x8NarrowI32x4U(a: V, b: V) -> V { let (x, y) = (a.lanes::<i32, 4>(), b.lanes::<i32, 4>()); build::<u16, 8>(|i| sat_u16(if i < 4 { x[i] } else { y[i - 4] })) }
    0xfd0087 I16x8ExtendLowI8x16S(a: V) -> V { let x = a.lanes::<i8, 16>(); build::<i16, 8>(|i| i16::from(x[i])) }
    0xfd0088 I16x8ExtendHighI8x16S(a: V) -> V { let x = a.lanes::<i8, 16>(); build::<i16, 8>(|i| i16::from(x[i + 8])) }
    0xfd0089 I16x8ExtendLowI8x16U(a: V) -> V { let x = a.lanes::<u8, 16>(); build::<u16, 8>(|i| u16::from(x[i])) }
    0xfd008a I16x8ExtendHighI8x16U(a: V) -> V { let x = a.lanes::<u8, 16>(); build::<u16, 8>(|i| u16::from(x[i + 8])) }
    0xfd008b I16x8Shl(a: V, s: u32) -> V { shift::<u16, 8>(a, s, |x, s| x << s) }
    0xfd008c I16x8ShrS(a: V, s: u32) -> V { shift::<i16, 8>(a, s, |x, s| x >> s) }
    0xfd008d I16x8ShrU(a: V, s: u32) -> V { shift::<u16, 8>(a, s, |x, s| x >> s) }
    0xfd008e I16x8Add(a: V, b: V) -> V { zip::<u16, 8>(a, b, u16::wrapping_add) }
    0xfd008f I16x8AddSatS(a: V, b: V) -> V { zip::<i16, 8>(a, b, i16::saturating_add) }
    0xfd0090 I16x8AddSatU(a: V, b: V) -> V { zip::<u16, 8>(a, b, u16::saturating_add) }
    0xfd0091 I16x8Sub(a: V, b: V) -> V { zip::<u16, 8>(a, b, u16::wrapping_sub) }
    0xfd0092 I16x8SubSatS(a: V, b: V) -> V { zip::<i16, 8>(a, b, i16::saturating_sub) }
    0xfd0093 I16x8SubSatU(a: V, b: V) -> V { zip::<u16, 8>(a, b, u16::saturating_sub) }
    0xfd0094 F64x2Nearest(a: V) -> V { map::<f64, 2>(a, nearest64) }
    0xfd0095 I16x8Mul(a: V, b: V) -> V { zip::<u16, 8>(a, b, u16::wrapping_mul) }
    0xfd0096 I16x8MinS(a: V, b: V) -> V { zip::<i16, 8>(a, b, i16::min) }
    0xfd0097 I16x8MinU(a: V, b: V) -> V { zip::<u16, 8>(a, b, u16::min) }
    0xfd0098 I16x8MaxS(a: V, b: V) -> V { zip::<i16, 8>(a, b, i16::max) }
    0xfd0099 I16x8MaxU(a: V, b: V) -> V { zip::<u16, 8>(a, b, u16::max) }
    0xfd009b I16x8AvgrU(a: V, b: V) -> V { zip::<u16, 8>(a, b, |x, y| ((u32::from(x) + u32::from(y) + 1) / 2) as u16) }
    0xfd009c I16x8ExtmulLowI8x16S(a: V, b: V) -> V { let (x, y) = (a.lanes::<i8, 16>(), b.lanes::<i8, 16>()); build::<i16, 8>(|i| i16::from(x[i]) * i16::from(y[i])) }
    0xfd009d I16x8ExtmulHighI8x16S(a: V, b: V) -> V { let (x, y) = (a.lanes::<i8, 16>(), b.lanes::<i8, 16>()); build::<i16, 8>(|i| i16::from(x[i + 8]) * i16::from(y[i + 8])) }
    0xfd009e I16x8ExtmulLowI8x16U(a: V, b: V) -> V { let (x, y) = (a.lanes::<u8, 16>(), b.lanes::<u8, 16>()); build::<u16, 8>(|i| u16::from(x[i]) * u16::from(y[i])) }
    0xfd009f I16x8ExtmulHighI8x16U(a: V, b: V) -> V { let (x, y) = (a.lanes::<u8, 16>(), b.lanes::<u8, 16>()); build::<u16, 8>(|i| u16::from(x[i + 8]) * u16::from(y[i + 8])) }

    0xfd00a0 I32x4Abs(a: V) -> V { map::<i32, 4>(a, |x| x.wrapping_abs()) }
    0xfd00a1 I32x4Neg(a: V) -> V { map::<i32, 4>(a, |x| x.wrapping_neg()) }
    0xfd00a3 I32x4AllTrue(a: V) -> bool { all_true::<u32, 4>(a) }
    0xfd00a4 I32x4Bitmask(a: V) -> u32 { bitmask::<u32, 4>(a) }
    0xfd00a7 I32x4ExtendLowI16x8S(a: V) -> V { let x = a.lanes::<i16, 8>(); build::<i32, 4>(|i| i32::from(x[i])) }
    0xfd00a8 I32x4ExtendHighI16x8S(a: V) -> V { let x = a.lanes::<i16, 8>(); build::<i32, 4>(|i| i32::from(x[i + 4])) }
    0xfd00a9 I32x4ExtendLowI16x8U(a: V) -> V { let x = a.lanes::<u16, 8>(); build::<u32, 4>(|i| u32::from(x[i])) }
    0xfd00aa I32x4ExtendHighI16x8U(a: V) -> V { let x = a.lanes::<u16, 8>(); build::<u32, 4>(|i| u32::from(x[i + 4])) }
    0xfd00ab I32x4Shl(a: V, s: u32) -> V { shift::<u32, 4>(a, s, |x, s| x << s) }
    0xfd00ac I32x4ShrS(a: V, s: u32) -> V { shift::<i32, 4>(a, s, |x, s| x >> s) }
    0xfd00ad I32x4ShrU(a: V, s: u32) -> V { shift::<u32, 4>(a, s, |x, s| x >> s) }
    0xfd00ae I32x4Add(a: V, b: V) -> V { zip::<u32, 4>(a, b, u32::wrapping_add) }
    0xfd00b1 I32x4Sub(a: V, b: V) -> V { zip::<u32, 4>(a, b, u32::wrapping_sub) }
    0xfd00b5 I32x4Mul(a: V, b: V) -> V { zip::<u32, 4>(a, b, u32::wrapping_mul) }
    0xfd00b6 I32x4MinS(a: V, b: V) -> V { zip::<i32, 4>(a, b, i32::min) }
    0xfd00b7 I32x4MinU(a: V, b: V) -> V { zip::<u32, 4>(a, b, u32::min) }
    0xfd00b8 I32x4MaxS(a: V, b: V) -> V { zip::<i32, 4>(a, b, i32::max) }
    0xfd00b9 I32x4MaxU(a: V, b: V) -> V { zip::<u32, 4>(a, b, u32::max) }
    0xfd00ba I32x4DotI16x8S(a: V, b: V) -> V { let (x, y) = (a.lanes::<i16, 8>(), b.lanes::<i16, 8>()); build::<i32, 4>(|i| (i32::from(x[2 * i]) * i32::from(y[2 * i])).wrapping_add(i32::from(x[2 * i + 1]) * i32::from(y[2 * i + 1]))) }
    0xfd00bc I32x4ExtmulLowI16x8S(a: V, b: V) -> V { let (x, y) = (a.lanes::<i16, 8>(), b.lanes::<i16, 8>()); build::<i32, 4>(|i| i32::from(x[i]) * i32::from(y[i])) }
    0xfd00bd I32x4ExtmulHighI16x8S(a: V, b: V) -> V { let (x, y) = (a.lanes::<i16, 8>(), b.lanes::<i16, 8>()); build::<i32, 4>(|i| i32::from(x[i + 4]) * i32::from(y[i + 4])) }
    0xfd00be I32x4ExtmulLowI16x8U(a: V, b: V) -> V { let (x, y) = (a.lanes::<u16, 8>(), b.lanes::<u16, 8>()); build::<u32, 4>(|i| u32::from(x[i]) * u32::from(y[i])) }
    0xfd00bf I32x4ExtmulHighI16x8U(a: V, b: V) -> V { let (x, y) = (a.lanes::<u16, 8>(), b.lanes::<u16, 8>()); build::<u32, 4>(|i| u32::from(x[i + 4]) * u32::from(y[i + 4])) }

    0xfd00c0 I64x2Abs(a: V) -> V { map::<i64, 2>(a, |x| x.wrapping_abs()) }
    0xfd00c1 I64x2Neg(a: V) -> V { map::<i64, 2>(a, |x| x.wrapping_neg()) }
    0xfd00c3 I64x2AllTrue(a: V) -> bool { all_true::<u64, 2>(a) }
    0xfd00c4 I64x2Bitmask(a: V) -> u32 { bitmask::<u64, 2>(a) }
    0xfd00c7 I64x2ExtendLowI32x4S(a: V) -> V { let x = a.lanes::<i32, 4>(); build::<i64, 2>(|i| i64::from(x[i])) }
    0xfd00c8 I64x2ExtendHighI32x4S(a: V) -> V { let x = a.lanes::<i32, 4>(); build::<i64, 2>(|i| i64::from(x[i + 2])) }
    0xfd00c9 I64x2ExtendLowI32x4U(a: V) -> V { let x = a.lanes::<u32, 4>(); build::<u64, 2>(|i| u64::from(x[i])) }
    0xfd00ca I64x2ExtendHighI32x4U(a: V) -> V { let x = a.lanes::<u32, 4>(); build::<u64, 2>(|i| u64::from(x[i + 2])) }
    0xfd00cb I64x2Shl(a: V, s: u32) -> V { shift::<u64, 2>(a, s, |x, s| x << s) }
    0xfd00cc I64x2ShrS(a: V, s: u32) -> V { shift::<i64, 2>(a, s, |x, s| x >> s) }
    0xfd00cd I64x2ShrU(a: V, s: u32) -> V { shift::<u64, 2>(a, s, |x, s| x >> s) }
    0xfd00ce I64x2Add(a: V, b: V) -> V { zip::<u64, 2>(a, b, u64::wrapping_add) }
    0xfd00d1 I64x2Sub(a: V, b: V) -> V { zip::<u64, 2>(a, b, u64::wrapping_sub) }
    0xfd00d5 I64x2Mul(a: V, b: V) -> V { zip::<u64, 2>(a, b, u64::wrapping_mul) }
    0xfd00d6 I64x2Eq(a: V, b: V) -> V { cmp::<i64, 2>(a, b, |x, y| x == y) }
    0xfd00d7 I64x2Ne(a: V, b: V) -> V { cmp::<i64, 2>(a, b, |x, y| x != y) }
    0xfd00d8 I64x2LtS(a: V, b: V) -> V { cmp::<i64, 2>(a, b, |x, y| x < y) }
    0xfd00d9 I64x2GtS(a: V, b: V) -> V { cmp::<i64, 2>(a, b, |x, y| x > y) }
    0xfd00da I64x2LeS(a: V, b: V) -> V { cmp::<i64, 2>(a, b, |x, y| x <= y) }
    0xfd00db I64x2GeS(a: V, b: V) -> V { cmp::<i64, 2>(a, b, |x, y| x >= y) }
    0xfd00dc I64x2ExtmulLowI32x4S(a: V, b: V) -> V { let (x, y) = (a.lanes::<i32, 4>(), b.lanes::<i32, 4>()); build::<i64, 2>(|i| i64::from(x[i]) * i64::from(y[i])) }
    0xfd00dd I64x2ExtmulHighI32x4S(a: V, b: V) -> V { let (x, y) = (a.lanes::<i32, 4>(), b.lanes::<i32, 4>()); build::<i64, 2>(|i| i64::from(x[i + 2]) * i64::from(y[i + 2])) }
    0xfd00de I64x2ExtmulLowI32x4U(a: V, b: V) -> V { let (x, y) = (a.lanes::<u32, 4>(), b.lanes::<u32, 4>()); build::<u64, 2>(|i| u64::from(x[i]) * u64::from(y[i])) }
    0xfd00df I64x2ExtmulHighI32x4U(a: V, b: V) -> V { let (x, y) = (a.lanes::<u32, 4>(), b.lanes::<u32, 4>()); build::<u64, 2>(|i| u64::from(x[i + 2]) * u64::from(y[i + 2])) }

    0xfd00e0 F32x4Abs(a: V) -> V { map::<f32, 4>(a, f32::abs) }
    0xfd00e1 F32x4Neg(a: V) -> V { map::<f32, 4>(a, |x| -x) }
    0xfd00e3 F32x4Sqrt(a: V) -> V { map::<f32, 4>(a, f32::sqrt) }
    0xfd00e4 F32x4Add(a: V, b: V) -> V { zip::<f32, 4>(a, b, |x, y| x + y) }
    0xfd00e5 F32x4Sub(a: V, b: V) -> V { zip::<f32, 4>(a, b, |x, y| x - y) }
    0xfd00e6 F32x4Mul(a: V, b: V) -> V { zip::<f32, 4>(a, b, |x, y| x * y) }
    0xfd00e7 F32x4Div(a: V, b: V) -> V { zip::<f32, 4>(a, b, |x, y| x / y) }
    0xfd00e8 F32x4Min(a: V, b: V) -> V { zip::<f32, 4>(a, b, f32_min) }
    0xfd00e9 F32x4Max(a: V, b: V) -> V { zip::<f32, 4>(a, b, f32_max) }
    0xfd00ea F32x4Pmin(a: V, b: V) -> V { zip::<f32, 4>(a, b, f32_pmin) }
    0xfd00eb F32x4Pmax(a: V, b: V) -> V { zip::<f32, 4>(a, b, f32_pmax) }
    0xfd00ec F64x2Abs(a: V) -> V { map::<f64, 2>(a, f64::abs) }
    0xfd00ed F64x2Neg(a: V) -> V { map::<f64, 2>(a, |x| -x) }
    0xfd00ef F64x2Sqrt(a: V) -> V { map::<f64, 2>(a, f64::sqrt) }
    0xfd00f0 F64x2Add(a: V, b: V) -> V { zip::<f64, 2>(a, b, |x, y| x + y) }
    0xfd00f1 F64x2Sub(a: V, b: V) -> V { zip::<f64, 2>(a, b, |x, y| x - y) }
    0xfd00f2 F64x2Mul(a: V, b: V) -> V { zip::<f64, 2>(a, b, |x, y| x * y) }
    0xfd00f3 F64x2Div(a: V, b: V) -> V { zip::<f64, 2>(a, b, |x, y| x / y) }
    0xfd00f4 F64x2Min(a: V, b: V) -> V { zip::<f64, 2>(a, b, f64_min) }
    0xfd00f5 F64x2Max(a: V, b: V) -> V { zip::<f64, 2>(a, b, f64_max) }
    0xfd00f6 F64x2Pmin(a: V, b: V) -> V { zip::<f64, 2>(a, b, f64_pmin) }
    0xfd00f7 F64x2Pmax(a: V, b: V) -> V { zip::<f64, 2>(a, b, f64_pmax) }
    0xfd00f8 I32x4TruncSatF32x4S(a: V) -> V { let x = a.lanes::<f32, 4>(); build::<i32, 4>(|i| x[i] as i32) }
    0xfd00f9 I32x4TruncSatF32x4U(a: V) -> V { let x = a.lanes::<f32, 4>(); build::<u32, 4>(|i| x[i] as u32) }
    0xfd00fa F32x4ConvertI32x4S(a: V) -> V { let x = a.lanes::<i32, 4>(); build::<f32, 4>(|i| x[i] as f32) }
    0xfd00fb F32x4ConvertI32x4U(a: V) -> V { let x = a.lanes::<u32, 4>(); build::<f32, 4>(|i| x[i] as f32) }
    0xfd00fc I32x4TruncSatF64x2SZero(a: V) -> V { let x = a.lanes::<f64, 2>(); build::<i32, 4>(|i| if i < 2 { x[i] as i32 } else { 0 }) }
    0xfd00fd I32x4TruncSatF64x2UZero(a: V) -> V { let x = a.lanes::<f64, 2>(); build::<u32, 4>(|i| if i < 2 { x[i] as u32 } else { 0 }) }
    0xfd00fe F64x2ConvertLowI32x4S(a: V) -> V { let x = a.lanes::<i32, 4>(); build::<f64, 2>(|i| f64::from(x[i])) }
    0xfd00ff F64x2ConvertLowI32x4U(a: V) -> V { let x = a.lanes::<u32, 4>(); build::<f64, 2>(|i| f64::from(x[i])) }

    // Relaxed SIMD: each takes one of the results the proposal allows.
    0xfd0100 I8x16RelaxedSwizzle(a: V, s: V) -> V { swizzle(a, s) }
    0xfd0101 I32x4RelaxedTruncF32x4S(a: V) -> V { let x = a.lanes::<f32, 4>(); build::<i32, 4>(|i| x[i] as i32) }
    0xfd0102 I32x4RelaxedTruncF32x4U(a: V) -> V { let x = a.lanes::<f32, 4>(); build::<u32, 4>(|i| x[i] as u32) }
    0xfd0103 I32x4RelaxedTruncF64x2SZero(a: V) -> V { let x = a.lanes::<f64, 2>(); build::<i32, 4>(|i| if i < 2 { x[i] as i32 } else { 0 }) }
    0xfd0104 I32x4RelaxedTruncF64x2UZero(a: V) -> V { let x = a.lanes::<f64, 2>(); build::<u32, 4>(|i| if i < 2 { x[i] as u32 } else { 0 }) }
    0xfd0105 F32x4RelaxedMadd(a: V, b: V, c: V) -> V { let (x, y, z) = (a.lanes::<f32, 4>(), b.lanes::<f32, 4>(), c.lanes::<f32, 4>()); build::<f32, 4>(|i| x[i] * y[i] + z[i]) }
    0xfd0106 F32x4RelaxedNmadd(a: V, b: V, c: V) -> V { let (x, y, z) = (a.lanes::<f32, 4>(), b.lanes::<f32, 4>(), c.lanes::<f32, 4>()); build::<f32, 4>(|i| -(x[i] * y[i]) + z[i]) }
    0xfd0107 F64x2RelaxedMadd(a: V, b: V, c: V) -> V { let (x, y, z) = (a.lanes::<f64, 2>(), b.lanes::<f64, 2>(), c.lanes::<f64, 2>()); build::<f64, 2>(|i| x[i] * y[i] + z[i]) }
    0xfd0108 F64x2RelaxedNmadd(a: V, b: V, c: V) -> V { let (x, y, z) = (a.lanes::<f64, 2>(), b.lanes::<f64, 2>(), c.lanes::<f64, 2>()); build::<f64, 2>(|i| -(x[i] * y[i]) + z[i]) }
    0xfd0109 I8x16RelaxedLaneselect(a: V, b: V, c: V) -> V { bitselect(a, b, c) }
    0xfd010a I16x8RelaxedLaneselect(a: V, b: V, c: V) -> V { bitselect(a, b, c) }
    0xfd010b I32x4RelaxedLaneselect(a: V, b: V, c: V) -> V { bitselect(a, b, c) }
    0xfd010c I64x2RelaxedLaneselect(a: V, b: V, c: V) -> V { bitselect(a, b, c) }
    0xfd010d F32x4RelaxedMin(a: V, b: V) -> V { zip::<f32, 4>(a, b, f32_min) }
    0xfd010e F32x4RelaxedMax(a: V, b: V) -> V { zip::<f32, 4>(a, b, f32_max) }
    0xfd010f F64x2RelaxedMin(a: V, b: V) -> V { zip::<f64, 2>(a, b, f64_min) }
    0xfd0110 F64x2RelaxedMax(a: V, b: V) -> V { zip::<f64, 2>(a, b, f64_max) }
    0xfd0111 I16x8RelaxedQ15mulrS(a: V, b: V) -> V { zip::<i16, 8>(a, b, q15mulr) }
    0xfd0112 I16x8RelaxedDotI8x16I7x16S(a: V, b: V) -> V { let (x, y) = (a.lanes::<i8, 16>(), b.lanes::<i8, 16>()); build::<i16, 8>(|i| (i16::from(x[2 * i]) * i16::from(y[2 * i])).wrapping_add(i16::from(x[2 * i + 1]) * i16::from(y[2 * i + 1]))) }
    0xfd0113 I32x4RelaxedDotI8x16I7x16AddS(a: V, b: V, c: V) -> V { let (x, y, z) = (a.lanes::<i8, 16>(), b.lanes::<i8, 16>(), c.lanes::<i32, 4>()); build::<i32, 4>(|i| (0..4).map(|k| i32::from(x[4 * i + k]) * i32::from(y[4 * i + k])).sum::<i32>().wrapping_add(z[i])) }
}
