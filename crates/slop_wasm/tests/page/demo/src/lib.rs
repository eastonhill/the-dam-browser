//! A test module for the page in `../index.html`: what a wasm-bindgen or
//! Emscripten build does with memory, strings, imports, SIMD and traps,
//! written out by hand (no generator) so the page needs no other tools.
#![no_std]

extern crate alloc;
use alloc::string::String;
use alloc::vec::Vec;
use core::arch::wasm32::*;

// A bump allocator over memory.grow, as small modules use.
struct Bump;
static mut NEXT: usize = 0;
static mut END: usize = 0;
unsafe impl core::alloc::GlobalAlloc for Bump {
    unsafe fn alloc(&self, l: core::alloc::Layout) -> *mut u8 {
        let mut at = (NEXT + l.align() - 1) & !(l.align() - 1);
        if at + l.size() > END {
            let need = (at + l.size() - END + 65535) / 65536;
            let old = memory_grow(0, need);
            if old == usize::MAX {
                return core::ptr::null_mut();
            }
            if END == 0 {
                at = old * 65536;
                END = old * 65536;
            }
            END += need * 65536;
        }
        NEXT = at + l.size();
        at as *mut u8
    }
    unsafe fn dealloc(&self, _: *mut u8, _: core::alloc::Layout) {}
}
#[global_allocator]
static A: Bump = Bump;

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    unreachable()
}

#[link(wasm_import_module = "env")]
extern "C" {
    /// Logs a UTF-8 string from memory.
    fn log(ptr: *const u8, len: usize);
    /// A number from script (to check calls into JS and back).
    fn js_double(x: f64) -> f64;
}

/// Space for script to write into.
#[no_mangle]
pub extern "C" fn alloc(n: usize) -> *mut u8 {
    let mut v: Vec<u8> = Vec::with_capacity(n);
    let p = v.as_mut_ptr();
    core::mem::forget(v);
    p
}

/// RGBA pixels to grey, four pixels at a time with 128-bit SIMD.
#[no_mangle]
pub unsafe extern "C" fn grey(px: *mut u8, n: usize) {
    let mut i = 0;
    while i + 4 <= n {
        let p = px.add(i * 4) as *mut v128;
        let v = v128_load(p);
        // Each pixel's r, g, b as u16 lanes, weighted 77/150/29 (/256).
        let lo = u16x8_extend_low_u8x16(v);
        let hi = u16x8_extend_high_u8x16(v);
        let w = u16x8(77, 150, 29, 0, 77, 150, 29, 0);
        let a = i32x4_dot_i16x8(i16x8_mul(lo, w), u16x8_splat(1));
        let b = i32x4_dot_i16x8(i16x8_mul(hi, w), u16x8_splat(1));
        // dot sums pairs: (r*77 + g*150), (b*29 + 0) for each pixel.
        let sa = i32x4_add(i32x4_shuffle::<0, 2, 4, 6>(a, b), i32x4_shuffle::<1, 3, 5, 7>(a, b));
        let y = u32x4_shr(sa, 8);
        let mut out = [0u8; 16];
        let ys: [u32; 4] = core::mem::transmute(y);
        for k in 0..4 {
            let g = ys[k] as u8;
            out[k * 4] = g;
            out[k * 4 + 1] = g;
            out[k * 4 + 2] = g;
            out[k * 4 + 3] = *px.add((i + k) * 4 + 3);
        }
        v128_store(p, core::mem::transmute(out));
        i += 4;
    }
    while i < n {
        let p = px.add(i * 4);
        let g = ((*p as u32 * 77 + *p.add(1) as u32 * 150 + *p.add(2) as u32 * 29) >> 8) as u8;
        *p = g;
        *p.add(1) = g;
        *p.add(2) = g;
        i += 1;
    }
}

/// The SHA-256-free checksum of a byte range (FNV-1a), to compare with
/// the same sum in script.
#[no_mangle]
pub unsafe extern "C" fn fnv(p: *const u8, n: usize) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for i in 0..n {
        h = (h ^ *p.add(i) as u32).wrapping_mul(0x0100_0193);
    }
    h
}

static mut OUT: (usize, usize) = (0, 0);

/// Greets a name (UTF-8 at `p`, `n` bytes); the answer's pointer and
/// length are read with out_ptr/out_len, as wasm-bindgen's glue does.
#[no_mangle]
pub unsafe extern "C" fn greet(p: *const u8, n: usize) {
    let name = core::str::from_utf8(core::slice::from_raw_parts(p, n)).unwrap_or("?");
    let mut s = String::from("Hello, ");
    s.push_str(name);
    s.push_str("! ünïcödé ✓");
    log(s.as_ptr(), s.len());
    OUT = (s.as_ptr() as usize, s.len());
    core::mem::forget(s);
}
#[no_mangle]
pub unsafe extern "C" fn out_ptr() -> usize {
    OUT.0
}
#[no_mangle]
pub unsafe extern "C" fn out_len() -> usize {
    OUT.1
}

/// Sums 1..=n of js_double(i) (calls into script in a loop).
#[no_mangle]
pub extern "C" fn sum_doubles(n: u32) -> f64 {
    (1..=n).map(|i| unsafe { js_double(f64::from(i)) }).sum()
}

/// i64 across the boundary (BigInt in script).
#[no_mangle]
pub extern "C" fn mul64(a: i64, b: i64) -> i64 {
    a.wrapping_mul(b)
}

/// Panics on 0: a trap, which script sees as a RuntimeError.
#[no_mangle]
pub extern "C" fn checked_div(a: i32, b: i32) -> i32 {
    if b == 0 {
        panic!("division by zero");
    }
    a / b
}

/// Primes below n by a sieve in a big allocation (grows memory).
#[no_mangle]
pub extern "C" fn count_primes(n: u32) -> u32 {
    let n = n as usize;
    let mut sieve: Vec<bool> = alloc::vec![true; n];
    let mut count = 0;
    for i in 2..n {
        if sieve[i] {
            count += 1;
            // i * i overflows 32 bits past 65535: those have no multiple
            // left to strike.
            let Some(mut j) = i.checked_mul(i) else { continue };
            while j < n {
                sieve[j] = false;
                j += i;
            }
        }
    }
    count
}
