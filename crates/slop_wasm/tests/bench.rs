//! How fast the interpreter is: CPU-bound modules assembled by hand, run
//! with `cargo test --release -p slop_wasm --test bench -- --ignored --nocapture`.
//! Each prints the WebAssembly instructions it executed per second (the
//! count is worked out from the loops, below each module).

use slop_wasm::{Extern, Module, NoHost, Store};
use std::rc::Rc;
use std::time::Instant;

const I32: u8 = 0x7f;
const F64: u8 = 0x7c;
const END: u8 = 0x0b;

fn leb(mut n: u64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let b = (n & 0x7f) as u8;
        n >>= 7;
        if n == 0 {
            out.push(b);
            return out;
        }
        out.push(b | 0x80);
    }
}
fn sleb(mut n: i64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let b = (n & 0x7f) as u8;
        n >>= 7;
        if (n == 0 && b & 0x40 == 0) || (n == -1 && b & 0x40 != 0) {
            out.push(b);
            return out;
        }
        out.push(b | 0x80);
    }
}
fn i32c(n: i32) -> Vec<u8> {
    [&[0x41][..], &sleb(n.into())].concat()
}
fn vec_of(items: &[Vec<u8>]) -> Vec<u8> {
    let mut out = leb(items.len() as u64);
    for i in items {
        out.extend(i);
    }
    out
}
fn section(id: u8, bytes: Vec<u8>) -> Vec<u8> {
    [vec![id], leb(bytes.len() as u64), bytes].concat()
}
/// One function `f` of `params -> results` with these locals and code,
/// exported as "f", and a memory of `pages` pages if not 0.
fn module(params: &[u8], results: &[u8], locals: &[(u32, u8)], code: &[u8], pages: u32) -> Vec<u8> {
    let ty = [vec![0x60], leb(params.len() as u64), params.to_vec(), leb(results.len() as u64), results.to_vec()].concat();
    let mut body = leb(locals.len() as u64);
    for &(n, t) in locals {
        body.extend(leb(n.into()));
        body.push(t);
    }
    body.extend(code);
    body.push(END);
    let mut m = b"\0asm\x01\0\0\0".to_vec();
    m.extend(section(1, vec_of(&[ty])));
    m.extend(section(3, vec_of(&[leb(0)])));
    if pages > 0 {
        m.extend(section(5, vec_of(&[[vec![0], leb(pages.into())].concat()])));
    }
    m.extend(section(7, vec_of(&[[vec![1, b'f', 0], leb(0)].concat()])));
    m.extend(section(10, vec_of(&[[leb(body.len() as u64), body].concat()])));
    m
}

fn bench(name: &str, bytes: &[u8], args: &[u64], ops: f64) -> Vec<u64> {
    let m = Rc::new(Module::new(bytes).unwrap_or_else(|e| panic!("{e}")));
    let mut store = Store::new();
    let inst = store.instantiate(&m, &[], &mut NoHost).expect("instantiates");
    let Extern::Func(f) = store.exports(inst)[0].1 else { panic!() };
    let mut best = f64::MAX;
    let mut result = Vec::new();
    for _ in 0..3 {
        let t = Instant::now();
        result = store.call(f, args, &mut NoHost).expect("runs");
        best = best.min(t.elapsed().as_secs_f64());
    }
    println!("{name:<10} {:>8.1} ms {:>8.1} M wasm instructions/s  (result {:?})", best * 1000.0, ops / best / 1e6, result);
    result
}

#[test]
#[ignore]
fn interpreter_speed() {
    // A loop of integer arithmetic on locals: 19 instructions an iteration.
    let n = 20_000_000u32;
    let code = [
        &[0x02, 0x40, 0x03, 0x40][..],
        &[0x20, 1, 0x20, 0, 0x4f, 0x0d, 1],             // i >= n: leave
        &[0x20, 2, 0x20, 1, 0x20, 1, 0x6c, 0x6a],       // acc + i * i
        &[0x20, 2], &i32c(3), &[0x76, 0x73, 0x21, 2],   // ^ (acc >> 3) -> acc
        &[0x20, 1], &i32c(1), &[0x6a, 0x21, 1],         // i += 1
        &[0x0c, 0, END, END, 0x20, 2],
    ]
    .concat();
    bench("loop", &module(&[I32], &[I32], &[(2, I32)], &code, 0), &[n.into()], 19.0 * f64::from(n));

    // Recursive Fibonacci of 30: 4 instructions a call, then 1 at a leaf
    // or 11 more inside.
    let code = [
        &[0x20, 0][..], &i32c(2), &[0x49, 0x04, I32, 0x20, 0, 0x05],
        &[0x20, 0], &i32c(1), &[0x6b, 0x10, 0, 0x20, 0], &i32c(2), &[0x6b, 0x10, 0, 0x6a, END],
    ]
    .concat();
    let (mut leaves, mut inner) = (0f64, 0f64);
    fn count(n: u32, leaves: &mut f64, inner: &mut f64) {
        if n < 2 {
            *leaves += 1.0;
        } else {
            *inner += 1.0;
            count(n - 1, leaves, inner);
            count(n - 2, leaves, inner);
        }
    }
    count(30, &mut leaves, &mut inner);
    bench("fib", &module(&[I32], &[I32], &[], &code, 0), &[30], leaves * 5.0 + inner * 15.0);

    // FNV-1a over 4 MiB of memory: 14 instructions a byte.
    let len = 4 << 20;
    let code = [
        &i32c(-2128831035)[..], &[0x21, 1],
        &i32c(len), &[0x21, 2],
        &[0x03, 0x40],
        &[0x20, 1, 0x20, 0, 0x2d, 0, 0, 0x73], &i32c(16777619), &[0x6c, 0x21, 1],
        &[0x20, 0], &i32c(1), &[0x6a, 0x22, 0, 0x20, 2, 0x49, 0x0d, 0, END],
        &[0x20, 1],
    ]
    .concat();
    bench("hash", &module(&[I32], &[I32], &[(2, I32)], &code, 64), &[0], 14.0 * len as f64);

    // A 128 x 128 matrix product in f64 (A at 0, B after it, C after B):
    // the inner loop has 23 instructions.
    const N: i32 = 128;
    let (b0, c0) = (N * N * 8, 2 * N * N * 8);
    // Locals: 0 i, 1 j, 2 k, 3 pa, 4 pb, 5 sum (f64).
    let code = [
        &[0x03, 0x40][..], // i loop
        &i32c(0), &[0x21, 1],
        &[0x03, 0x40], // j loop
        &[0x44], &0f64.to_le_bytes(), &[0x21, 5],
        &i32c(0), &[0x21, 2],
        &[0x20, 0], &i32c(N * 8), &[0x6c, 0x21, 3],
        &[0x20, 1], &i32c(8), &[0x6c], &i32c(b0), &[0x6a, 0x21, 4],
        &[0x03, 0x40], // k loop
        &[0x20, 5, 0x20, 3, 0x2b, 3, 0, 0x20, 4, 0x2b, 3, 0, 0xa2, 0xa0, 0x21, 5],
        &[0x20, 3], &i32c(8), &[0x6a, 0x21, 3],
        &[0x20, 4], &i32c(N * 8), &[0x6a, 0x21, 4],
        &[0x20, 2], &i32c(1), &[0x6a, 0x22, 2], &i32c(N), &[0x49, 0x0d, 0, END],
        // C[i][j] = sum
        &[0x20, 0], &i32c(N), &[0x6c, 0x20, 1, 0x6a], &i32c(8), &[0x6c], &i32c(c0), &[0x6a, 0x20, 5, 0x39, 3, 0],
        &[0x20, 1], &i32c(1), &[0x6a, 0x22, 1], &i32c(N), &[0x49, 0x0d, 0, END],
        &[0x20, 0], &i32c(1), &[0x6a, 0x22, 0], &i32c(N), &[0x49, 0x0d, 0, END],
        &[0x20, 0],
    ]
    .concat();
    let ops = 23.0 * f64::from(N).powi(3);
    bench("matmul", &module(&[I32], &[I32], &[(4, I32), (1, F64)], &code, 8), &[0], ops);
}
