//! Targeted JIT compiler correctness, deoptimization, IEEE-754 edge-case,
//! runtime-limit and GC-safety test suite.
//!
//! Run with both default settings and `SLOP_JIT_THRESHOLD=1` (plus `SLOP_GC_STRESS=1`)
//! to exercise Tier-1 baseline JIT, Tier-2A optimizing loops, and Tier-2B unboxed functions.

mod common;
use common::{check, run, runtime};
use std::sync::atomic::Ordering;
use std::time::Duration;

#[test]
fn jit_ieee754_and_bitwise() {
    run(r#"
        // -0.0 preservation when a loop counter starts at -0 and runs 0 iterations.
        function zeroLoop(n, init) {
            let i = init;
            let s = 0;
            for (let k = 0; k < n; k++) {
                s += i;
                i++;
            }
            return i;
        }
        for (let t = 0; t < 80; t++) assertEq(zeroLoop(5, 0), 5);
        assertEq(Object.is(zeroLoop(0, -0), -0), true, "preserve -0.0 on 0-iter loop");
        assertEq(Object.is(zeroLoop(1, -0), 1), true);

        // Multiplication by 0 or negative must preserve -0.0.
        function mulConst(n, x) {
            let r = 0;
            for (let i = 0; i < n; i++) r = x * -3;
            return r;
        }
        for (let t = 0; t < 80; t++) assertEq(mulConst(20, 2), -6);
        assertEq(Object.is(mulConst(20, 0), -0), true, "0 * -3 === -0");

        // NaN comparisons inside hot Tier-2A loops (all 6 comparison operators).
        function cmpLoop(x, y) {
            let lt = 0, gt = 0, le = 0, ge = 0, eq = 0, ne = 0;
            for (let i = 0; i < 60; i++) {
                if (x < y) lt++;
                if (x > y) gt++;
                if (x <= y) le++;
                if (x >= y) ge++;
                if (x === y) eq++;
                if (x !== y) ne++;
            }
            return [lt, gt, le, ge, eq, ne].join(",");
        }
        for (let t = 0; t < 80; t++) assertEq(cmpLoop(1, 2), "60,0,60,0,0,60");
        assertEq(cmpLoop(NaN, 2), "0,0,0,0,0,60", "NaN cmp 2");
        assertEq(cmpLoop(2, NaN), "0,0,0,0,0,60", "2 cmp NaN");
        assertEq(cmpLoop(NaN, NaN), "0,0,0,0,0,60", "NaN cmp NaN");
        assertEq(cmpLoop(-0, 0), "0,0,60,60,60,0", "-0 cmp +0");

        // ToInt32 / ToUint32 above 2^31, 2^32, 2^53, 2^63 and Infinity/NaN.
        function bitMix(arr) {
            let out = [];
            for (let i = 0; i < arr.length; i++) {
                let v = arr[i];
                let a = 0, b = 0, c = 0;
                for (let k = 0; k < 50; k++) {
                    a = (v + k) | 0;
                    b = (v + k) >>> 0;
                    c = ((v | 0) ^ (k << 2)) >> 1;
                }
                out.push(a + ":" + b + ":" + c);
            }
            return out.join("|");
        }
        let nums = [0, -1, 2147483647, 2147483648, 4294967295, 4294967296, 1e20, -1e20, Infinity, -Infinity, NaN];
        let expected = nums.map(v => {
            let a = (v + 49) | 0;
            let b = (v + 49) >>> 0;
            let c = ((v | 0) ^ (49 << 2)) >> 1;
            return a + ":" + b + ":" + c;
        }).join("|");
        assertEq(bitMix(nums), expected);

        // Overflow wraparound matching compare.js `loop+arith` formula: 3 * (99999*100000/2) | 0 === 2114948112.
        function arithChecksum(n) {
            let s = 0;
            for (let i = 0; i < n; i++) s = (s + i * 3) | 0;
            return s;
        }
        assertEq(arithChecksum(100000), 2114948112);

        // Aliasing of promoted integer counter (`a[i++]`, `a[i--]`) inside Tier-2A loop.
        function postIncIndex(a) {
            let i = 0, s = 0;
            while (i < a.length) {
                s += a[i++];
            }
            return s;
        }
        let fa = new Float64Array(200);
        for (let i = 0; i < fa.length; i++) fa[i] = i + 1;
        for (let t = 0; t < 60; t++) assertEq(postIncIndex(fa), 20100);

        // Counter crossing the 2^30 safepoint range boundary must seamlessly deopt and remain exact!
        function near2p30() {
            let i = 1073741324; // 2^30 - 500
            let limit = 1073744324; // 2^30 + 2500
            let count = 0;
            for (; i < limit; i++) count++;
            return count + ":" + i;
        }
        assertEq(near2p30(), "3000:1073744324");
    "#);
}

#[test]
fn jit_tier2_loop_deopt() {
    run(r#"
        // 1. Shaped object: shape change, getter/setter, non-writable, and mid-loop non-number deopt.
        function sumProps(o, n) {
            let s = 0;
            for (let i = 0; i < n; i++) {
                s += o.x + o.y;
                o.x = o.x + 1;
            }
            return s;
        }
        let o1 = { x: 1, y: 2 };
        for (let t = 0; t < 60; t++) { o1.x = 1; assertEq(sumProps(o1, 50), 1375); }

        // Different shape (reordered keys): must bail out of hoisted shape guard and compute accurately.
        let o2 = { y: 2, x: 1 };
        assertEq(sumProps(o2, 50), 1375, "different shape");

        // Getter / setter on the same property names must still execute!
        let gets = 0, sets = 0, backing = 1;
        let oAcc = {
            get x() { gets++; return backing; },
            set x(v) { sets++; backing = v; },
            y: 2,
        };
        assertEq(sumProps(oAcc, 10), 75, "accessor object");
        assertEq(gets, 20, "getter called twice per iter");
        assertEq(sets, 10, "setter called once per iter");

        // Non-writable property in strict mode must throw TypeError even after Tier-2A compilation.
        function writeStrict(o, n) {
            "use strict";
            for (let i = 0; i < n; i++) o.x = i;
            return o.x;
        }
        let ow = { x: 0 };
        for (let t = 0; t < 60; t++) assertEq(writeStrict(ow, 50), 49);
        let frozen = Object.freeze({ x: 7 });
        assertThrows(() => writeStrict(frozen, 5), TypeError, "frozen write in strict mode");
        assertEq(frozen.x, 7);

        // Mid-loop deopt with live operand stack values (string concatenation fallback).
        function addPropLiveStack(a, b, n) {
            let s = 0;
            for (let i = 0; i < n; i++) {
                s = a.v + b.v;
            }
            return s;
        }
        let p1 = { v: 10 }, p2 = { v: 20 };
        for (let t = 0; t < 60; t++) assertEq(addPropLiveStack(p1, p2, 40), 30);
        assertEq(addPropLiveStack({ v: 10 }, { v: "px" }, 5), "10px", "live stack string deopt");

        // 2. TypedArray: Float64Array & Int32Array bounds, negative, fractional, NaN, and detached buffer!
        function sumTa(a, from, to) {
            let s = 0;
            for (let i = from; i < to; i++) s += a[i];
            return s;
        }
        let f64 = new Float64Array([1.5, 2.5, 3.5, 4.5, 5.5]);
        for (let t = 0; t < 60; t++) assertEq(sumTa(f64, 0, f64.length), 17.5);
        // Out-of-bounds reads `undefined` -> `s + undefined === NaN`.
        assertEq(Number.isNaN(sumTa(f64, 0, 6)), true, "OOB TypedArray read -> NaN");
        // Negative index -> `undefined` -> NaN.
        assertEq(Number.isNaN(sumTa(f64, -1, 3)), true, "negative TypedArray index -> NaN");
        // Fractional index -> `undefined` -> NaN.
        assertEq(Number.isNaN(sumTa(f64, 0.5, 2.5)), true, "fractional TypedArray index -> NaN");

        // Detached ArrayBuffer via ArrayBuffer.prototype.transfer() must NOT read freed memory!
        let ab = new ArrayBuffer(8 * 16);
        let view = new Float64Array(ab);
        for (let i = 0; i < view.length; i++) view[i] = i + 1;
        for (let t = 0; t < 60; t++) assertEq(sumTa(view, 0, view.length), 136);
        let transferred = ab.transfer();
        assertEq(transferred.byteLength, 128);
        assertEq(view.length, 0, "detached view length is 0");
        assertEq(sumTa(view, 0, view.length), 0, "detached view 0-iter");
        assertEq(Number.isNaN(sumTa(view, 0, 4)), true, "detached view read -> undefined -> NaN");

        // Int32Array read/write + truncation semantics.
        function fillI32(a) {
            for (let i = 0; i < a.length; i++) a[i] = i * 1000000000;
            let s = 0;
            for (let i = 0; i < a.length; i++) s += a[i];
            return s;
        }
        let i32 = new Int32Array(20);
        for (let t = 0; t < 60; t++) {
            let got = fillI32(i32);
            let want = 0;
            for (let i = 0; i < 20; i++) want += (i * 1000000000) | 0;
            assertEq(got, want, "Int32Array wraparound");
        }

        // 3. DenseArray with holes & non-number elements mid-array.
        function sumArr(a) {
            let s = 0;
            for (let i = 0; i < a.length; i++) s += a[i];
            return s;
        }
        let da = [];
        for (let i = 0; i < 100; i++) da.push(i);
        for (let t = 0; t < 60; t++) assertEq(sumArr(da), 4950);
        // Mutate element 50 to string -> mid-loop deopt!
        let daStr = da.slice();
        daStr[50] = "!";
        assertEq(typeof sumArr(daStr), "string");
        assertEq(sumArr(daStr).startsWith("1225!51"), true, "dense array string deopt");
        // Create hole at element 50 -> mid-loop deopt (`s + undefined -> NaN`)!
        let daHole = da.slice();
        delete daHole[50];
        assertEq(Number.isNaN(sumArr(daHole)), true, "dense array hole deopt");

        // 4. break, continue, and nested loops inside Tier-2A.
        function breakContinue(n) {
            let s = 0;
            for (let i = 0; i < n; i++) {
                if ((i & 1) === 0) continue;
                if (i > 150) break;
                s += i;
            }
            return s;
        }
        for (let t = 0; t < 60; t++) assertEq(breakContinue(500), 5625);
    "#);
}

#[test]
fn jit_tier2_opt_fn_and_callbacks() {
    run(r#"
        // 1. Self-recursive Tier-2B OptFn (fib).
        function fib(n) {
            return n < 2 ? n : fib(n - 1) + fib(n - 2);
        }
        assertEq(fib(25), 75025);

        // 2. Recursion deeper than Tier-2B's internal depth cap (200) must deopt cleanly, NOT throw!
        function sumDown(n) {
            return n <= 0 ? 0 : n + sumDown(n - 1);
        }
        for (let t = 0; t < 60; t++) assertEq(sumDown(10), 55);
        assertEq(sumDown(500), 125250, "depth 500 > OptFn cap 200 deopts cleanly");

        // 3. Infinite recursion must still throw RangeError cleanly.
        function inf(n) {
            return inf(n + 1);
        }
        assertThrows(() => inf(0), RangeError, "unbounded recursion throws RangeError");

        // 4. Rebinding a self-recursive function's name MUST be observed!
        function rec(n) {
            return n < 2 ? n : rec(n - 1) + rec(n - 2);
        }
        let saved = rec;
        for (let t = 0; t < 60; t++) assertEq(saved(10), 55);
        rec = function(x) { return 99; };
        assertEq(saved(5), 198, "reassigned global binding must be observed by saved function");

        // 5. Tier-2B Mod edge cases (-0.0, negative dividends, NaN, divisor 0).
        function mod3(x) { return x % 3; }
        for (let t = 0; t < 60; t++) assertEq(mod3(10), 1);
        assertEq(Object.is(mod3(-0), -0), true, "-0 % 3 === -0");
        assertEq(Object.is(mod3(-3), -0), true, "-3 % 3 === -0");
        assertEq(mod3(-7), -1, "-7 % 3 === -1");
        assertEq(Number.isNaN(mod3(NaN)), true, "NaN % 3 === NaN");
        assertEq(Number.isNaN(mod3(Infinity)), true, "Infinity % 3 === NaN");
        function modBy(x, y) { return x % y; }
        for (let t = 0; t < 60; t++) assertEq(modBy(10, 4), 2);
        assertEq(Number.isNaN(modBy(10, 0)), true, "10 % 0 === NaN");

        // 6. OptFn deopt when called with non-number arguments.
        function add2(a, b) { return a + b; }
        for (let t = 0; t < 60; t++) assertEq(add2(3, 4), 7);
        assertEq(add2("hello ", "jit"), "hello jit", "string concat deopt");
        assertEq(Number.isNaN(add2(1, undefined)), true, "1 + undefined === NaN");

        // 7. PreparedCallback fast path (`map` / `filter` / `reduce` / `forEach`) on numeric & mixed arrays.
        let xs = [];
        for (let i = 0; i < 300; i++) xs.push(i);
        let mapped = xs.map(x => x * 2 + 1);
        assertEq(mapped.length, 300);
        assertEq(mapped[0], 1);
        assertEq(mapped[299], 599);

        let filtered = mapped.filter(x => x % 3 === 0);
        assertEq(filtered.length, 100);
        assertEq(filtered[0], 3);
        assertEq(filtered[99], 597);

        let total = filtered.reduce((acc, v) => acc + v, 0);
        assertEq(total, 30000);

        // Mixed-type array through an already-JITted PreparedCallback must deopt cleanly per element!
        let mixed = [1, 2, "3", 4, null, 5];
        let mixedOut = mixed.map(x => x * 2);
        assertEq(mixedOut.join(","), "2,4,6,8,0,10");
    "#);
}

#[test]
fn jit_tier1_push_exceptions_and_tdz() {
    run(r#"
        // 1. Fast Array.prototype.push(v) edge cases: dense, frozen, sparse, custom receiver.
        function pushMany(a, n) {
            let last = 0;
            for (let i = 0; i < n; i++) last = a.push(i);
            return last;
        }
        let a = [];
        for (let t = 0; t < 60; t++) {
            a = [];
            assertEq(pushMany(a, 50), 50);
            assertEq(a.length, 50);
            assertEq(a[49], 49);
        }
        // Frozen array must throw TypeError.
        let fa = Object.freeze([1, 2]);
        assertThrows(() => pushMany(fa, 1), TypeError, "push on frozen array");
        assertEq(fa.length, 2);

        // Sparse array must preserve length & sparse indices.
        let sp = [];
        sp[1000] = 7;
        assertEq(pushMany(sp, 3), 1004);
        assertEq(sp[1003], 2);

        // Array-like object (`this` is not an Array).
        let like = { length: 2, 0: "a", 1: "b", push: Array.prototype.push };
        assertEq(pushMany(like, 3), 5);
        assertEq(like[4], 2);

        // 2. try/catch/finally unwinding through hot JIT code + Error.stack preservation.
        function throwAt(n) {
            let s = 0;
            for (let i = 0; i < n; i++) {
                if (i === 40) throw new Error("boom-" + i);
                s += i;
            }
            return s;
        }
        for (let t = 0; t < 60; t++) assertEq(throwAt(30), 435);
        let caught = null, finRan = 0;
        try {
            throwAt(50);
        } catch (e) {
            caught = e;
        } finally {
            finRan++;
        }
        assertEq(finRan, 1);
        assertEq(caught.message, "boom-40");
        assertEq(caught.stack.includes("throwAt"), true, "stack includes JIT frame name");

        // 3. Closures (hops == 0 and hops > 0) under hot JIT execution.
        function makeCounter(start) {
            let c = start;
            return function(step) {
                for (let i = 0; i < 20; i++) c += step;
                return c;
            };
        }
        let inc = makeCounter(10);
        let lastVal = 0;
        for (let t = 0; t < 60; t++) lastVal = inc(1);
        assertEq(lastVal, 1210);
    "#);

    // 4. TDZ ReferenceError inside hot functions.
    check(&[
        (
            "(function() { function f(b) { if (b) return x; let x = 1; return x; } for (let i = 0; i < 60; i++) f(false); return f(true); })()",
            "ReferenceError: Cannot access 'x' before initialization",
        ),
    ]);
}

#[test]
fn jit_respects_step_time_and_interrupt_limits() {
    // 1. Step budget stops a hot Tier-2A infinite loop!
    {
        let mut rt = runtime();
        rt.set_budget(Some(50_000));
        let err = rt
            .eval(
                "function spin() { let s = 0; for (let i = 0; i < 1e9; i++) s = (s + i) | 0; return s; } spin();",
                "spin.js",
            )
            .expect_err("step budget should interrupt hot Tier-2A loop");
        assert!(err.terminated, "expected terminated error, got {err}");
    }

    // 2. Step budget stops a hot Tier-2B recursive function (`fib(45)` would take seconds)!
    {
        let mut rt = runtime();
        rt.set_budget(Some(50_000));
        let err = rt
            .eval(
                "function fib(n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); } fib(45);",
                "fib_limit.js",
            )
            .expect_err("step budget should interrupt hot Tier-2B recursion");
        assert!(err.terminated, "expected terminated error, got {err}");
    }

    // 3. Interrupt handle from another thread stops a hot Tier-2A loop!
    {
        let mut rt = runtime();
        let handle = rt.interrupt_handle();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            handle.store(true, Ordering::Relaxed);
        });
        let err = rt
            .eval(
                "function forever() { let s = 0; for (let i = 0; i < 1e12; i++) s = (s + i * 3) | 0; return s; } forever();",
                "interrupt.js",
            )
            .expect_err("interrupt_handle should stop hot Tier-2A loop");
        t.join().unwrap();
        assert!(err.terminated, "expected terminated error, got {err}");
    }

    // 4. Time limit stops a hot Tier-2A loop!
    {
        let mut rt = runtime();
        rt.set_time_limit(Some(Duration::from_millis(80)));
        let err = rt
            .eval(
                "function slow() { let s = 0; for (let i = 0; i < 1e12; i++) s = (s + i * 3) | 0; return s; } slow();",
                "timelimit.js",
            )
            .expect_err("time limit should stop hot Tier-2A loop");
        assert!(err.terminated, "expected terminated error, got {err}");
    }
}

#[test]
fn jit_waves_1_to_4_edge_cases() {
    run(r#"
        // ---- Wave 1: PromotedProp write-back, BCE & small-mul overflow ----
        function propLoop(o, n) {
            let s = 0;
            for (let i = 0; i < n; i++) {
                o.x = o.y + o.z;
                s += o.x;
            }
            return s;
        }
        let po = { x: 0, y: 2, z: 3 };
        for (let t = 0; t < 40; t++) assertEq(propLoop(po, 200), 1000);
        assertEq(po.x, 5, "PromotedProp must write back on loop exit");
        // Mid-loop type change must deopt cleanly and keep exact property value.
        let po2 = { x: 0, y: "a", z: "b" };
        assertEq(propLoop(po2, 3), "0ababab");
        assertEq(po2.x, "ab");

        // Integer multiply overflow (i * 9 exceeding i32 range must stay exact f64!).
        function mulOverflow(n) {
            let s = 0;
            for (let i = 0; i < n; i++) s = (i + 500000000) * 9;
            return s;
        }
        for (let t = 0; t < 40; t++) assertEq(mulOverflow(200), (500000199) * 9);

        // ---- Wave 2: opt_ea virtual objects, PureCtor/getter & try elision ----
        class Box2 {
            constructor(x) { this.x = x; }
            get d() { return this.x * 2; }
        }
        function runClass(C, n) {
            let s = 0;
            for (let i = 0; i < n; i++) {
                try { s += new C(i).d; } catch (e) { s -= 1000; }
            }
            return s;
        }
        for (let t = 0; t < 40; t++) assertEq(runClass(Box2, 200), 39800);
        // Mutating prototype getter to throw MUST invalidate PureCtor/try elision and run catch!
        let origDesc = Object.getOwnPropertyDescriptor(Box2.prototype, "d");
        Object.defineProperty(Box2.prototype, "d", {
            get() { if (this.x === 50) throw new Error("boom"); return this.x * 2; },
            configurable: true,
        });
        assertEq(runClass(Box2, 100), 9900 - 100 - 1000, "mutated throwing getter must be caught");
        Object.defineProperty(Box2.prototype, "d", origDesc);
        // Different constructor class passed to same function must not reuse Box2's guard.
        class Box3 {
            constructor(x) { this.x = x; }
            get d() { return this.x * 3; }
        }
        assertEq(runClass(Box3, 100), 14850);

        // ---- Wave 3A: DenseArrayPush growth, prototype override, frozen array ----
        function fillPush(a, n) {
            for (let i = 0; i < n; i++) a.push(i);
            return a.length;
        }
        let arr1 = [];
        assertEq(fillPush(arr1, 2000), 2000);
        assertEq(arr1[0], 0);
        assertEq(arr1[1999], 1999);
        // Frozen array push must throw TypeError!
        let frozen = Object.freeze([]);
        assertThrows(() => fillPush(frozen, 5), TypeError, "push on frozen array throws");
        // Overriding Array.prototype.push must be observed!
        let origPush = Array.prototype.push;
        let customCount = 0;
        Array.prototype.push = function(v) { customCount += v; return 0; };
        try {
            fillPush([], 10);
            assertEq(customCount, 45, "overridden Array.prototype.push must run");
        } finally {
            Array.prototype.push = origPush;
        }

        // Bulk OptFn map/filter/reduce with holes and prototype element inheritance.
        let holey = [1, , 3, 4];
        Object.prototype[1] = 20;
        try {
            let m = holey.map(x => x * 2);
            assertEq(m.join(","), "2,40,6,8");
            let r = holey.reduce((p, c) => p + c, 0);
            assertEq(r, 28);
        } finally {
            delete Object.prototype[1];
        }

        // ---- Wave 3B: Lazy length/name on closures, inline 1-slot Env, upval_fast ----
        let arrow = (a, b) => a + b;
        assertEq(Object.getOwnPropertyNames(arrow).join(","), "length,name");
        assertEq(arrow.length, 2);
        assertEq(arrow.name, "arrow");

        let arrow2 = x => x;
        arrow2.extra = 99;
        assertEq(Object.getOwnPropertyNames(arrow2).join(","), "length,name,extra", "property order preserved with lazy_fn_props");

        function normalFn(a) { return a; }
        Object.freeze(normalFn);
        assertEq(Object.getOwnPropertyNames(normalFn).join(","), "length,name,prototype");
        assertEq(Object.isFrozen(normalFn), true);
        assertEq(normalFn.length, 1);
        assertEq(normalFn.name, "normalFn");

        // upval_fast live mutation + TDZ ReferenceError
        let up = 10;
        const getUp = () => up;
        for (let t = 0; t < 40; t++) assertEq(getUp(), 10);
        up = 77;
        assertEq(getUp(), 77, "upval_fast sees live mutation");

        function tdzClosure() {
            const read = () => later;
            let threw = false;
            try { read(); } catch (e) { threw = e instanceof ReferenceError; }
            let later = 123;
            return [threw, read()];
        }
        assertEq(tdzClosure().join(","), "true,123");

        // for (let i = ...) per-iteration CopyEnv with inline 1-slot Env
        function loopClosures(n) {
            const fs = [];
            for (let i = 0; i < n; i++) fs.push(() => i);
            let s = 0;
            for (const f of fs) s += f();
            return s;
        }
        assertEq(loopClosures(500), 124750);

        // ---- Wave 4A/E: In-place JsStr append aliasing, inline Mod, inline str.length ----
        function strAliasTest() {
            let s = "hello";
            let alias = s;
            for (let i = 0; i < 200; i++) s += i % 10;
            assertEq(alias, "hello", "aliased string MUST remain immutable!");
            assertEq(s.length, 205);
            assertEq(s.startsWith("hello0123456789"), true);
            // Self-concat `t = t + t`
            let t = "ab";
            for (let i = 0; i < 5; i++) t = t + t;
            assertEq(t.length, 64);
            // Inline Mod negative zero & float edge cases
            let z = -0;
            assertEq(Object.is(z % 3, -0), true);
            assertEq((-7) % 3, -1);
            assertEq(5.5 % 2, 1.5);
            // Inline str.length on unique and shared strings
            let arr = ["a", "bc", "def"];
            let tot = 0;
            for (let i = 0; i < arr.length; i++) tot += arr[i].length;
            assertEq(tot, 6);
            assertEq(("xy" + 123).length, 5);
        }
        for (let t = 0; t < 20; t++) strAliasTest();

        // ---- Wave 4B: Map/Set fast paths (SameValueZero, BigInt, monkey-patch) ----
        function mapSetTest() {
            const m = new Map();
            m.set(-0, "zero");
            assertEq(m.get(0), "zero");
            assertEq(m.has(+0), true);
            m.set(NaN, "nan");
            assertEq(m.get(NaN), "nan");
            m.set(12345678901234567890n, "big");
            assertEq(m.get(12345678901234567890n), "big");
            for (let i = 0; i < 300; i++) m.set("k" + (i % 50), i);
            assertEq(m.size, 53);
            assertEq(m.get("k0"), 250);
            const st = new Set();
            for (let i = 0; i < 200; i++) st.add("s" + (i % 40));
            assertEq(st.size, 40);
            assertEq(st.has("s39"), true);
            assertEq(st.has("s40"), false);
            let sum = 0;
            for (const v of m.values()) if (typeof v === "number") sum += v;
            assertEq(sum, 13725);
        }
        for (let t = 0; t < 10; t++) mapSetTest();

        // ---- Wave 4C: JSON.parse / JSON.stringify fast paths & adversarial cases ----
        assertEq(Object.is(JSON.parse("-0"), -0), true, "JSON.parse(-0) is -0");
        assertEq(JSON.stringify(-0), "0");
        assertEq(JSON.stringify({ b: 1, "0": 2, a: 3 }), '{"0":2,"b":1,"a":3}', "index keys sorted before string keys");
        assertEq(JSON.parse('{"a":1,"a":2}').a, 2, "duplicate keys keep last value");
        // Heterogeneous array objects (tests shape prediction mismatch & recovery)
        let hetero = JSON.parse('[{"a":1,"b":2},{"a":3,"c":4},{"a":5},{"a":6,"b":7,"c":8},{"a":9,"b":10}]');
        assertEq(JSON.stringify(hetero), '[{"a":1,"b":2},{"a":3,"c":4},{"a":5},{"a":6,"b":7,"c":8},{"a":9,"b":10}]');
        // Surrogates & escapes
        let esc = JSON.stringify({ s: "a\nb\"c\\d\u0001\uD83D\uDE00\uD800" });
        assertEq(JSON.parse(esc).s, "a\nb\"c\\d\u0001\uD83D\uDE00\uD800");
        // Adversarial toJSON mutating Object.prototype.toJSON mid-stringify!
        let evil = [
            { toJSON() { Object.prototype.toJSON = function() { return "hijacked"; }; return 1; } },
            { x: 2 },
        ];
        try {
            assertEq(JSON.stringify(evil), '[1,"hijacked"]');
        } finally {
            delete Object.prototype.toJSON;
        }

        // ---- Wave 4D: RegExp matchAll fast path + atomic Rep1 + custom exec ----
        const re = /(\d+)-(\w+)/g;
        let ms = [];
        for (const m of "12-ab 345-cde x 6-f".matchAll(re)) ms.push(m[1] + ":" + m[2] + "@" + m.index);
        assertEq(ms.join("|"), "12:ab@0|345:cde@6|6:f@16");
        // Zero-length matches advance properly
        let zs = 0;
        for (const _ of "abc".matchAll(/(?:)/g)) zs++;
        assertEq(zs, 4);
        // Named groups + indices (d flag)
        let ng = [];
        for (const m of "1-a 2-b".matchAll(/(?<num>\d+)-(?<w>\w+)/dg)) {
            ng.push(m.groups.num + "=" + m.groups.w + ":" + m.indices[1][0] + "-" + m.indices[1][1]);
        }
        assertEq(ng.join(","), "1=a:0-1,2=b:4-5");
        // Backtracking regex (needs_stack == true)
        assertEq(/(a+)+b/.exec("aaaaab")[0], "aaaaab");
        // Custom RegExp.prototype.exec must still be honoured by matchAll!
        let origExec = RegExp.prototype.exec;
        let calls = 0;
        RegExp.prototype.exec = function() { calls++; return calls === 1 ? ["custom"] : null; };
        try {
            let out = [];
            for (const m of "xyz".matchAll(/a/g)) out.push(m[0]);
            assertEq(out.join(","), "custom");
        } finally {
            RegExp.prototype.exec = origExec;
        }
    "#);
}

#[test]
fn jit_wave7_closure_cap_and_map_set() {
    run(r#"
        // 1. ClosureCap: read-only single-var for(let i) capture-by-value (arrow & non-trivial body).
        (function() {
            const fs = [];
            const gs = [];
            for (let i = 0; i < 200; i++) {
                fs.push(() => i);
                gs.push(x => x + i);
            }
            let s1 = 0, s2 = 0;
            for (let k = 0; k < 200; k++) {
                s1 += fs[k]();
                s2 += gs[k](10);
            }
            assertEq(s1, 19900);
            assertEq(s2, 19900 + 2000);
        })();

        // 2. ClosureCap soundness: body mutates `i` -> must fall back to CopyEnv!
        (function() {
            const fs = [];
            for (let i = 0; i < 6; i++) {
                fs.push(() => i);
                i += 1;
            }
            assertEq(fs.map(f => f()).join(","), "1,3,5");
        })();

        // 3. ClosureCap soundness: closure mutates `i` -> must fall back to CopyEnv!
        (function() {
            const fs = [];
            for (let i = 0; i < 4; i++) {
                fs.push(() => ++i);
            }
            assertEq(fs.map(f => f()).join(","), "1,2,3,4");
            assertEq(fs.map(f => f()).join(","), "2,3,4,5");
        })();

        // 4. ClosureCap soundness: nested closure `() => () => i` -> must fall back to CopyEnv!
        (function() {
            const fs = [];
            for (let i = 0; i < 5; i++) fs.push(() => () => i);
            assertEq(fs.map(f => f()()).join(","), "0,1,2,3,4");
        })();

        // 5. Tier-2A MapSet hoisting (prefix+u32 & numeric keys) + deopt on Map.prototype.set override & negative mod.
        function fillPrefix(m, start, end) {
            for (let i = start; i < end; i++) {
                m.set("k" + (i % 20), i);
            }
        }
        function fillNum(m, start, end) {
            for (let i = start; i < end; i++) {
                m.set(i % 20, i);
            }
        }
        const m1 = new Map();
        for (let t = 0; t < 20; t++) fillPrefix(m1, 0, 100);
        assertEq(m1.size, 20);
        assertEq(m1.get("k0"), 80);
        assertEq(m1.get("k19"), 99);
        // Negative `i` must deopt cleanly from `Mod` / `PrefixU32` and insert `"k-5"`!
        fillPrefix(m1, -5, 0);
        assertEq(m1.get("k-5"), -5);
        assertEq(m1.get("k-1"), -1);

        const m2 = new Map();
        for (let t = 0; t < 20; t++) fillNum(m2, 0, 100);
        assertEq(m2.size, 20);
        assertEq(m2.get(0), 80);
        assertEq(m2.get(19), 99);

        // Overriding Map.prototype.set must invalidate Tier-2A pre-header guard!
        const origSet = Map.prototype.set;
        let customCalls = 0;
        Map.prototype.set = function(k, v) { customCalls++; return origSet.call(this, k, v * 2); };
        try {
            const m3 = new Map();
            fillPrefix(m3, 0, 5);
            assertEq(customCalls, 5);
            assertEq(m3.get("k3"), 6);
        } finally {
            Map.prototype.set = origSet;
        }

        // 6. Constant-array literal fusion (`NewArray` + `Const` + `ArrayPush`).
        (function() {
            const out = [];
            for (let i = 0; i < 100; i++) out.push(["a", "b", "c"]);
            assertEq(out.length, 100);
            assertEq(out[0].join("-"), "a-b-c");
            out[0][1] = "Z";
            assertEq(out[1][1], "b"); // each literal is a fresh array
        })();
    "#);
}

#[test]
fn jit_truthiness_of_every_type() {
    // `||`, `&&`, `!`, `if` and `while` in compiled code, on values of each
    // type (strings are dropped when popped; symbols and BigInts bail out).
    run(r#"
        var vals = [true, false, 0, 1, -0, NaN, 2.5, null, undefined, {}, [], "", "x", "long string value here " + 1, Symbol.iterator, 10n, 0n, function () {}];
        var expect = [true, false, false, true, false, false, true, false, false, true, true, false, true, true, true, true, false, true];
        function or(a, b) { return a || b; }
        function and(a, b) { return a && b; }
        function not(a) { return !a; }
        function cond(a) { if (a) return 1; return 0; }
        function loop(a) { var n = 0; while (a && n < 3) n++; return n; }
        for (var k = 0; k < 300; k++) {
            for (var j = 0; j < vals.length; j++) {
                var v = vals[j], t = expect[j];
                assertEq(or(v, "D"), t ? v : "D");
                assertEq(and(v, "D"), t ? "D" : v);
                assertEq(not(v), !t);
                assertEq(cond(v), t ? 1 : 0);
                assertEq(loop(v), t ? 3 : 0);
            }
        }
        var s = "";
        for (var i = 0; i < 2000; i++) { var x = "a" + (i % 7 ? i : ""); s = (x || "z") + (!x ? "!" : "") ; }
        assertEq(s, "a1999");
    "#);
}

#[test]
fn jit_direct_proto_prop_read() {
    // Exercises baseline JIT `emit_inline_prop_read_v2` 1-hop direct-prototype fast path:
    // shaped & dict prototypes, empty & shaped receivers, shadowing, mutation, deletion,
    // `Object.setPrototypeOf`, and getter redefinition on the prototype.
    run(r#"
        function readVal(o) {
            return o.val;
        }
        function sumProto(o, n) {
            var s = 0;
            for (var i = 0; i < n; i++) s += o.val;
            return s;
        }

        // 1. Shaped prototype + shaped & empty receivers.
        var proto = { val: 7, tag: 42 };
        var emptyRecv = Object.create(proto);
        var shapedRecv = Object.create(proto);
        shapedRecv.own = 1;

        for (var i = 0; i < 600; i++) {
            assertEq(readVal(emptyRecv), 7);
        }
        assertEq(sumProto(emptyRecv, 1000), 7000);
        assertEq(sumProto(shapedRecv, 1000), 7000);

        // 2. Mutating prototype property value in place (same holder shape).
        proto.val = 11;
        assertEq(sumProto(emptyRecv, 500), 5500);
        assertEq(sumProto(shapedRecv, 500), 5500);

        // 3. Shadowing on receiver.
        shapedRecv.val = 100;
        assertEq(sumProto(shapedRecv, 300), 30000);
        assertEq(sumProto(emptyRecv, 300), 3300);

        // 4. Changing prototype with Object.setPrototypeOf.
        var proto2 = { val: 23 };
        Object.setPrototypeOf(emptyRecv, proto2);
        assertEq(sumProto(emptyRecv, 300), 6900);
        Object.setPrototypeOf(emptyRecv, proto);
        assertEq(sumProto(emptyRecv, 300), 3300);

        // 5. Deleting property on prototype (transitions holder to dict / invalidates token).
        delete proto.val;
        assertEq(readVal(emptyRecv), undefined);
        assertEq(readVal(shapedRecv), 100);

        // 6. Re-adding property on dictionary-mode prototype (exercises holder_dict path).
        proto.val = 13;
        assertEq(sumProto(emptyRecv, 1000), 13000);

        // 7. Replacing data property on prototype with a getter (must bail to slow path).
        var getterCalls = 0;
        Object.defineProperty(proto, "val", {
            get: function () { getterCalls++; return 5; },
            configurable: true,
        });
        assertEq(sumProto(emptyRecv, 200), 1000);
        assertEq(getterCalls, 200);

        // 8. Built-in dictionary-mode prototype (Array.prototype.push as property read).
        function getPush(a) {
            return a.push;
        }
        var arr = [1, 2, 3];
        for (var j = 0; j < 600; j++) {
            assertEq(getPush(arr), Array.prototype.push);
        }
    "#);
}

#[test]
fn jit_sprint5_local_prop_dict_and_string_setprop() {
    run(r#"
        // ---- 1. GetLocalProp & GetLocalCheckedProp (hops == 0, slot == 0 and slot > 0) ----
        // Capturing locals in an inner closure keeps them in the frame's Env (hops == 0).
        function localPropSlot0(n) {
            var o = { x: 3, y: 4 };
            var keep = function () { return o; };
            var sum = 0;
            for (var i = 0; i < n; i++) {
                sum += o.x + o.y;
            }
            return sum + (keep() === o ? 0 : -1);
        }
        for (var t = 0; t < 120; t++) assertEq(localPropSlot0(30), 210);

        // Multiple captured `let` bindings (slot == 0 and slot > 0) -> GetLocalCheckedProp,
        // including prototype property, shadowing, and `.length` on both Array and String.
        function localCheckedMulti(n, shadow) {
            let proto = { p: 10 };
            let obj = Object.create(proto);
            let arr = [1, 2, 3, 4];
            let str = "abcdef";
            let keep = () => [proto, obj, arr, str];
            if (shadow) obj.p = 25;
            let total = 0;
            for (let i = 0; i < n; i++) {
                total += obj.p + arr.length + str.length;
            }
            return total + (keep().length === 4 ? 0 : -1);
        }
        for (let t = 0; t < 120; t++) assertEq(localCheckedMulti(20, false), 20 * (10 + 4 + 6));
        assertEq(localCheckedMulti(20, true), 20 * (25 + 4 + 6), "shadowed proto prop via GetLocalCheckedProp");

        // TDZ throw on GetLocalCheckedProp (hops == 0) in a hot function.
        function localCheckedTdz(trigger) {
            let escape = () => box;
            if (trigger) return box.val;
            let box = { val: 42 };
            let s = 0;
            for (let i = 0; i < 40; i++) s += box.val;
            return s + (escape() === box ? 0 : -1);
        }
        for (let t = 0; t < 120; t++) assertEq(localCheckedTdz(false), 40 * 42);
        assertThrows(() => localCheckedTdz(true), ReferenceError, "GetLocalCheckedProp TDZ must throw ReferenceError");

        // ---- 2. Dictionary-mode receiver own-property reads ----
        function readDictA(o) { return o.a; }
        function sumDict(o, n) {
            var s = 0;
            for (var i = 0; i < n; i++) s += o.a + o.b;
            return s;
        }
        var dProto = { inherited: 77 };
        var dObj = Object.create(dProto);
        dObj.a = 5;
        dObj.b = 8;
        dObj.tmp = 1;
        delete dObj.tmp; // transition receiver to dictionary mode

        for (var i = 0; i < 600; i++) assertEq(readDictA(dObj), 5);
        assertEq(sumDict(dObj, 500), 500 * 13);

        // In-place mutation on dictionary-mode receiver.
        dObj.a = 20;
        assertEq(sumDict(dObj, 500), 500 * 28);

        // Deletion and re-addition on dictionary-mode receiver (invalidates dict token).
        delete dObj.a;
        assertEq(readDictA(dObj), undefined, "deleted dict own prop returns undefined");
        dObj.a = 11;
        assertEq(sumDict(dObj, 500), 500 * 19);

        // Prototype read through a dictionary-mode receiver must bail cleanly and read prototype.
        function readInherited(o) { return o.inherited; }
        for (var i = 0; i < 400; i++) assertEq(readInherited(dObj), 77);

        // Getter defined on dictionary-mode receiver must bail cleanly and invoke getter.
        var dictGetters = 0;
        Object.defineProperty(dObj, "a", {
            get: function () { dictGetters++; return 9; },
            configurable: true,
        });
        assertEq(sumDict(dObj, 100), 100 * 17);
        assertEq(dictGetters, 100);

        // globalThis (dictionary-mode object) own property read.
        globalThis.__sprint5_dict_val = 314;
        function readGlobalObj(g, n) {
            var s = 0;
            for (var i = 0; i < n; i++) s += g.__sprint5_dict_val;
            return s;
        }
        for (var t = 0; t < 100; t++) assertEq(readGlobalObj(globalThis, 30), 30 * 314);
        delete globalThis.__sprint5_dict_val;

        // ---- 3. SetProp (keep) & SetPropPop with inline String Rc::clone / Rc::drop ----
        function setPropPopLoop(o, sharedA, sharedB, n) {
            for (var i = 0; i < n; i++) {
                // Overwrite shared string (strong_count > 1) with shared string (SetPropPop).
                o.s = sharedA;
                o.s = sharedB;
                // Self-assignment on shared string.
                o.s = o.s;
                // Overwrite with unique dynamically-allocated string (strong_count == 1 when overwritten).
                o.s = "dyn_" + i;
                // Overwrite unique string (strong_count == 1 -> bails safely to Rust drop) with number, object, string.
                o.s = i;
                o.s = sharedA;
                o.s = { k: i };
                o.s = sharedB;
            }
            return o.s;
        }
        function setPropKeepLoop(o, sharedA, sharedB, n) {
            var last = null;
            for (var i = 0; i < n; i++) {
                // SetProp (keep == true) with shared strings, self-assign, dynamic strings, numbers, objects, BigInt.
                var r1 = (o.s = sharedA);
                var r2 = (o.s = sharedB);
                var r3 = (o.s = o.s);
                var r4 = (o.s = "keep_" + i);
                var r5 = (o.s = i);
                var r6 = (o.s = { v: i });
                var r7 = (o.s = sharedA);
                if (i === n - 1) {
                    assertEq(r1, sharedA);
                    assertEq(r2, sharedB);
                    assertEq(r3, sharedB);
                    assertEq(r4, "keep_" + i);
                    assertEq(r5, i);
                    assertEq(r6.v, i);
                    last = r7;
                }
            }
            return last;
        }
        var target = { s: "init" };
        var sA = "shared_alpha_" + "1";
        var sB = "shared_beta_" + "2";
        assertEq(setPropPopLoop(target, sA, sB, 1000), sB);
        assertEq(target.s, sB);
        assertEq(setPropKeepLoop(target, sA, sB, 1000), sA);
        assertEq(target.s, sA);

        // BigInt overwrite (both old and new BigInt must bail safely to slow path without refcount corruption).
        function setPropBigInt(o, v) {
            var r = (o.s = v);
            return r;
        }
        for (var i = 0; i < 300; i++) {
            assertEq(setPropBigInt(target, sA), sA);
            assertEq(setPropBigInt(target, 123456789012345678901234567890n), 123456789012345678901234567890n);
            assertEq(setPropBigInt(target, sB), sB);
        }
        assertEq(target.s, sB);
    "#);
}

#[test]
fn jit_sprint12_coverage_and_fast_paths() {
    run(r##"
        // 1. switch / Op::Case across numbers, -0/+0, NaN, strings, booleans, null, undefined, objects, symbols, BigInt.
        const symA = Symbol("a");
        const symB = Symbol("b");
        const objA = { id: 1 };
        const objB = { id: 2 };
        function sw(v) {
            switch (v) {
                case 0: return "zero";
                case 1: return "one";
                case NaN: return "nan-impossible";
                case "alpha": return "str-alpha";
                case "beta_" + "2": return "str-beta";
                case true: return "bool-true";
                case false: return "bool-false";
                case null: return "null";
                case undefined: return "undef";
                case symA: return "symA";
                case objA: return "objA";
                case 10n: return "big10";
                default: return "default";
            }
        }
        for (let i = 0; i < 60; i++) {
            assertEq(sw(0), "zero");
            assertEq(sw(-0), "zero");
            assertEq(sw(1), "one");
            assertEq(sw(NaN), "default");
            assertEq(sw("alpha"), "str-alpha");
            assertEq(sw("beta_2"), "str-beta");
            assertEq(sw(true), "bool-true");
            assertEq(sw(false), "bool-false");
            assertEq(sw(null), "null");
            assertEq(sw(undefined), "undef");
            assertEq(sw(symA), "symA");
            assertEq(sw(symB), "default");
            assertEq(sw(objA), "objA");
            assertEq(sw(objB), "default");
            assertEq(sw(10n), "big10");
            assertEq(sw(11n), "default");
            assertEq(sw(99), "default");
        }

        // 2. Optional chaining calls `?.()` (`Op::JumpIfNullish2`), including string `this` (Rc drop check).
        function optCall(o, x) {
            return o?.fn?.(x);
        }
        function optMethod(s) {
            return s?.missing?.(1, 2);
        }
        const holder = { fn(x) { return x * 3; } };
        for (let i = 0; i < 60; i++) {
            assertEq(optCall(holder, 7), 21);
            assertEq(optCall({ fn: null }, 7), undefined);
            assertEq(optCall({}, 7), undefined);
            assertEq(optCall(null, 7), undefined);
            assertEq(optCall(undefined, 7), undefined);
            assertEq(optMethod("dynamic_" + i), undefined);
        }

        // 3. `for..in` (`Op::ForInStart`, `Op::ForInNext`), including prototype keys & mid-loop delete.
        function collectKeys(o) {
            let out = [];
            for (let k in o) {
                if (k === "dropNext") delete o.dropped;
                out.push(k);
            }
            return out.join(",");
        }
        const baseProto = { p: 1 };
        for (let i = 0; i < 60; i++) {
            const o = Object.create(baseProto);
            o.a = 1;
            o.dropNext = 2;
            o.dropped = 3;
            o.b = 4;
            assertEq(collectKeys(o), "a,dropNext,b,p");
            assertEq(collectKeys(null), "");
            assertEq(collectKeys(undefined), "");
        }

        // 4. Template literals (`Op::ToStr` & `Op::TemplateObject`).
        function fmt(a, b, c) {
            return `${a}:${b}:${c}`;
        }
        function tag(strings, ...vals) {
            return [strings.raw.join("|"), strings.join("|"), vals.join(",")].join("#");
        }
        let cachedTemplate = null;
        function tagged(x) {
            return tag`hi\n${x}!`;
        }
        function getTagObj() {
            return (s => s)`a${1}b`;
        }
        for (let i = 0; i < 60; i++) {
            assertEq(fmt("str", 42, true), "str:42:true");
            assertEq(fmt(null, undefined, 5n), "null:undefined:5");
            assertEq(tagged(i), `hi\\n|!#hi\n|!#${i}`);
            const t = getTagObj();
            if (cachedTemplate === null) cachedTemplate = t;
            assertEq(t === cachedTemplate, true, "TemplateObject identity cached");
            assertEq(Object.isFrozen(t), true);
            assertEq(Object.isFrozen(t.raw), true);
        }

        // 5. Unary `+` (`Op::Plus`), `**` (`Op::Exp`), `ToNumeric`, `RequireCoercible`, `try/finally` return (`SetRet`/`GetRet`/`ReturnRet`/`IfKind`).
        function opsTest(a, b) {
            return (+a) ** (+b);
        }
        function expBig(a, b) {
            return a ** b;
        }
        function tryFinallyRet(flag) {
            let log = "";
            try {
                if (flag === 1) return "from-try";
                if (flag === 2) throw new Error("boom");
                log += "ok";
            } catch (e) {
                return "caught:" + e.message;
            } finally {
                log += ":fin";
            }
            return log;
        }
        for (let i = 0; i < 60; i++) {
            assertEq(opsTest(2, 10), 1024);
            assertEq(opsTest("3", "4"), 81);
            assertEq(opsTest(true, 5), 1);
            assertEq(Number.isNaN(opsTest(1, NaN)), true);
            assertEq(expBig(2n, 10n), 1024n);
            assertEq(tryFinallyRet(0), "ok:fin");
            assertEq(tryFinallyRet(1), "from-try");
            assertEq(tryFinallyRet(2), "caught:boom");
        }
        function destructureCheck(v) {
            const { a } = v;
            return a;
        }
        for (let i = 0; i < 60; i++) assertEq(destructureCheck({ a: i }), i);
        assertThrows(() => destructureCheck(null), TypeError);
        assertThrows(() => destructureCheck(undefined), TypeError);

        // 6. `delete` (`Op::DeleteProp`, `Op::DeleteElem`), `DefField` / `DefFieldKey`, `ObjSpread`, `ObjRest`, `ArrayHole`.
        function delAndObj(k, src) {
            const o = { a: 1, [k]: 2, ...src };
            const { a, ...rest } = o;
            const d1 = delete o.a;
            const d2 = delete o[k];
            const holey = [1, , 3];
            return { a, rest, d1, d2, hasA: "a" in o, hasK: k in o, holeLen: holey.length, has1: 1 in holey };
        }
        for (let i = 0; i < 60; i++) {
            const r = delAndObj("dyn", { x: 10, y: 20 });
            assertEq(r.a, 1);
            assertEq(r.rest.dyn, 2);
            assertEq(r.rest.x, 10);
            assertEq(r.rest.y, 20);
            assertEq("a" in r.rest, false);
            assertEq(r.d1, true);
            assertEq(r.d2, true);
            assertEq(r.hasA, false);
            assertEq(r.hasK, false);
            assertEq(r.holeLen, 3);
            assertEq(r.has1, false);
        }
        function strictDelFrozen(o) {
            "use strict";
            return delete o.x;
        }
        for (let i = 0; i < 60; i++) assertEq(strictDelFrozen({ x: 1 }), true);
        assertThrows(() => strictDelFrozen(Object.freeze({ x: 1 })), TypeError);

        // 7. RegExp literal (`Op::RegExp`), `new.target` (`Op::LoadNewTarget`), `new C(...args)` (`Op::NewSpread`).
        function matchNum(s) {
            const re = /(\d+)/;
            const m = re.exec(s);
            return m ? m[1] : null;
        }
        function Point(x, y) {
            this.x = x;
            this.y = y;
            this.isNew = new.target === Point;
        }
        function makePoint(args) {
            return new Point(...args);
        }
        for (let i = 0; i < 60; i++) {
            assertEq(matchNum("item_" + i), String(i));
            const p = makePoint([i, i + 1]);
            assertEq(p.x, i);
            assertEq(p.y, i + 1);
            assertEq(p.isNew, true);
            const nt = (function f() { return new.target; })();
            assertEq(nt, undefined);
        }

        // 8. Private fields & `#x in obj` (`Op::GetPrivate`, `Op::SetPrivate`, `Op::PrivateIn`).
        class Counter {
            #n = 0;
            constructor(v) { this.#n = v; }
            bump(d) {
                this.#n += d;
                return this.#n;
            }
            static hasField(o) {
                return #n in o;
            }
        }
        const ctr = new Counter(10);
        for (let i = 0; i < 60; i++) {
            assertEq(ctr.bump(2), 10 + (i + 1) * 2);
            assertEq(Counter.hasField(ctr), true);
            assertEq(Counter.hasField({}), false);
        }
        assertThrows(() => Counter.hasField(42), TypeError);

        // 9. `===` / `!==` inline fast paths across all types & mixed tags.
        function strictPairs(a, b) {
            return (a === b ? 1 : 0) * 2 + (a !== b ? 1 : 0);
        }
        const s1 = "short";
        const s2 = "sh" + "ort";
        const long1 = "abcdefghijklmnopqrstuvwxyz_0123456789";
        const long2 = "abcdefghijklmnopqrstuvwxyz_" + "0123456789";
        for (let i = 0; i < 60; i++) {
            assertEq(strictPairs(0, -0), 2);
            assertEq(strictPairs(NaN, NaN), 1);
            assertEq(strictPairs(1, 1), 2);
            assertEq(strictPairs(1, 2), 1);
            assertEq(strictPairs(null, null), 2);
            assertEq(strictPairs(undefined, undefined), 2);
            assertEq(strictPairs(null, undefined), 1);
            assertEq(strictPairs(true, true), 2);
            assertEq(strictPairs(true, false), 1);
            assertEq(strictPairs(true, 1), 1);
            assertEq(strictPairs(objA, objA), 2);
            assertEq(strictPairs(objA, objB), 1);
            assertEq(strictPairs(objA, null), 1);
            assertEq(strictPairs(symA, symA), 2);
            assertEq(strictPairs(symA, symB), 1);
            assertEq(strictPairs(s1, s2), 2);
            assertEq(strictPairs(long1, long2), 2);
            assertEq(strictPairs(s1, long1), 1);
            assertEq(strictPairs(s1, null), 1);
            assertEq(strictPairs(10n, 10n), 2);
            assertEq(strictPairs(10n, 10), 1);
        }

        // 10. `typeof` standalone & fused `typeof x === "..."` / `!== "..."` across all types.
        function typeofAll(x) {
            return [
                typeof x,
                typeof x === "undefined",
                typeof x === "boolean",
                typeof x === "number",
                typeof x === "string",
                typeof x === "symbol",
                typeof x === "bigint",
                typeof x === "object",
                typeof x === "function",
                typeof x !== "number",
                typeof x === "other",
            ].join(",");
        }
        function typeofBranch(x) {
            if (typeof x === "number") return "N";
            if (typeof x === "string") return "S";
            if (typeof x === "undefined") return "U";
            if (typeof x === "boolean") return "B";
            if (typeof x === "symbol") return "Y";
            if (typeof x === "bigint") return "I";
            if (typeof x === "function") return "F";
            if (typeof x === "object") return "O";
            return "?";
        }
        for (let i = 0; i < 60; i++) {
            assertEq(typeofAll(undefined), "undefined,true,false,false,false,false,false,false,false,true,false");
            assertEq(typeofAll(null), "object,false,false,false,false,false,false,true,false,true,false");
            assertEq(typeofAll(true), "boolean,false,true,false,false,false,false,false,false,true,false");
            assertEq(typeofAll(42), "number,false,false,true,false,false,false,false,false,false,false");
            assertEq(typeofAll("hi_" + i), "string,false,false,false,true,false,false,false,false,true,false");
            assertEq(typeofAll(symA), "symbol,false,false,false,false,true,false,false,false,true,false");
            assertEq(typeofAll(7n), "bigint,false,false,false,false,false,true,false,false,true,false");
            assertEq(typeofAll(objA), "object,false,false,false,false,false,false,true,false,true,false");
            assertEq(typeofAll(typeofBranch), "function,false,false,false,false,false,false,false,true,true,false");

            assertEq(typeofBranch(1), "N");
            assertEq(typeofBranch("a" + i), "S");
            assertEq(typeofBranch(undefined), "U");
            assertEq(typeofBranch(false), "B");
            assertEq(typeofBranch(symA), "Y");
            assertEq(typeofBranch(3n), "I");
            assertEq(typeofBranch(typeofBranch), "F");
            assertEq(typeofBranch(null), "O");
            assertEq(typeofBranch(objA), "O");
        }
    "##);
}

#[test]
fn jit_sprint14_tier2_opt_expansion() {
    run(r##"
        // 1. Loop-varying ShapedObj from DenseArray (`prop_access` pattern + deopt edge cases).
        function propAccessLoop(ps) {
            let s = 0;
            for (let j = 0; j < ps.length; j++) {
                let p = ps[j];
                s += p.x + p.y;
                p.x = p.y;
            }
            return s;
        }
        function makePoints(n) {
            function P(x, y) { this.x = x; this.y = y; }
            const ps = [];
            for (let i = 0; i < n; i++) ps.push(new P(i, i + 1));
            return ps;
        }
        const ps1 = makePoints(100);
        for (let t = 0; t < 40; t++) {
            const p = makePoints(100);
            assertEq(propAccessLoop(p), 10000);
            assertEq(p[0].x, 1);
            assertEq(p[99].x, 100);
        }
        // Shape change mid-array must deopt cleanly!
        const psDiffShape = makePoints(60);
        psDiffShape[30] = { y: 31, x: 30 };
        assertEq(propAccessLoop(psDiffShape), 3600);
        assertEq(psDiffShape[30].x, 31);

        // String property overwrite mid-array must deopt (no Rc leak, exact string concat)!
        const psStr = makePoints(10);
        psStr[5].x = "hi";
        const strRes = propAccessLoop(psStr);
        assertEq(typeof strRes, "string");
        assertEq(psStr[5].x, 6);

        // Frozen object mid-array in strict mode must throw TypeError!
        function strictPropWrite(ps) {
            "use strict";
            for (let j = 0; j < ps.length; j++) {
                let p = ps[j];
                p.x = p.y;
            }
        }
        for (let t = 0; t < 40; t++) strictPropWrite(makePoints(20));
        const psFrozen = makePoints(10);
        psFrozen[4] = Object.freeze({ x: 4, y: 5 });
        assertThrows(() => strictPropWrite(psFrozen), TypeError, "frozen DynObj write throws in strict mode");
        assertEq(psFrozen[4].x, 4);

        // Direct `ps[j].x` without intermediate local register.
        function directElemProp(ps) {
            let s = 0;
            for (let j = 0; j < ps.length; j++) s += ps[j].x;
            return s;
        }
        for (let t = 0; t < 40; t++) assertEq(directElemProp(ps1), 4950);

        // 2. Boolean control flow in Tier-2A loops and Tier-2B OptFn.
        function boolLoop(n, x, y) {
            let c = 0;
            for (let i = 0; i < n; i++) {
                const lt = i < x;
                const eq = i === y;
                const f = false;
                const t = true;
                if ((lt && !eq) || (f && t)) c++;
                if (!lt && eq) c += 10;
            }
            return c;
        }
        for (let t = 0; t < 40; t++) assertEq(boolLoop(50, 20, 5), 19);
        assertEq(boolLoop(50, 20, 25), 30);
        assertEq(boolLoop(50, NaN, 5), 10);

        function boolPred(a, b) {
            if (!(a < b)) return false;
            return true;
        }
        for (let t = 0; t < 40; t++) {
            assertEq(boolPred(1, 2), true);
            assertEq(boolPred(2, 1), false);
            assertEq(boolPred(NaN, 1), false);
        }

        // 3. Math.* Tier-2A intrinsics + IEEE-754 edge cases + mutation guard.
        function mathLoop(arr) {
            let s = 0;
            for (let i = 0; i < arr.length; i++) {
                let x = arr[i];
                s += Math.abs(x) + Math.floor(x) + Math.ceil(x) + Math.trunc(x);
                s += Math.sqrt(Math.max(x, 0)) + Math.min(x, 5) + Math.imul(i, 7);
            }
            return s;
        }
        const mArr = [-4.7, -0.5, 0, 0.5, 3.2, 9.0, 16.0];
        let wantMath = 0;
        for (let i = 0; i < mArr.length; i++) {
            let x = mArr[i];
            wantMath += Math.abs(x) + Math.floor(x) + Math.ceil(x) + Math.trunc(x)
                + Math.sqrt(Math.max(x, 0)) + Math.min(x, 5) + Math.imul(i, 7);
        }
        for (let t = 0; t < 40; t++) assertEq(mathLoop(mArr), wantMath);

        // Edge cases: NaN, -0, +0, Infinity, -Infinity, -0.5, imul wraparound.
        function mathEdge(op, a, b) {
            let r = 0;
            for (let i = 0; i < 40; i++) {
                if (op === 0) r = Math.abs(a);
                else if (op === 1) r = Math.sqrt(a);
                else if (op === 2) r = Math.imul(a, b);
                else if (op === 3) r = Math.min(a, b);
                else if (op === 4) r = Math.max(a, b);
                else if (op === 5) r = Math.floor(a);
                else if (op === 6) r = Math.ceil(a);
                else r = Math.trunc(a);
            }
            return r;
        }
        for (let t = 0; t < 20; t++) {
            assertEq(Object.is(mathEdge(0, -0, 0), +0), true, "Math.abs(-0) === +0");
            assertEq(Number.isNaN(mathEdge(0, NaN, 0)), true, "Math.abs(NaN)");
            assertEq(mathEdge(0, -Infinity, 0), Infinity, "Math.abs(-Inf)");
            assertEq(Object.is(mathEdge(1, -0, 0), -0), true, "Math.sqrt(-0) === -0");
            assertEq(Number.isNaN(mathEdge(1, -1, 0)), true, "Math.sqrt(-1)");
            assertEq(mathEdge(2, 0xffffffff, 5), -5, "Math.imul wraparound");
            assertEq(mathEdge(2, NaN, 5), 0, "Math.imul(NaN, 5)");
            assertEq(Object.is(mathEdge(3, -0, +0), -0), true, "Math.min(-0, +0) === -0");
            assertEq(Object.is(mathEdge(3, +0, -0), -0), true, "Math.min(+0, -0) === -0");
            assertEq(Number.isNaN(mathEdge(3, NaN, 1)), true, "Math.min(NaN, 1)");
            assertEq(Number.isNaN(mathEdge(3, 1, NaN)), true, "Math.min(1, NaN)");
            assertEq(Object.is(mathEdge(4, -0, +0), +0), true, "Math.max(-0, +0) === +0");
            assertEq(Object.is(mathEdge(4, +0, -0), +0), true, "Math.max(+0, -0) === +0");
            assertEq(Number.isNaN(mathEdge(4, NaN, 1)), true, "Math.max(NaN, 1)");
            assertEq(mathEdge(5, -0.5, 0), -1, "Math.floor(-0.5)");
            assertEq(Object.is(mathEdge(5, -0, 0), -0), true, "Math.floor(-0)");
            assertEq(Object.is(mathEdge(6, -0.5, 0), -0), true, "Math.ceil(-0.5) === -0");
            assertEq(Object.is(mathEdge(7, -0.5, 0), -0), true, "Math.trunc(-0.5) === -0");
        }
        // Mutating Math.floor must invalidate pre-header guard!
        const origFloor = Math.floor;
        Math.floor = function(x) { return 999; };
        try {
            assertEq(mathEdge(5, 3.7, 0), 999, "overridden Math.floor must run");
        } finally {
            Math.floor = origFloor;
        }

        // 4. DenseArrayPush + pop + length + AsciiStr.charCodeAt + hasOwnProperty (`builtin_calls` pattern).
        function builtinCallsLoop(n, str, o) {
            let s = 0, a = [];
            for (let i = 0; i < n; i++) {
                s += Math.floor(i / 3) + Math.max(i, 5) + str.charCodeAt(i % 11);
                a.push(i);
                if (a.length > 20) a.pop();
                if (o.hasOwnProperty("k")) s++;
            }
            return s + a.length;
        }
        const objK = { k: 1 };
        const objNoK = { m: 2 };
        for (let t = 0; t < 20; t++) {
            assertEq(builtinCallsLoop(200, "hello world", objK) > 0, true);
        }
        // Verify exact value against reference computation:
        let refS = 0;
        for (let i = 0; i < 200; i++) {
            refS += Math.floor(i / 3) + Math.max(i, 5) + "hello world".charCodeAt(i % 11) + 1;
        }
        assertEq(builtinCallsLoop(200, "hello world", objK), refS + 20);
        assertEq(builtinCallsLoop(200, "hello world", objNoK), refS - 200 + 20);

        // `a.pop()` on empty array and non-number element deopt!
        function popLoop(a, n) {
            let last = 0;
            for (let i = 0; i < n; i++) last = a.pop();
            return last;
        }
        for (let t = 0; t < 40; t++) assertEq(popLoop([1, 2, 3, 4, 5], 3), 3);
        assertEq(popLoop([10], 2), undefined, "pop on empty array returns undefined");
        assertEq(popLoop(["hello", 1], 2), "hello", "pop on string deopts cleanly");

        // `str.charCodeAt` out-of-bounds, NaN, fractional, Unicode, and prototype override.
        function charCodeLoop(str, indices) {
            let out = [];
            for (let i = 0; i < indices.length; i++) {
                let c = 0;
                let idx = indices[i];
                for (let k = 0; k < 20; k++) c = str.charCodeAt(idx);
                out.push(Number.isNaN(c) ? "NaN" : String(c));
            }
            return out.join(",");
        }
        assertEq(charCodeLoop("ab\u03B1", [0, 1, 2, 3, -1, NaN, 1.9, Infinity]), "97,98,945,NaN,NaN,97,98,NaN");
        const origCCA = String.prototype.charCodeAt;
        String.prototype.charCodeAt = function() { return 42; };
        try {
            assertEq(charCodeLoop("ab", [0]), "42", "overridden String.prototype.charCodeAt must run");
        } finally {
            String.prototype.charCodeAt = origCCA;
        }

        // 5. Complete Map & Set Tier-2A intrinsics (`map_set` pattern + deopt + prototype mutation).
        function mapSetBench(limit) {
            const m = new Map(), s = new Set();
            let n = 0;
            for (let i = 0; i < limit; i++) { m.set("k" + i, i); s.add(i); }
            for (let i = 0; i < limit; i++) { n += m.get("k" + i); if (s.has(i * 2)) n++; }
            for (let i = 0; i < limit; i += 2) { m.delete("k" + i); s.delete(i); }
            return n + m.size + s.size;
        }
        // limit=200: sum(0..199)=19900, s.has(i*2) true for i=0..99 (100), remaining m.size=100, s.size=100 -> 20200
        for (let t = 0; t < 20; t++) assertEq(mapSetBench(200), 20200);

        // `m.get` miss (undefined) and non-number value (string) must deopt cleanly!
        function mapGetSum(m, n) {
            let acc = 0;
            for (let i = 0; i < n; i++) acc += m.get("k" + i);
            return acc;
        }
        const mg = new Map();
        for (let i = 0; i < 60; i++) mg.set("k" + i, i);
        for (let t = 0; t < 20; t++) assertEq(mapGetSum(mg, 60), 1770);
        // Missing key -> undefined -> NaN
        assertEq(Number.isNaN(mapGetSum(mg, 65)), true, "m.get miss deopts cleanly");
        // String value -> string concat
        mg.set("k30", "!");
        assertEq(typeof mapGetSum(mg, 60), "string", "m.get string value deopts cleanly");

        // Map/Set prototype mutation must invalidate Tier-2A pre-header guard!
        const origGet = Map.prototype.get;
        const origSetHas = Set.prototype.has;
        Map.prototype.get = function() { return 7; };
        Set.prototype.has = function() { return true; };
        try {
            const mMut = new Map();
            const sMut = new Set();
            let acc = 0;
            for (let i = 0; i < 10; i++) { acc += mMut.get("k" + i); if (sMut.has(i)) acc += 1; }
            assertEq(acc, 80, "mutated Map.prototype.get and Set.prototype.has must run");
        } finally {
            Map.prototype.get = origGet;
            Set.prototype.has = origSetHas;
        }
    "##);
}

#[test]
fn jit_sprint15_globals_closures_calls_regexp() {
    run(r##"
        // ---- 1. SetGlobal IC & invalidation ----
        var gCounter = 0;
        function gStep(x) { gCounter += x; return gCounter; }
        function gTwice(x) { return gStep(x) + gStep(x); }
        for (var i = 0; i < 600; i++) gTwice(i & 3);
        assertEq(gCounter, 1800, "hot SetGlobal IC accumulation");

        // String & BigInt overwrites on cached global slot (Rc refcount safety)
        var gRc = 0;
        function setGRc(v) { gRc = v; }
        for (var i = 0; i < 200; i++) setGRc(i);
        assertEq(gRc, 199);
        for (var i = 0; i < 200; i++) setGRc("str_" + i);
        assertEq(gRc, "str_199");
        for (var i = 0; i < 200; i++) setGRc(BigInt(i) + 10n);
        assertEq(gRc, 209n);
        for (var i = 0; i < 200; i++) setGRc(i * 2);
        assertEq(gRc, 398);

        // Writable -> non-writable invalidation (sloppy silent, strict TypeError)
        var gRo = 1;
        function writeRoSloppy(v) { gRo = v; }
        function writeRoStrict(v) { "use strict"; gRo = v; }
        for (var i = 0; i < 200; i++) { writeRoSloppy(i); writeRoStrict(i); }
        assertEq(gRo, 199);
        Object.defineProperty(globalThis, "gRo", { writable: false });
        writeRoSloppy(999);
        assertEq(gRo, 199, "non-writable global must ignore sloppy write");
        var roThrew = false;
        try { writeRoStrict(999); } catch (e) { roThrew = (e instanceof TypeError); }
        assertEq(roThrew, true, "non-writable global must throw TypeError in strict mode");

        // Data -> accessor (getter/setter) invalidation
        globalThis.gAcc = 10;
        function writeAcc(v) { gAcc = v; }
        for (var i = 0; i < 200; i++) writeAcc(i);
        assertEq(gAcc, 199);
        var accLog = 0;
        Object.defineProperty(globalThis, "gAcc", {
            get() { return accLog; },
            set(v) { accLog = v * 3; },
            configurable: true,
        });
        for (var i = 1; i <= 100; i++) writeAcc(i);
        assertEq(gAcc, 300, "setter on global must run after IC invalidation");

        // delete globalThis.gDel invalidation (strict ReferenceError vs sloppy recreate)
        globalThis.gDel = 1;
        function writeDelStrict(v) { "use strict"; gDel = v; }
        function writeDelSloppy(v) { gDel = v; }
        for (var i = 0; i < 200; i++) writeDelStrict(i);
        assertEq(gDel, 199);
        delete globalThis.gDel;
        var delThrew = false;
        try { writeDelStrict(5); } catch (e) { delThrew = (e instanceof ReferenceError); }
        assertEq(delThrew, true, "deleted global must throw ReferenceError in strict mode");
        writeDelSloppy(77);
        assertEq(globalThis.gDel, 77);

        // ---- 2. 1-hop & 2-hop upvalues + IncReturn ----
        function makeCounter() {
            var c = 0;
            return function () { c++; return c; };
        }
        var gC = makeCounter();
        for (var i = 0; i < 1000; i++) gC();
        assertEq(gC(), 1001, "IncReturn counter");

        // 1-hop and 2-hop read/write/inc/dec across nested envs (inline-one & multi-slot)
        function outer2Hop() {
            var a = 1;
            var b = 10;
            var s = "init";
            return function mid1Hop() {
                var m = 100;
                return function inner() {
                    a++;
                    b += 2;
                    m += 3;
                    s = "v" + a;
                    return a + b + m;
                };
            };
        }
        var hopFn = outer2Hop()();
        var hopLast = 0;
        for (var i = 0; i < 300; i++) hopLast = hopFn();
        // After 300 calls: a = 301, b = 610, m = 1000 => 1911
        assertEq(hopLast, 1911, "1-hop & 2-hop upvalue reads/writes");

        // TDZ on 1-hop & 2-hop let
        function tdz2Hop() {
            function mid() {
                return function innerRead() { return lateLet; };
            }
            function midWrite() {
                return function innerWrite(v) { lateLet = v; };
            }
            var r = mid();
            var w = midWrite();
            var rThrew = false, wThrew = false;
            try { r(); } catch (e) { rThrew = (e instanceof ReferenceError); }
            try { w(5); } catch (e) { wThrew = (e instanceof ReferenceError); }
            let lateLet = 42;
            for (var i = 0; i < 200; i++) w(i);
            return [rThrew, wThrew, r()];
        }
        var tdzRes = tdz2Hop();
        assertEq(tdzRes[0], true, "2-hop TDZ read throws ReferenceError");
        assertEq(tdzRes[1], true, "2-hop TDZ write throws ReferenceError");
        assertEq(tdzRes[2], 199, "2-hop let after init");

        // const assignment TypeError in nested closure
        function const2Hop() {
            const k = 7;
            return function () {
                return function () { k = 9; };
            };
        }
        var constThrew = false;
        try { const2Hop()()(); } catch (e) { constThrew = (e instanceof TypeError); }
        assertEq(constThrew, true, "const assignment in nested closure throws TypeError");

        // ---- 3. Fast leaf ThisProp & lightweight JIT-to-JIT method calls ----
        class Vec1 {
            constructor(a) { this.a = a; }
            get() { return this.a; }
            add(o) { return this.a + o.get(); }
        }
        var va = new Vec1(1), vb = new Vec1(2), vsum = 0;
        for (var i = 0; i < 1000; i++) vsum += va.add(vb);
        assertEq(vsum, 3000, "hot method_calls ThisProp + DirectJit");

        // Polymorphic receiver & getter on ThisProp must fall back cleanly
        var vPoly = { b: 0, a: 10, get: Vec1.prototype.get };
        assertEq(va.add(vPoly), 11, "polymorphic receiver on ThisProp");
        var vGetter = { get a() { return 25; }, get: Vec1.prototype.get };
        assertEq(va.add(vGetter), 26, "getter receiver on ThisProp");

        // Exceptions & stack traces across DirectJit calls
        function leafThrow(x) {
            if (x > 500) throw new RangeError("boom_" + x);
            return x + 1;
        }
        function callerThrow(x) { return leafThrow(x); }
        var throwOk = false;
        for (var i = 0; i <= 505; i++) {
            try {
                var r = callerThrow(i);
                assertEq(r, i + 1);
            } catch (e) {
                throwOk = (e instanceof RangeError) && e.message === "boom_501" && String(e.stack).indexOf("leafThrow") >= 0;
                break;
            }
        }
        assertEq(throwOk, true, "exception & stack trace across DirectJit call");

        // Deep recursion limit must throw RangeError cleanly
        function deepRec(n) { return n <= 0 ? 0 : 1 + deepRec(n - 1); }
        var recThrew = false;
        try { deepRec(20000); } catch (e) { recThrew = (e instanceof RangeError); }
        assertEq(recThrew, true, "deep recursion throws RangeError");

        // ---- 4. Cached RegExp literals, prebuilt shape, cached flags ----
        // Each loop iteration gets a fresh RegExp with independent lastIndex = 0
        var reCounts = 0;
        for (var i = 0; i < 400; i++) {
            var re = /a/g;
            assertEq(re.lastIndex, 0, "fresh regex literal starts at lastIndex 0");
            assertEq(re.test("aba"), true);
            assertEq(re.lastIndex, 1);
            reCounts += /x/g.flags.length;
        }
        assertEq(reCounts, 400);

        // regex_short_strings pattern
        var names = ["backgroundColor", "borderTopWidth", "marginLeft", "zIndex", "opacity", "WebkitTransform"];
        var rn = 0;
        for (var r = 0; r < 600; r++) {
            var s = names[r % names.length];
            var k = s.replace(/[A-Z]/g, function (c) { return "-" + c.toLowerCase(); });
            rn += k.replace(/-([a-z])/g, "$1").length;
            if (/^-?webkit/i.test(k)) rn++;
            var m = k.match(/-/g);
            if (m) rn += m.length;
            rn += /x/g.flags.length;
        }
        assertEq(rn, 8100, "regex_short_strings loop");

        // Mutating RegExp.prototype flag getter must invalidate builtin_flags cache
        var origDesc = Object.getOwnPropertyDescriptor(RegExp.prototype, "dotAll");
        Object.defineProperty(RegExp.prototype, "dotAll", { get() { return true; }, configurable: true });
        try {
            assertEq(/x/g.flags, "gs", "overridden RegExp.prototype.dotAll must be observed");
        } finally {
            Object.defineProperty(RegExp.prototype, "dotAll", origDesc);
        }
        assertEq(/x/g.flags, "g", "restored RegExp.prototype.dotAll");
    "##);

    // Global lexical `let` shadowing invalidation (`global_lex_gen`) across two top-level scripts.
    let mut rt = slop_js::Runtime::new();
    rt.eval(
        r#"
        globalThis.gLexShadow = 1;
        function writeLexShadow(v) { gLexShadow = v; }
        for (var i = 0; i < 200; i++) writeLexShadow(i);
        if (globalThis.gLexShadow !== 199) throw new Error("expected 199, got " + globalThis.gLexShadow);
        "#,
        "script1.js",
    )
    .expect("script1");
    rt.eval(
        r#"
        let gLexShadow = 1000;
        for (var i = 0; i < 100; i++) writeLexShadow(2000 + i);
        if (gLexShadow !== 2099) throw new Error("expected let 2099, got " + gLexShadow);
        if (globalThis.gLexShadow !== 199) throw new Error("expected globalThis 199, got " + globalThis.gLexShadow);
        "#,
        "script2.js",
    )
    .expect("script2");
}

#[test]
fn jit_sprint16_cold_ic_and_zero_alloc_map() {
    run(r##"
        // 1. Cold-IC DenseArrayOfObjs (setup loop triggers JIT before inner loop runs even once).
        function coldPropAccess() {
            function P(x, y) { this.x = x; this.y = y; }
            var ps = [];
            for (var i = 0; i < 100; i++) ps.push(new P(i, i + 1));
            var s = 0;
            for (var k = 0; k < 200; k++) {
                for (var j = 0; j < 100; j++) { var p = ps[j]; s += p.x + p.y; p.x = p.y; }
            }
            return s;
        }
        // k=0: sum_{j=0..99} (2j+1) = 10000; k=1..199: each sums 2*(j+1) = 10100 -> 10000 + 199*10100 = 2019900
        assertEq(coldPropAccess(), 2019900, "cold-IC DenseArrayOfObjs prop_access");

        // Shape-change & non-writable deopt on cold-IC DenseArrayOfObjs.
        function denseObjDeopt(mutateKind) {
            function P(x, y) { this.x = x; this.y = y; }
            var ps = [];
            for (var i = 0; i < 100; i++) ps.push(new P(i, i + 1));
            if (mutateKind === "shape") {
                ps[50].z = 99;
            } else if (mutateKind === "readonly") {
                Object.defineProperty(ps[25], "x", { writable: false });
            } else if (mutateKind === "strict_readonly") {
                Object.defineProperty(ps[25], "x", { writable: false });
                return (function() {
                    "use strict";
                    var acc = 0;
                    for (var j = 0; j < 100; j++) { var p = ps[j]; acc += p.x; p.x = p.y; }
                    return acc;
                })();
            }
            var s = 0;
            for (var k = 0; k < 5; k++) {
                for (var j = 0; j < 100; j++) { var p = ps[j]; s += p.x + p.y; p.x = p.y; }
            }
            return s;
        }
        assertEq(denseObjDeopt("shape"), 10000 + 4 * 10100, "shape-change deopt on DenseArrayOfObjs");
        // For readonly ps[25]: ps[25].x stays 25 instead of 26 for k=1..4 -> 4 less than normal.
        assertEq(denseObjDeopt("readonly"), 10000 + 4 * 10100 - 4, "non-writable deopt on DenseArrayOfObjs");
        var threw = false;
        try {
            denseObjDeopt("strict_readonly");
        } catch (e) {
            threw = e instanceof TypeError;
        }
        assertEq(threw, true, "strict non-writable deopt throws TypeError");

        // 2. Cold-IC ShapedObj (setup loop triggers JIT before hot object-property loop runs).
        function coldShapedObj(freezeMid) {
            var warm = 0;
            for (var i = 0; i < 120; i++) warm += i;
            var obj = { a: 1, b: 2 };
            if (freezeMid) Object.defineProperty(obj, "a", { writable: false });
            var sum = 0;
            for (var j = 0; j < 100; j++) {
                sum += obj.a + obj.b;
                obj.a = obj.a + 1;
            }
            return sum + warm;
        }
        // warm = 7140; normal: sum_{j=0..99} (j+1 + 2) = 100*3 + 4950 = 5250 -> 12390
        assertEq(coldShapedObj(false), 12390, "cold-IC ShapedObj normal");
        // readonly: obj.a stays 1 -> 100 * 3 = 300 -> 7440
        assertEq(coldShapedObj(true), 7440, "cold-IC ShapedObj non-writable deopt");

        // 3. Zero-alloc MapData / SetData prefix-u32 operations (0, large u32, non-ASCII, long prefix, tombstones).
        function mapSetZeroAllocEdge() {
            var m = new Map();
            var s = new Set();
            // Rounds of set/get/has/delete + re-insert after tombstone & compaction
            for (var r = 0; r < 4; r++) {
                for (var i = 0; i < 300; i++) {
                    m.set("k" + i, i * 3);
                    s.add("s" + i);
                }
                var sum = 0;
                var hits = 0;
                for (var i = 0; i < 300; i++) {
                    sum += m.get("k" + i);
                    if (m.has("k" + i)) hits++;
                    if (s.has("s" + i)) hits++;
                }
                assertEq(sum, 3 * (299 * 300 / 2), "map get sum round " + r);
                assertEq(hits, 600, "map/set has hits round " + r);
                // Missing keys
                var missHits = 0;
                for (var i = 300; i < 350; i++) {
                    if (m.has("k" + i)) missHits++;
                    if (s.has("s" + i)) missHits++;
                    if (m.delete("k" + i)) missHits++;
                    if (s.delete("s" + i)) missHits++;
                }
                assertEq(missHits, 0, "missing prefix-u32 keys");
                // Delete 2/3 of entries to trigger tombstones + compaction
                var delCount = 0;
                for (var i = 0; i < 300; i++) {
                    if (i % 3 !== 0) {
                        if (m.delete("k" + i)) delCount++;
                        if (s.delete("s" + i)) delCount++;
                    }
                }
                assertEq(delCount, 400, "deleted 200 map + 200 set entries");
                assertEq(m.size, 100, "map size after delete");
                assertEq(s.size, 100, "set size after delete");
            }

            // Boundary u32 values (0, 9, 10, 99, 100, 999999999, 2147483647, 4294967295), non-ASCII prefix, long prefix (>24 u16)
            var nums = [0, 9, 10, 99, 100, 999999999, 2147483647, 4294967295];
            var m2 = new Map();
            var s2 = new Set();
            for (var i = 0; i < nums.length; i++) {
                var v = nums[i];
                m2.set("\u03B1\u03B2" + v, i + 1);
                s2.add("\u03B1\u03B2" + v);
                m2.set("long_prefix_exceeding_stack_buf_" + v, i + 100);
                s2.add("long_prefix_exceeding_stack_buf_" + v);
            }
            for (var i = 0; i < nums.length; i++) {
                var v = nums[i];
                assertEq(m2.get("\u03B1\u03B2" + v), i + 1, "non-ASCII prefix get " + v);
                assertEq(s2.has("\u03B1\u03B2" + v), true, "non-ASCII prefix set has " + v);
                assertEq(m2.get("long_prefix_exceeding_stack_buf_" + v), i + 100, "long prefix get " + v);
                assertEq(s2.has("long_prefix_exceeding_stack_buf_" + v), true, "long prefix set has " + v);
                assertEq(m2.delete("\u03B1\u03B2" + v), true, "non-ASCII prefix delete " + v);
                assertEq(s2.delete("long_prefix_exceeding_stack_buf_" + v), true, "long prefix delete " + v);
            }
            assertEq(m2.size, nums.length, "m2 size after deleting non-ASCII keys");
            assertEq(s2.size, nums.length, "s2 size after deleting long-prefix keys");
        }
        mapSetZeroAllocEdge();

        // 4. JSON.stringify / JSON.parse edge cases (escapes, surrogates, control chars, floats, literals).
        var jObj = {
            ascii: "hello world",
            bmp: "caf\u00E9 \u65E5\u672C\u8A9E",
            esc: "a\"b\\c\bd\fe\nf\rg\th\u0000\u0001\u001f",
            paired: "\uD83D\uDE00",
            loneHi: "\uD800",
            loneLo: "\uDC00",
            t: true,
            f: false,
            nl: null,
            z: 0,
            fl: 1 / 3,
            arr: ["a", "b", 1.5, true, false, null],
        };
        var serialized = JSON.stringify(jObj);
        assertEq(serialized.indexOf("\\u0000") >= 0, true, "NUL escaped as \\u0000");
        assertEq(serialized.indexOf("\\u001f") >= 0, true, "0x1f escaped as \\u001f");
        assertEq(serialized.indexOf("\\ud800") >= 0, true, "lone high surrogate escaped");
        assertEq(serialized.indexOf("\\udc00") >= 0, true, "lone low surrogate escaped");
        assertEq(serialized.indexOf("\uD83D\uDE00") >= 0, true, "paired surrogate unescaped");
        var parsed = JSON.parse(serialized);
        assertEq(parsed.ascii, jObj.ascii, "json roundtrip ascii");
        assertEq(parsed.bmp, jObj.bmp, "json roundtrip bmp");
        assertEq(parsed.esc, jObj.esc, "json roundtrip escapes");
        assertEq(parsed.paired, jObj.paired, "json roundtrip paired surrogate");
        assertEq(parsed.loneHi, jObj.loneHi, "json roundtrip lone high surrogate");
        assertEq(parsed.loneLo, jObj.loneLo, "json roundtrip lone low surrogate");
        assertEq(parsed.t, true, "json roundtrip true");
        assertEq(parsed.f, false, "json roundtrip false");
        assertEq(parsed.nl, null, "json roundtrip null");
        assertEq(parsed.fl, 1 / 3, "json roundtrip float");
        assertEq(parsed.arr.join("|"), "a|b|1.5|true|false|", "json roundtrip array");

        // 5. String.prototype.concat multi-arg fast path.
        assertEq("hi".concat(), "hi", "concat 0 args");
        assertEq("hi".concat("!"), "hi!", "concat 1 arg");
        assertEq("a".concat("b", 1, true, null, "\u03B1"), "ab1truenull\u03B1", "concat multi args");
    "##);
}

#[test]
fn jit_sprint17_tier2_inlining_and_regexp_fast() {
    run(r##"
        // 1. Tier-2 GlobalNum + 2-level GlobalFn inlining & invalidation.
        var g_counter = 0, g_limit = 2000;
        function g_step(x) { g_counter += x; return g_counter; }
        function g_twice(x) { return g_step(x) + g_step(x); }
        function runGlobalsLoop() {
            var s = 0;
            for (var i = 0; i < g_limit; i++) s += g_twice(1);
            return s;
        }
        // Top-level global-counter loop (matches bench.rs::globals).
        for (var g_i = 0; g_i < g_limit; g_i++) g_twice(g_i & 3);
        assertEq(g_counter, 6000, "top-level global loop with 2-level inlining");

        // Warm function-scoped loop reading/writing globals + 2-level inlining.
        g_counter = 0;
        g_limit = 500;
        assertEq(runGlobalsLoop(), 1000 * 1001 / 2, "runGlobalsLoop warm 1");
        assertEq(g_counter, 1000, "g_counter after warm 1");

        // Invalidation A: redefine inner callee `g_step`.
        var savedStep = g_step;
        g_step = function (x) { g_counter += x * 10; return g_counter; };
        g_counter = 0;
        g_limit = 50;
        runGlobalsLoop();
        assertEq(g_counter, 1000, "redefined g_step invalidates Tier-2 guard");
        g_step = savedStep;

        // Invalidation B: redefine outer callee `g_twice`.
        var savedTwice = g_twice;
        g_twice = function (x) { return x * 7; };
        g_limit = 50;
        assertEq(runGlobalsLoop(), 350, "redefined g_twice invalidates Tier-2 guard");
        g_twice = savedTwice;

        // Invalidation C: assign a string to `g_counter`.
        g_counter = "s";
        g_limit = 3;
        runGlobalsLoop();
        assertEq(g_counter, "s111111", "string g_counter bails cleanly");

        // Invalidation D: accessor property on global `g_counter2`.
        var g_acc_val = 0;
        function g_inc2(x) { g_counter2 += x; return g_counter2; }
        globalThis.g_counter2 = 0;
        function runAccLoop(n) {
            var s = 0;
            for (var i = 0; i < n; i++) s += g_inc2(1);
            return s;
        }
        assertEq(runAccLoop(300), 300 * 301 / 2, "g_counter2 warm");
        Object.defineProperty(globalThis, "g_counter2", {
            get() { return g_acc_val; },
            set(v) { g_acc_val = v + 10; },
            configurable: true,
        });
        assertEq(runAccLoop(3), 11 + 22 + 33, "accessor g_counter2 invalidates Tier-2 guard");
        delete globalThis.g_counter2;

        // Invalidation E: non-writable global property.
        globalThis.g_ro = 10;
        function writeRo(n) {
            for (var i = 0; i < n; i++) g_ro = i;
            return g_ro;
        }
        assertEq(writeRo(300), 299, "g_ro writable warm");
        Object.defineProperty(globalThis, "g_ro", { value: 42, writable: false, configurable: true });
        assertEq(writeRo(10), 42, "non-writable g_ro bails cleanly");
        delete globalThis.g_ro;

        // 2. Tier-2 Monomorphic ShapedObj method inlining & invalidation.
        class Vec17 {
            constructor(a) { this.a = a; }
            get() { return this.a; }
            add(o) { return this.a + o.get(); }
        }
        function runMethods(a, b, n) {
            var s = 0;
            for (var i = 0; i < n; i++) s += a.add(b) + b.add(a);
            return s;
        }
        var va = new Vec17(3), vb = new Vec17(7);
        assertEq(runMethods(va, vb, 1000), 20000, "monomorphic method inlining");
        assertEq(runMethods(va, va, 500), 6000, "aliased receiver/arg method inlining");

        // Invalidation A: own `get` property added on `vb` (shape change + shadowing).
        var vbOwn = new Vec17(7);
        vbOwn.get = function () { return 100; };
        assertEq(runMethods(va, vbOwn, 10), (3 + 100 + 7 + 3) * 10, "own get shadows prototype");

        // Invalidation B: change `va`'s shape (`delete va.a` / extra prop).
        var vaExtra = new Vec17(3);
        vaExtra.extra = 99;
        assertEq(runMethods(vaExtra, vb, 10), 200, "different shape bails cleanly");

        // Invalidation C: non-number property value on `va`.
        var vaStr = new Vec17("x");
        assertEq(runMethods(vaStr, vb, 2), "0x77xx77x", "string field bails cleanly");

        // Invalidation D: mutate `Vec17.prototype.get`.
        var origGet = Vec17.prototype.get;
        Vec17.prototype.get = function () { return this.a * 10; };
        assertEq(runMethods(va, vb, 10), (3 + 70 + 7 + 30) * 10, "mutated prototype.get invalidates guard");
        Vec17.prototype.get = origGet;

        // 3. Tier-2 Hoisted UpvalClosure (`IncReturn` / `Env`) inlining & invalidation.
        function makeCounter(start) {
            var c = start;
            return {
                inc: function () { c++; return c; },
                dec: function () { c--; return c; },
                get: function () { return c; },
                set: function (v) { c = v; },
            };
        }
        function runClosureLoop(fn, n) {
            var s = 0;
            for (var i = 0; i < n; i++) s += fn();
            return s;
        }
        var ctr = makeCounter(0);
        assertEq(runClosureLoop(ctr.inc, 2000), 2000 * 2001 / 2, "hoisted IncReturn inc");
        assertEq(ctr.get(), 2000, "captured c updated");
        assertEq(runClosureLoop(ctr.dec, 500), 500 * (1999 + 1500) / 2, "hoisted IncReturn dec");
        assertEq(ctr.get(), 1500, "captured c decremented");
        assertEq(runClosureLoop(ctr.get, 500), 1500 * 500, "hoisted Env getter");

        // Invalidation A: reassign callee to a different function.
        assertEq(runClosureLoop(function () { return 42; }, 10), 420, "different closure invalidates guard");

        // Invalidation B: mutate captured `c` to string / BigInt.
        ctr.set("10");
        assertEq(runClosureLoop(ctr.inc, 3), 11 + 12 + 13, "string captured c bails cleanly");
        ctr.set(10n);
        assertEq(ctr.inc(), 11n, "BigInt captured c works");

        // 4. RegExp short-string fast paths & edge cases.
        var names = ["backgroundColor", "borderTopWidth", "marginLeft", "zIndex", "opacity", "WebkitTransform"];
        var expectedKebab = ["background-color", "border-top-width", "margin-left", "z-index", "opacity", "-webkit-transform"];
        for (var r = 0; r < 200; r++) {
            var idx = r % names.length;
            var s = names[idx];
            var k = s.replace(/[A-Z]/g, function (c) { return "-" + c.toLowerCase(); });
            assertEq(k, expectedKebab[idx], "callback replace /[A-Z]/g");
            var back = k.replace(/-([a-z])/g, "$1");
            assertEq(back.length, s.length, "$1 replace length");
            assertEq(/^-?webkit/i.test(k), idx === 5, "/^-?webkit/i.test");
            var m = k.match(/-/g);
            if (idx === 4) {
                assertEq(m, null, "no match returns null");
            } else {
                assertEq(m.length > 0, true, "match /-/g non-empty");
            }
        }
        // Anchored /i edge cases.
        assertEq(/^-?webkit/i.test("WebKitFoo"), true);
        assertEq(/^-?webkit/i.test("-WEBKIT-bar"), true);
        assertEq(/^-?webkit/i.test("x-webkit"), false);
        assertEq(/^-?webkit/i.test("--webkit"), false);

        // Substitution tokens: $$, $&, $`, $', $1, $2, undefined group.
        assertEq("ab-cd".replace(/([a-z]+)-([a-z]+)/, "$2:$$:$&:$`:$':$1"), "cd:$:ab-cd:::ab");
        assertEq("a1".replace(/a(b)?(\d)/, "[$1][$2]"), "[][1]");

        // Non-ASCII & Unicode surrogate pairs & empty matches.
        assertEq("caf\u00E9Bar".replace(/[A-Z]/g, function (c) { return "-" + c.toLowerCase(); }), "caf\u00E9-bar");
        assertEq("\uD83D\uDE00A\uD83D\uDE00".replace(/[A-Z]/g, function (c) { return c.toLowerCase(); }), "\uD83D\uDE00a\uD83D\uDE00");
        assertEq("\uD83D\uDE00".replace(/(?:)/gu, "|"), "|\uD83D\uDE00|", "unicode empty match advances by surrogate pair");
        assertEq("ab".match(/(?:)/g).length, 3, "empty global match");

        // Sticky `y` flag & `lastIndex` updates.
        var reY = /ab/y;
        reY.lastIndex = 0;
        assertEq(reY.test("abab"), true);
        assertEq(reY.lastIndex, 2);
        assertEq(reY.test("abab"), true);
        assertEq(reY.lastIndex, 4);
        assertEq(reY.test("abab"), false);
        assertEq(reY.lastIndex, 0);
        reY.lastIndex = 1;
        assertEq("xab".replace(reY, "Z"), "xZ");
        assertEq(reY.lastIndex, 3);
        assertEq("xab".replace(reY, "Z"), "xab");
        assertEq(reY.lastIndex, 0);
    "##);

    // Verify global lexical (`let`) shadowing bumps `global_lex_gen` and invalidates Tier-2 GlobalNum.
    let mut rt = slop_js::Runtime::new();
    let v1 = rt
        .eval(
            r#"
            globalThis.g_lex_test = 5;
            function sumLex(n) { var s = 0; for (var i = 0; i < n; i++) s += g_lex_test; return s; }
            sumLex(500)
            "#,
            "s1.js",
        )
        .unwrap();
    assert_eq!(rt.to_string(&v1), "2500");
    let v2 = rt.eval("let g_lex_test = 11; sumLex(500)", "s2.js").unwrap();
    assert_eq!(rt.to_string(&v2), "5500");
}

#[test]
fn sprint18_tier2_and_string_map_fast_paths() {
    run(r##"
        // 1. Parser closure_names refinement: `class V { constructor(a) { this.a = a; } ... }`
        //    must NOT falsely capture outer `var a`, unlocking Tier-2 InlinedMethod, while
        //    computed method keys `[a](a)` and real captures MUST still work!
        (function () {
            class V { constructor(a) { this.a = a; } get() { return this.a; } add(o) { return this.a + o.get(); } }
            var a = new V(1), b = new V(2), s = 0;
            for (var i = 0; i < 5000; i++) s += a.add(b);
            assertEq(s, 15000, "class V inside IIFE with same-named param a");
        })();

        (function () {
            var a = "dynKey";
            class W {
                [a](a) { return a + 10; }
                useOuter() { return a; }
            }
            var w = new W();
            assertEq(w.dynKey(5), 15, "computed key [a] captures outer a while param a shadows inside");
            assertEq(w.useOuter(), "dynKey", "real capture of outer a still works");
        })();

        // 2. Lazy Tier-2 loop compilation: second loop uses variable `g` initialized AFTER first hot loop.
        (function () {
            function counter() { var c = 0; return function () { c++; return c; }; }
            var s = 0;
            for (var i = 0; i < 200; i++) { var f = counter(); f(); s += f(); }
            var g = counter();
            for (var i = 0; i < 5000; i++) g();
            assertEq(s + g(), 5401, "lazy Tier-2 compilation for second loop with UpvalClosure");
        })();

        // 3. Map / Set Tier-2 with `ArithTR` `'k' + i` PrefixU32 + edge cases (-0, negative, fractional, > u32).
        (function () {
            var m = new Map(), s = new Set(), n = 0;
            for (var r = 0; r < 3; r++) {
                for (var i = 0; i < 1000; i++) { m.set("k" + i, i); s.add(i); }
                for (var i = 0; i < 1000; i++) { n += m.get("k" + i); if (s.has(i * 2)) n++; }
                for (var i = 0; i < 1000; i += 2) { m.delete("k" + i); s.delete(i); }
            }
            assertEq(n + m.size + s.size, 1501000, "Map/Set ArithTR PrefixU32 Tier-2");

            // Edge cases that must deopt cleanly from PrefixU32: negative, -0, fractional, > u32.
            function mapEdge(vals) {
                var mm = new Map();
                for (var i = 0; i < vals.length; i++) {
                    var v = vals[i];
                    mm.set("k" + v, i);
                }
                return mm;
            }
            var edgeArr = [];
            for (var i = 0; i < 100; i++) edgeArr.push(i);
            edgeArr.push(-1, -0, 1.5, 4294967296);
            var me = mapEdge(edgeArr);
            assertEq(me.get("k-1"), 100, "negative key deopt");
            assertEq(me.get("k0"), 101, "-0 key maps to k0");
            assertEq(me.get("k1.5"), 102, "fractional key deopt");
            assertEq(me.get("k4294967296"), 103, "> u32::MAX key deopt");
        })();

        // 4. String concat `s += 'ab' + i` fused in-place append + `parts.push('x' + i)` + fast `Array.prototype.join`.
        (function () {
            var s = "";
            for (var i = 0; i < 1000; i++) { s += "ab" + i; }
            assertEq(s.length, 4890, "fused s += 'ab' + i length");
            assertEq(s.slice(0, 10), "ab0ab1ab2a", "fused s += 'ab' + i prefix");

            // Non-string fallback for `s += 'ab' + i` (when `s` starts as a number).
            var numS = 0;
            for (var i = 0; i < 5; i++) { numS += "ab" + i; }
            assertEq(numS, "0ab0ab1ab2ab3ab4", "non-string s fallback");

            // Alias check: `s` kept in `snap` must not be mutated in place!
            var a = "hi";
            var snap = a;
            for (var i = 0; i < 50; i++) { a += "x" + i; }
            assertEq(snap, "hi", "aliased string snapshot not mutated");
            assertEq(a.slice(0, 8), "hix0x1x2", "append after snapshot");

            // `parts.push('x' + i)` Tier-2 DenseArrayPush PrefixU32 + fast dense `join`.
            var parts = [];
            for (var i = 0; i < 500; i++) parts.push("x" + i);
            var joined = parts.join(",");
            assertEq(joined.length, 2389, "DenseArrayPush PrefixU32 + fast join length");
            assertEq(joined.slice(0, 11), "x0,x1,x2,x3", "fast join prefix");

            // Fast join edge cases: holes, null, undefined, empty separator, numbers, prototype index.
            var sparseish = ["a", undefined, null, , "b"];
            assertEq(sparseish.join("-"), "a----b", "join with null/undefined/hole");
            assertEq(["a", "b", "c"].join(""), "abc", "join with empty separator");
            assertEq([].join(","), "", "join empty array");
            assertEq(["a", 1, "b"].join(","), "a,1,b", "join mixed string/number");
        })();
    "##);

    // 5. Top-level script `for` loop with `Op::SetRet` completion value (Tier-2 GlobalNum + GlobalFn + SetRet).
    let mut rt = slop_js::Runtime::new();
    let v_globals = rt
        .eval(
            r#"
            var counter = 0, limit = 5000;
            function step(x) { counter += x; return counter; }
            function twice(x) { return step(x) + step(x); }
            for (var i = 0; i < limit; i++) twice(i & 3);
            counter + Math.max(1, 2)
            "#,
            "globals_t2.js",
        )
        .unwrap();
    assert_eq!(rt.to_string(&v_globals), "15002");

    // Verify completion value of a top-level loop itself (returned directly from eval!).
    let mut rt2 = slop_js::Runtime::new();
    let v_ret = rt2
        .eval(
            r#"
            var acc = 0, lim = 2000;
            function addOne(x) { acc += x; return acc; }
            for (var i = 0; i < lim; i++) addOne(1);
            "#,
            "set_ret_val.js",
        )
        .unwrap();
    assert_eq!(rt2.to_string(&v_ret), "2000");

    // Verify 0-iteration top-level loop does NOT overwrite `frame.ret` (`undefined`).
    let mut rt3 = slop_js::Runtime::new();
    let v_zero = rt3
        .eval(
            r#"
            var acc = 0, lim = 0;
            function addOne(x) { acc += x; return acc; }
            for (var i = 0; i < lim; i++) addOne(1);
            "#,
            "set_ret_zero.js",
        )
        .unwrap();
    assert_eq!(rt3.to_string(&v_zero), "undefined");
}

#[test]
fn jit_sprint20_perf_fast_paths() {
    run(r##"
        // 1. MapData backward-shift deletion + small-int bitset edge cases.
        (function () {
            var m = new Map(), s = new Set();
            // -0 and +0 normalize to +0; NaN, floats, negatives, and >= 131072 bypass bitset cleanly.
            s.add(-0);
            assertEq(s.has(0), true, "Set has(+0) after add(-0)");
            assertEq(s.has(-0), true, "Set has(-0)");
            assertEq(Object.is(Array.from(s)[0], 0), true, "Set normalizes -0 to +0");
            s.add(NaN);
            s.add(1.5);
            s.add(-1);
            s.add(131071);
            s.add(131072);
            s.add(Infinity);
            assertEq(s.has(NaN), true);
            assertEq(s.has(1.5), true);
            assertEq(s.has(-1), true);
            assertEq(s.has(131071), true);
            assertEq(s.has(131072), true);
            assertEq(s.has(Infinity), true);
            assertEq(s.delete(0), true);
            assertEq(s.has(0), false);
            assertEq(s.delete(0), false);
            assertEq(s.delete(131071), true);
            assertEq(s.has(131071), false);
            s.clear();
            assertEq(s.size, 0);
            assertEq(s.has(131072), false);

            // Multi-round delete/re-insert preserves exact insertion order & values.
            for (var r = 0; r < 5; r++) {
                for (var i = 0; i < 400; i++) { m.set("k" + i, i + r); s.add(i); }
                for (var i = 0; i < 400; i++) {
                    assertEq(m.get("k" + i), i + r);
                    assertEq(s.has(i * 2), i * 2 < 400);
                }
                for (var i = 0; i < 400; i += 2) {
                    assertEq(m.delete("k" + i), true);
                    assertEq(s.delete(i), true);
                }
                assertEq(m.size, 200);
                assertEq(s.size, 200);
            }
            // Verify insertion order of remaining odd keys.
            var keys = Array.from(s);
            assertEq(keys.length, 200);
            assertEq(keys[0], 1);
            assertEq(keys[199], 399);
        })();

        // 2. Escape-free literal RegExp fast paths & prototype monkey-patch invalidation.
        (function () {
            function runRegexOps(s) {
                var k = s.replace(/[A-Z]/g, function (c) { return "-" + c.toLowerCase(); });
                var back = k.replace(/-([a-z])/g, "$1");
                var isWebkit = /^-?webkit/i.test(k);
                var dashes = k.match(/-/g);
                var fl = /x/g.flags;
                return back + "|" + isWebkit + "|" + (dashes ? dashes.length : 0) + "|" + fl;
            }
            for (var i = 0; i < 200; i++) {
                assertEq(runRegexOps("WebkitTransform"), "webkittransform|true|2|g");
                assertEq(runRegexOps("opacity"), "opacity|false|0|g");
                assertEq(runRegexOps("backgroundColor"), "backgroundcolor|false|1|g");
            }
            // Legacy RegExp.$1 / lastMatch updated by fast paths.
            "a-b".replace(/-([a-z])/g, "$1");
            assertEq(RegExp.$1, "b", "RegExp.$1 updated by literal replace fast path");
            assertEq(RegExp.lastMatch, "-b", "RegExp.lastMatch updated");

            // Exception inside replacer callback propagates cleanly.
            var cbThrew = false;
            try {
                for (var i = 0; i < 100; i++) {
                    "aB".replace(/[A-Z]/g, function () { if (i === 80) throw new TypeError("rep_boom"); return "x"; });
                }
            } catch (e) {
                cbThrew = e instanceof TypeError && e.message === "rep_boom";
            }
            assertEq(cbThrew, true, "exception in replacer callback propagates");

            // Monkey-patching RegExp.prototype.test invalidates /lit/.test(k).
            var origTest = RegExp.prototype.test;
            RegExp.prototype.test = function () { return "patched_test"; };
            try {
                var r = null;
                for (var i = 0; i < 100; i++) r = /^-?webkit/i.test("opacity");
                assertEq(r, "patched_test", "monkey-patched RegExp.prototype.test must run");
            } finally {
                RegExp.prototype.test = origTest;
            }

            // Monkey-patching String.prototype.match invalidates s.match(/lit/g).
            var origMatch = String.prototype.match;
            String.prototype.match = function () { return ["patched_match"]; };
            try {
                var m = null;
                for (var i = 0; i < 100; i++) m = "a-b".match(/-/g);
                assertEq(m[0], "patched_match", "monkey-patched String.prototype.match must run");
            } finally {
                String.prototype.match = origMatch;
            }

            // Monkey-patching RegExp.prototype[Symbol.replace] invalidates s.replace(/lit/, ...).
            var origSymRep = RegExp.prototype[Symbol.replace];
            RegExp.prototype[Symbol.replace] = function () { return "patched_rep"; };
            try {
                var out1 = "", out2 = "";
                for (var i = 0; i < 100; i++) {
                    out1 = "a-b".replace(/-([a-z])/g, "$1");
                    out2 = "aB".replace(/[A-Z]/g, function (c) { return c; });
                }
                assertEq(out1, "patched_rep", "monkey-patched Symbol.replace (str) must run");
                assertEq(out2, "patched_rep", "monkey-patched Symbol.replace (fn) must run");
            } finally {
                RegExp.prototype[Symbol.replace] = origSymRep;
            }
        })();

        // 3. Zero-stack `s += 'prefix' + i` in-place append & aliasing/edge-case safety.
        (function () {
            var s = "";
            for (var i = 0; i < 2000; i++) { s += "ab" + i; }
            var expectedLen = 0;
            for (var i = 0; i < 2000; i++) expectedLen += 2 + String(i).length;
            assertEq(s.length, expectedLen, "fused s += prefix + i length");
            assertEq(s.startsWith("ab0ab1ab2"), true);
            assertEq(s.endsWith("ab1998ab1999"), true);

            // Aliasing: modifying `s` must NOT mutate `alias`.
            var s2 = "start";
            var alias = s2;
            for (var i = 0; i < 100; i++) { s2 += "p" + i; }
            assertEq(alias, "start", "aliased string must remain immutable");

            // Edge numeric values: -0, negative, float, NaN, Infinity.
            var s3 = "";
            var edgeNums = [-0, -5, 1.5, NaN, Infinity];
            for (var k = 0; k < edgeNums.length; k++) {
                var v = edgeNums[k];
                s3 += ":" + v;
            }
            assertEq(s3, ":0:-5:1.5:NaN:Infinity", "edge numeric appends");
        })();

        // 4. Tier-2A Escape Analysis for non-escaping 1-upvalue closure factories.
        (function () {
            function counter() { var c = 0; return function () { c++; return c; }; }
            var s = 0;
            for (var i = 0; i < 5000; i++) { var f = counter(); f(); s += f(); }
            assertEq(s, 10000, "non-escaping counter() EA loop");

            // Two calls in the same expression (`f() + f()`) must not alias return values!
            var s2 = 0;
            for (var i = 0; i < 3000; i++) { var f = counter(); s2 += f() + f(); }
            assertEq(s2, 9000, "f() + f() returns 1 + 2 = 3 per iteration");

            // Parameterized factory `counterFrom(start)`.
            function counterFrom(start) { var c = start; return function () { c++; return c; }; }
            var s3 = 0;
            for (var i = 0; i < 2000; i++) { var f = counterFrom(i); s3 += f(); }
            // sum_{i=0..1999} (i + 1) = 2000 * 2001 / 2 = 2001000
            assertEq(s3, 2001000, "parameterized counterFrom(i) EA loop");

            // Reassigning factory invalidates pre-header guard.
            function runFactory(fn, n) {
                var acc = 0;
                for (var i = 0; i < n; i++) { var f = fn(); f(); acc += f(); }
                return acc;
            }
            assertEq(runFactory(counter, 2000), 4000, "warm factory loop");
            assertEq(runFactory(function () { var c = 10; return function () { c += 5; return c; }; }, 50), 1000, "different factory invalidates guard");

            // Escaping closure must NOT be scalar-replaced.
            var escaped = null;
            for (var i = 0; i < 1000; i++) { var f = counter(); f(); escaped = f; }
            assertEq(escaped(), 2, "escaped closure preserves state");
        })();

        // 5. JSON.parse / JSON.stringify 16-digit float exactness.
        (function () {
            var arr = [];
            for (var i = 0; i < 500; i++) arr.push({ id: i, v: i / 3, a: [i / 3, -i / 7] });
            var back = JSON.parse(JSON.stringify(arr));
            for (var i = 0; i < 500; i++) {
                assertEq(back[i].v, i / 3, "exact float roundtrip i=" + i);
                assertEq(back[i].a[0], i / 3, "exact leaf-array float roundtrip");
                assertEq(back[i].a[1], i === 0 ? 0 : -i / 7, "exact negative leaf-array float roundtrip");
            }
        })();
    "##);
}

#[test]
fn jit_sprint22_map_short_ascii_regex_json_join() {
    run(r##"
        // 1. MapData ShortAscii canonicalization, iteration, compaction, and edge keys.
        (function () {
            const m = new Map();
            for (let i = 0; i < 200; i++) m.set("k" + i, i * 3);
            assertEq(m.get("k5"), 15, "k + 5 matches literal k5");
            assertEq(m.has("k199"), true, "k + 199 matches literal k199");
            m.set("k5", 999);
            assertEq(m.get("k" + 5), 999, "literal set updates ShortAscii entry");

            // Edge lengths: empty (0), 7-byte max ("k123456"), 8-byte (>7, heap JsStr), Latin-1, non-Latin-1.
            m.set("", 10);
            m.set("k" + 123456, 70);
            m.set("k" + 1234567, 80);
            m.set("\u00ff" + 1, 90);
            m.set("\u20ac" + 1, 100);
            assertEq(m.get(""), 10, "empty string key");
            assertEq(m.get("k123456"), 70, "7-byte ShortAscii key");
            assertEq(m.get("k1234567"), 80, "8-byte heap key");
            assertEq(m.get("\u00ff1"), 90, "Latin-1 ShortAscii key");
            assertEq(m.get("\u20ac1"), 100, "non-Latin-1 heap key");

            // Delete > half to trigger compaction and verify insertion order via keys(), entries(), forEach().
            for (let i = 0; i < 150; i++) assertEq(m.delete("k" + i), true);
            assertEq(m.delete("k0"), false, "already deleted");
            assertEq(m.delete("k150"), true, "literal delete of ShortAscii key");
            assertEq(m.has("k" + 150), false, "deleted key is gone");

            const keys = Array.from(m.keys());
            assertEq(keys[0], "k151", "first remaining key in order");
            assertEq(keys[keys.length - 1], "\u20ac1", "last inserted key in order");
            assertEq(keys.length, 49 + 5, "exact surviving key count");

            let sum = 0;
            let count = 0;
            m.forEach(function (v, k) {
                if (k === "k151") assertEq(v, 151 * 3);
                sum += v;
                count++;
            });
            assertEq(count, keys.length, "forEach visits every live entry");
            assertEq(sum > 0, true);

            // Set with short ASCII keys + copy_set via Set.prototype.union.
            const s = new Set();
            for (let i = 0; i < 100; i++) s.add("s" + i);
            assertEq(s.has("s42"), true, "Set ShortAscii canonical lookup");
            assertEq(s.delete("s42"), true, "Set ShortAscii literal delete");
            assertEq(s.has("s" + 42), false, "Set ShortAscii deleted");
            const s2 = s.union(new Set(["extra", "s1"]));
            assertEq(s2.has("s0"), true);
            assertEq(s2.has("extra"), true);
            assertEq(s2.size, 100);
        })();

        // 2. RegExp ASCII fast paths + ASCII_CHARS + toLowerCase/toUpperCase.
        (function () {
            const names = ["backgroundColor", "borderTopWidth", "marginLeft", "zIndex", "opacity", "WebkitTransform"];
            const expectedKebab = ["background-color", "border-top-width", "margin-left", "z-index", "opacity", "-webkit-transform"];
            for (let r = 0; r < 50; r++) {
                for (let i = 0; i < names.length; i++) {
                    const s = names[i];
                    const k = s.replace(/[A-Z]/g, function (c) { return "-" + c.toLowerCase(); });
                    assertEq(k, expectedKebab[i], "kebab replace " + s);
                    const back = k.replace(/-([a-z])/g, "$1");
                    assertEq(back, expectedKebab[i].replace(/-/g, ""), "$1 replace " + k);
                    assertEq(/^-?webkit/i.test(k), i === 5, "webkit test " + k);
                    const m = k.match(/-/g);
                    const dashCount = expectedKebab[i].split("-").length - 1;
                    assertEq(m ? m.length : 0, dashCount, "dash match count " + k);
                }
            }
            // Greedy backtrack edge case for StartOptLitAsciiCI (`/^w?webkit/i`).
            assertEq(/^w?webkit/i.test("webkit"), true, "optional char backtracks when overlapping lit");
            assertEq(RegExp.lastMatch, "webkit", "lastMatch after backtrack");
            assertEq(/^w?webkit/i.test("WWebKit"), true, "optional char matches greedily");
            assertEq(RegExp.lastMatch, "WWebKit", "lastMatch greedy");

            // Non-global LitCapRange + RegExp.$1.
            assertEq("a-b-c".replace(/-([a-z])/, "$1"), "ab-c", "non-global LitCapRange");
            assertEq(RegExp.$1, "b", "RegExp.$1 updated by LitCapRange fast path");
            assertEq(RegExp.lastMatch, "-b", "RegExp.lastMatch updated by LitCapRange fast path");

            // Case conversion fast paths (1-char ASCII, short ASCII, empty, non-ASCII).
            assertEq("".toLowerCase(), "");
            assertEq("A".toLowerCase(), "a");
            assertEq("a".toUpperCase(), "A");
            assertEq("HelloWorld!".toLowerCase(), "helloworld!");
            assertEq("HelloWorld!".toUpperCase(), "HELLOWORLD!");
            assertEq("\u03A3".toLowerCase(), "\u03C3");
        })();

        // 3. Array.prototype.join direct-copy fast path.
        (function () {
            const parts = [];
            for (let i = 0; i < 1000; i++) parts.push("x" + i);
            const j1 = parts.join(",");
            assertEq(j1.startsWith("x0,x1,x2"), true);
            assertEq(j1.endsWith("x998,x999"), true);
            assertEq(["a", null, undefined, "b"].join(","), "a,,,b");
            assertEq(["a", "b", "c"].join(""), "abc");
            assertEq(["a", "b", "c"].join(" -- "), "a -- b -- c");
        })();

        // 4. JSON.parse shape reuse, duplicate keys, __proto__, and float exactness.
        (function () {
            const arr = [];
            for (let i = 0; i < 100; i++) {
                arr.push({ id: i, name: "item" + i, tags: ["a", "b"], ok: i % 2 === 0, v: i / 3 });
            }
            const s = JSON.stringify(arr);
            const back = JSON.parse(s);
            assertEq(back.length, 100);
            assertEq(back[1].v, 1 / 3, "0.3333333333333333 exact");
            assertEq(back[2].v, 2 / 3, "0.6666666666666666 exact");
            assertEq(JSON.parse("0.0003333333333333333"), 0.0003333333333333333);
            assertEq(JSON.parse("0.9999999999999999"), 0.9999999999999999);
            assertEq(Object.is(JSON.parse("-0.0"), -0), true, "-0.0 exact");
            assertEq(JSON.stringify(1e21), "1e+21");
            assertEq(JSON.stringify(5e-7), "5e-7");

            // Duplicate keys (both initial object and shape-predicted subsequent object).
            const dups = JSON.parse('[{"a":1,"b":2},{"a":1,"a":9}]');
            assertEq(dups[0].a, 1);
            assertEq(dups[1].a, 9, "duplicate key overwrites previous value");
            assertEq(Object.keys(dups[1]).join(","), "a");

            // __proto__ must be an own data property, not mutate [[Prototype]].
            const protos = JSON.parse('[{"__proto__":{"x":1},"a":2},{"__proto__":{"x":3},"a":4}]');
            for (let i = 0; i < protos.length; i++) {
                assertEq(Object.getPrototypeOf(protos[i]), Object.prototype, "__proto__ does not change prototype");
                assertEq(Object.prototype.hasOwnProperty.call(protos[i], "__proto__"), true, "__proto__ is own property");
                assertEq(protos[i]["__proto__"].x, i === 0 ? 1 : 3, "__proto__ value preserved");
                assertEq(protos[i].a, i === 0 ? 2 : 4);
            }
        })();
    "##);
}

#[test]
fn jit_sprint24_map_int_slots_swisstable_and_regex_cb() {
    run(r##"
        // 1. Dense-int Set & Map (`int_slots`), deletion/re-insertion order, open cursor compaction.
        (function () {
            var s = new Set(), m = new Map();
            for (var i = 0; i < 600; i++) {
                s.add(i);
                m.set(i, i * 10);
            }
            // Open an iterator, advance halfway, then delete > half to trigger compaction.
            var it = s.values();
            for (var k = 0; k < 100; k++) assertEq(it.next().value, k);
            for (var i = 0; i < 600; i += 2) {
                assertEq(s.delete(i), true);
                assertEq(m.delete(i), true);
            }
            // Iterator continues at the next surviving odd key (101).
            assertEq(it.next().value, 101, "open cursor survives int_slots compaction");
            // Re-insert even keys: they must appear AFTER surviving odd keys.
            for (var i = 0; i < 600; i += 2) {
                s.add(i);
                m.set(i, i * 100);
            }
            assertEq(s.size, 600);
            assertEq(m.size, 600);
            assertEq(m.get(1), 10);
            assertEq(m.get(2), 200);
            var arr = Array.from(s);
            assertEq(arr[0], 1, "first surviving odd key");
            assertEq(arr[299], 599, "last surviving odd key");
            assertEq(arr[300], 0, "first re-inserted even key");
            assertEq(arr[599], 598, "last re-inserted even key");

            // Sparse-to-dense migration: insert 5000 (goes to buckets), then 0..5000 (grows int_slots past 5000).
            var m2 = new Map();
            m2.set(5000, "five-k");
            assertEq(m2.get(5000), "five-k");
            for (var i = 0; i < 5000; i++) m2.set(i, i);
            assertEq(m2.size, 5001, "no duplicate when 5000 migrates from buckets to int_slots");
            assertEq(m2.get(5000), "five-k", "migrated value preserved");
            m2.set(5000, "updated-5k");
            assertEq(m2.size, 5001, "updating migrated key does not duplicate");
            assertEq(m2.get(5000), "updated-5k");
            assertEq(m2.delete(5000), true);
            assertEq(m2.has(5000), false);
            assertEq(m2.size, 5000);

            // SwissTable tombstone reuse & SameValueZero (-0 -> +0, NaN === NaN).
            var m3 = new Map();
            m3.set(-0, "zero");
            m3.set(NaN, "nan");
            assertEq(m3.get(0), "zero");
            assertEq(Object.is(Array.from(m3.keys())[0], 0), true);
            assertEq(m3.get(NaN), "nan");
            for (var r = 0; r < 6; r++) {
                for (var i = 0; i < 200; i++) m3.set("k" + i, i + r);
                for (var i = 0; i < 200; i += 2) assertEq(m3.delete("k" + i), true);
                for (var i = 0; i < 200; i += 2) assertEq(m3.has("k" + i), false);
                for (var i = 1; i < 200; i += 2) assertEq(m3.get("k" + i), i + r);
            }

            // WeakMap & WeakSet with live object keys.
            var wm = new WeakMap(), ws = new WeakSet();
            var obj1 = { a: 1 }, obj2 = { b: 2 };
            wm.set(obj1, 42);
            ws.add(obj2);
            assertEq(wm.get(obj1), 42);
            assertEq(ws.has(obj2), true);
            assertEq(wm.delete(obj1), true);
            assertEq(wm.has(obj1), false);
        })();

        // 2. Pure-case RegExp literal replacer fast path + String.prototype.toLowerCase invalidation.
        (function () {
            function toKebab(s) {
                return s.replace(/[A-Z]/g, function (c) { return "-" + c.toLowerCase(); });
            }
            function toUpperFirst(s) {
                return s.replace(/[a-z]/, function (c) { return c.toUpperCase(); });
            }
            for (var i = 0; i < 300; i++) {
                assertEq(toKebab("WebkitTransform"), "-webkit-transform");
                assertEq(toKebab("opacity"), "opacity");
                assertEq(toUpperFirst("hello"), "Hello");
            }
            // RegExp.lastMatch updated by pure-case fast path.
            "fooBarBaz".replace(/[A-Z]/g, function (c) { return "-" + c.toLowerCase(); });
            assertEq(RegExp.lastMatch, "B", "RegExp.lastMatch updated by pure-case replacer");

            // Monkey-patching String.prototype.toLowerCase must invalidate pure-case fast path.
            var origLower = String.prototype.toLowerCase;
            String.prototype.toLowerCase = function () { return "!"; };
            try {
                var out = "";
                for (var i = 0; i < 100; i++) {
                    out = toKebab("aB");
                }
                assertEq(out, "a-!", "monkey-patched toLowerCase must be observed");
            } finally {
                String.prototype.toLowerCase = origLower;
            }
            assertEq(toKebab("aB"), "a-b", "restored toLowerCase works again");
        })();
    "##);

    // 3. Runtime::new() cached tables preserve full realm isolation.
    let mut rt1 = slop_js::Runtime::new();
    let mut rt2 = slop_js::Runtime::new();
    rt1.eval("String.prototype.toLowerCase = function() { return 'X'; }; Object.prototype.leaked = 1;", "rt1.js").unwrap();
    let v1 = rt1.eval("'Ab'.replace(/[A-Z]/g, function(c) { return '-' + c.toLowerCase(); })", "rt1_check.js").unwrap();
    let v2 = rt2.eval("'Ab'.replace(/[A-Z]/g, function(c) { return '-' + c.toLowerCase(); }) + '|' + ({}).leaked", "rt2_check.js").unwrap();
    assert_eq!(rt1.to_string(&v1), "-Xb");
    assert_eq!(rt2.to_string(&v2), "-ab|undefined");
}

#[test]
fn sprint26_sse2_swisstable_opt_fn_json_prop_cse_regressions() {
    run(r##"
        function assertEq(a, b, msg) {
            if (!Object.is(a, b)) throw new Error((msg || "assertEq") + ": expected " + b + ", got " + a);
        }

        // 1. SSE2 SwissTable probing (wrap-around across 16-byte mirrored tail, tombstones, rehash, compact)
        //    + Tier-2 inline Set/Map dense-int fast paths (including negative & >= INT_BITS_MAX).
        (function () {
            var m = new Map();
            var s = new Set();
            // Fill past multiple rehashes (16 -> 32 -> 64 -> 128 -> 256 -> 512 -> 1024),
            // delete heavily to exercise tombstones + was_never_full + mirrored tail wrap-around, then reinsert.
            for (var r = 0; r < 5; r++) {
                for (var i = 0; i < 600; i++) {
                    m.set("k" + i, i + r);
                    m.set("long_string_key_" + i, i * 2 + r);
                    s.add(i);
                }
                for (var i = 0; i < 600; i++) {
                    assertEq(m.get("k" + i), i + r, "map short hit");
                    assertEq(m.get("long_string_key_" + i), i * 2 + r, "map long hit");
                    assertEq(s.has(i), true, "set dense int hit");
                    assertEq(s.has(i + 1000), false, "set dense int miss");
                }
                // Boundary keys: negative ints and >= INT_BITS_MAX (131072).
                for (var i = -5; i < 0; i++) {
                    s.add(i);
                    assertEq(s.has(i), true, "set neg int hit");
                    assertEq(s.delete(i), true, "set neg int del");
                    assertEq(s.has(i), false, "set neg int after del");
                }
                for (var i = 131070; i < 131080; i++) {
                    s.add(i);
                    assertEq(s.has(i), true, "set boundary hit");
                    assertEq(s.delete(i), true, "set boundary del");
                    assertEq(s.has(i), false, "set boundary after del");
                }
                for (var i = 0; i < 600; i += 2) {
                    assertEq(m.delete("k" + i), true, "map short del");
                    assertEq(m.delete("k" + i), false, "map short del twice");
                    assertEq(m.delete("long_string_key_" + i), true, "map long del");
                    assertEq(s.delete(i), true, "set dense del");
                    assertEq(s.delete(i), false, "set dense del twice");
                }
                for (var i = 0; i < 600; i++) {
                    assertEq(m.has("k" + i), i % 2 === 1, "map short post-del");
                    assertEq(m.has("long_string_key_" + i), i % 2 === 1, "map long post-del");
                    assertEq(s.has(i), i % 2 === 1, "set post-del");
                }
            }
        })();

        // 2. DIGIT_PAIRS integer formatting edge cases + SSE2 single-char String.prototype.split.
        (function () {
            var edgeNums = [0, -0, 1, -1, 9, 10, 99, 100, 999, 1000, 99999, 2147483647, -2147483648, 999999999999999, -999999999999999];
            var expect = ["0", "0", "1", "-1", "9", "10", "99", "100", "999", "1000", "99999", "2147483647", "-2147483648", "999999999999999", "-999999999999999"];
            for (var i = 0; i < edgeNums.length; i++) {
                assertEq("" + edgeNums[i], expect[i], "str concat edge " + i);
                assertEq(JSON.stringify(edgeNums[i]), expect[i], "json edge " + i);
            }
            var acc = "";
            for (var i = 0; i < 100; i++) acc += "p" + i;
            assertEq(acc.startsWith("p0p1p2p3p4p5p6p7p8p9p10"), true, "push_prefix_u32");

            // SSE2 single-char split: consecutive delimiters, empty, limit, lengths crossing 8/16/24 boundaries, non-ASCII BMP.
            assertEq("".split(",").length, 1);
            assertEq(",,,".split(",").join("|"), "|||");
            assertEq("a,b,c,d,e,f,g,h,i,j,k,l,m".split(",").length, 13);
            assertEq("a,b,c,d,e,f,g,h,i,j,k,l,m".split(",", 5).join("-"), "a-b-c-d-e");
            assertEq("01234567,89abcdef,ghijklmn,op".split(",").join("|"), "01234567|89abcdef|ghijklmn|op");
            assertEq("α·β·γ·δ·ε·ζ·η·θ·ι·κ".split("·").length, 10);
        })();

        // 3. array_callbacks OptFn (captured numeric env var, bailouts, dense numeric indexOf).
        (function () {
            var a = [];
            for (var i = 0; i < 200; i++) a.push(i);
            var total = 0;
            for (var r = 0; r < 10; r++) {
                var n = 0;
                a.forEach(function (x) { n += x & 1; });
                total += n;
            }
            assertEq(total, 1000, "forEach captured env OptFn");

            // Bailout mid-array on non-numeric element must preserve prior captured env updates.
            var mixed = [1, 2, 3, "4", 5];
            var acc = 10;
            mixed.forEach(function (x) { acc += +x; });
            assertEq(acc, 25, "forEach env bailout mid-array");

            // Bailout when captured env starts non-numeric.
            var strAcc = "s:";
            [1, 2, 3].forEach(function (x) { strAcc += x; });
            assertEq(strAcc, "s:123", "forEach non-numeric env fallback");

            // Dense numeric indexOf edge cases: NaN, -0 === +0, negative fromIndex, out of bounds.
            var nums = [0, 1, NaN, 2, 3];
            assertEq(nums.indexOf(-0), 0, "indexOf -0 matches +0");
            assertEq(nums.indexOf(NaN), -1, "indexOf NaN is -1");
            assertEq(nums.indexOf(3, -1), 4, "indexOf negative fromIndex");
            assertEq(nums.indexOf(0, 10), -1, "indexOf out-of-range fromIndex");
        })();

        // 4. JSON pre-quoted keys with escaped chars + Parser::number single-pass float edge cases.
        (function () {
            var objs = [];
            for (var i = 0; i < 50; i++) {
                var o = {
                    'a"b\\c\n\t\x00': i,
                    plain: "val" + i,
                    arr: [i, i / 3, true, null, "x"],
                    f: i / 3,
                };
                Object.defineProperty(o, "hidden", { value: 999, enumerable: false });
                objs.push(o);
            }
            var s = JSON.stringify(objs);
            var back = JSON.parse(s);
            assertEq(back.length, 50, "json roundtrip len");
            for (var i = 0; i < 50; i++) {
                assertEq(back[i]['a"b\\c\n\t\x00'], i, "escaped key roundtrip");
                assertEq(back[i].hidden, undefined, "non-enumerable skipped");
                assertEq(back[i].f, i / 3, "exact float roundtrip " + i);
            }
            // Float parsing edge cases
            assertEq(JSON.parse("0"), 0);
            assertEq(JSON.parse("0.0"), 0);
            assertEq(JSON.parse("0.0005"), 0.0005);
            assertEq(JSON.parse("1.3333333333333333"), 4 / 3);
            assertEq(JSON.parse("3.3333333333333335"), 10 / 3);
            assertEq(Object.is(JSON.parse("-0"), -0), true);
            var threw1 = false;
            try { JSON.parse("0."); } catch (e) { threw1 = e instanceof SyntaxError; }
            assertEq(threw1, true, "0. must throw SyntaxError");
            var threw2 = false;
            try { JSON.parse("01"); } catch (e) { threw2 = e instanceof SyntaxError; }
            assertEq(threw2, true, "01 must throw SyntaxError");
        })();

        // 5. prop_access DenseArrayOfObjs + DynObjReg CSE shape-mutation invalidation.
        (function () {
            function P(x, y) { this.x = x; this.y = y; }
            var ps = [];
            for (var i = 0; i < 40; i++) ps.push(new P(i, i + 1));
            function runLoop(arr, rounds) {
                var s = 0;
                for (var k = 0; k < rounds; k++) {
                    for (var j = 0; j < arr.length; j++) {
                        var p = arr[j];
                        s += p.x + p.y;
                        p.x = p.y;
                    }
                }
                return s;
            }
            // Warm up Tier-2 loop
            var r1 = runLoop(ps, 200);
            assertEq(r1 > 0, true, "warmed prop_access");
            // Mutate one element to dictionary mode (delete + re-add)
            delete ps[15].x;
            ps[15].x = 100;
            var r2 = runLoop(ps, 10);
            assertEq(typeof r2, "number", "dict mutation deopt");
            // Mutate another element's property to non-writable
            Object.defineProperty(ps[20], "x", { writable: false });
            var before = ps[20].x;
            runLoop(ps, 5);
            assertEq(ps[20].x, before, "non-writable property preserved on deopt");
            // Mutate a slot from Number to String (must deopt, never overwrite Rc tag)
            ps[25].x = "hello";
            var r3 = runLoop(ps, 2);
            assertEq(typeof r3, "string", "string slot deopt");
        })();
    "##);
}

#[test]
fn jit_sprint28_final_push_fast_paths() {
    run(r##"
        // 1. ShortAscii direct pack (plen 1, 2, 3), boundary crossing into slow prefix path,
        //    and 7/8 SwissTable load factor + delete/re-insert + iteration.
        (function () {
            var m = new Map();
            var st = new Set();
            for (var r = 0; r < 3; r++) {
                for (var i = 0; i < 600; i++) {
                    m.set('k' + i, i);
                    m.set('ab' + i, i * 2);
                    m.set('xyz' + i, i * 3);
                    st.add('s' + i);
                }
                var sum = 0;
                for (var i = 0; i < 600; i++) {
                    sum += m.get('k' + i) + m.get('ab' + i) + m.get('xyz' + i);
                    if (st.has('s' + i)) sum++;
                }
                // 6 * (0..599) + 600 = 6 * 179700 + 600 = 1078800
                assertEq(sum, 1078800, "short prefix direct pack sum r=" + r);
                for (var i = 0; i < 600; i += 2) {
                    assertEq(m.delete('k' + i), true, "delete k" + i);
                    assertEq(m.delete('k' + i), false, "double delete k" + i);
                    assertEq(st.delete('s' + i), true, "delete s" + i);
                }
            }
            // Boundary crossing: plen=3 max_n=10000 -> 9999 (fast ShortAscii) & 10000 (slow >7 bytes).
            for (var i = 9995; i <= 10005; i++) {
                m.set('xyz' + i, i);
            }
            for (var i = 9995; i <= 10005; i++) {
                assertEq(m.get('xyz' + i), i, "boundary xyz" + i);
                assertEq(m.has('xyz' + i), true, "boundary has xyz" + i);
                assertEq(m.delete('xyz' + i), true, "boundary del xyz" + i);
                assertEq(m.has('xyz' + i), false, "boundary after del xyz" + i);
            }
            // Non-Latin-1 prefix must bypass ShortAscii and still match accurately.
            var u = new Map();
            for (var i = 0; i < 200; i++) u.set('\u03b1' + i, i + 1);
            var usum = 0;
            for (var i = 0; i < 200; i++) usum += u.get('\u03b1' + i);
            assertEq(usum, 20100, "non-Latin-1 prefix map");
        })();

        // 2. Tier-2 jit_str_append_prefix_u32: uniquely-owned in-place vs shared copy-on-write
        //    and mid-loop negative-number deopt.
        (function () {
            var s = '';
            for (var i = 0; i < 500; i++) {
                s += 'ab' + i;
            }
            assertEq(s.startsWith('ab0ab1ab2'), true, "tier2 str append start");
            assertEq(s.endsWith('ab498ab499'), true, "tier2 str append end");
            // Shared string alias must NOT be mutated in place!
            var base = 'init_';
            var alias = base;
            for (var i = 0; i < 300; i++) {
                base += 'p' + i;
            }
            assertEq(alias, 'init_', "shared string alias preserved");
            assertEq(base.startsWith('init_p0p1'), true, "appended string updated");
            assertEq(base.endsWith('p298p299'), true, "appended string end");
            // Mid-loop deopt when i becomes negative (PrefixU32 rejects < 0)
            var neg = '';
            for (var i = 200; i >= -2; i--) {
                neg += 'n' + i;
            }
            assertEq(neg.endsWith('n1n0n-1n-2'), true, "negative deopt in str append");
        })();

        // 3. JSON.stringify ASCII fast buffer, SSE2 8+ char runs, escapes, and ASCII -> UTF-16 fallback.
        (function () {
            var asciiObj = {
                longAscii: "abcdefghijklmnopqrstuvwxyz0123456789",
                escaped: 'a"b\\c\n\t\r\b\f\x01\x1f',
                singleChars: ['a', 'b', 'c', ''],
                nums: [0, 1, 42, 123456789, -7, 1 / 3, NaN, Infinity],
                flags: [true, false, null],
            };
            var js = JSON.stringify(asciiObj);
            var parsed = JSON.parse(js);
            assertEq(parsed.longAscii, asciiObj.longAscii, "SSE2 long ASCII roundtrip");
            assertEq(parsed.escaped, asciiObj.escaped, "ASCII escape roundtrip");
            assertEq(parsed.singleChars.join(','), 'a,b,c,', "1-char ASCII parse reuse");
            assertEq(parsed.nums[5], 1 / 3, "float roundtrip");
            assertEq(parsed.nums[6], null, "NaN -> null");
            assertEq(parsed.nums[7], null, "Infinity -> null");

            // Mid-stream ASCII -> UTF-16 widening (BMP, emoji surrogate pair, lone surrogate, non-ASCII key)
            var mixed = [
                { k: "pure_ascii_prefix_12345678" },
                { k: "ascii_then_\u00e9_\u4e2d\u6587_\uD83D\uDE00" },
                { "\u03b2key": "lone_\uD800_and_\uDC00_end" },
            ];
            var mjs = JSON.stringify(mixed);
            assertEq(mjs.indexOf('\\ud800') >= 0, true, "lone high surrogate escaped");
            assertEq(mjs.indexOf('\\udc00') >= 0, true, "lone low surrogate escaped");
            var mback = JSON.parse(mjs);
            assertEq(mback[0].k, mixed[0].k, "mixed[0] roundtrip");
            assertEq(mback[1].k, mixed[1].k, "mixed[1] unicode + emoji roundtrip");
            assertEq(mback[2]["\u03b2key"], mixed[2]["\u03b2key"], "non-ASCII key + lone surrogate roundtrip");
        })();

        // 4. Tier-2 inline arr.push(num) + cold reallocation + sparse / non-writable length bailout.
        (function () {
            function fillArr(n) {
                var a = [];
                for (var i = 0; i < n; i++) a.push(i * 2);
                return a;
            }
            // Multiple reallocations (0 -> 4 -> 8 -> ... -> 4096 -> 8192) inside Tier-2
            var arr = fillArr(5000);
            assertEq(arr.length, 5000, "tier2 push grow len");
            assertEq(arr[0], 0, "tier2 push [0]");
            assertEq(arr[4999], 9998, "tier2 push [4999]");

            // Sparse array bailout
            var sp = [];
            sp[10000] = 1;
            function pushInto(target, count) {
                for (var i = 0; i < count; i++) target.push(i);
            }
            pushInto([], 300); // warm Tier-2
            pushInto(sp, 50);
            assertEq(sp.length, 10051, "sparse array push bailout");
            assertEq(sp[10050], 49, "sparse array push tail");

            // Non-writable length must throw TypeError (bail out of Tier-2)
            var frozen = [1, 2, 3];
            Object.defineProperty(frozen, "length", { writable: false });
            var threw = false;
            try {
                pushInto(frozen, 5);
            } catch (e) {
                threw = e instanceof TypeError;
            }
            assertEq(threw, true, "non-writable length push must throw TypeError");
            assertEq(frozen.length, 3, "non-writable length unchanged");
        })();
    "##);
}

#[test]
fn jit_sprint28_cross_realm_startup_isolation() {
    // Verify cached PRELUDE and CACHED_BUILTIN_STRS preserve full realm & Runtime::new() isolation.
    let mut rt1 = slop_js::Runtime::new();
    rt1.eval("Array.prototype.sprint28Marker = 123; globalThis.x = 1;", "r1.js").unwrap();
    let realm2 = rt1.new_realm();
    let global1 = rt1.global();
    rt1.set(&global1, "r2", realm2).unwrap();
    let res = rt1
        .eval(
            r#"
            (function () {
                var ok = (typeof r2.Array.prototype.sprint28Marker === 'undefined')
                    && (r2.Array !== Array)
                    && (r2.Map !== Map)
                    && (Object.getOwnPropertyDescriptor(r2.Map.prototype, 'size').get.name === 'get size')
                    && (r2.Object.prototype.toString.call(new r2.Map()) === '[object Map]');
                return ok;
            })()
            "#,
            "cross_realm.js",
        )
        .unwrap();
    assert_eq!(rt1.to_string(&res), "true");

    // Fresh Runtime::new() must also be completely isolated from rt1.
    let mut rt2 = slop_js::Runtime::new();
    let res2 = rt2
        .eval(
            "typeof Array.prototype.sprint28Marker === 'undefined' && typeof globalThis.x === 'undefined' && Object.getOwnPropertyDescriptor(Map.prototype, 'size').get.name === 'get size'",
            "r2.js",
        )
        .unwrap();
    assert_eq!(rt2.to_string(&res2), "true");
}

#[test]
fn jit_sprint30_fast_paths() {
    run(r##"
        // 1. Tier-2 inline Set.add/delete(small_int) + in-place compact + register-only pack_short_prefix_u32.
        (function () {
            var m = new Map();
            var s = new Set();
            for (var r = 0; r < 4; r++) {
                for (var i = 0; i < 1500; i++) {
                    m.set("k" + i, i + r);
                    s.add(i);
                }
                assertEq(m.size, 1500, "map size round " + r);
                assertEq(s.size, 1500, "set size round " + r);
                var sum = 0, hits = 0;
                for (var i = 0; i < 1500; i++) {
                    sum += m.get("k" + i);
                    if (s.has(i * 2)) hits++;
                }
                assertEq(sum, 1499 * 1500 / 2 + 1500 * r, "map sum round " + r);
                assertEq(hits, 750, "set has hits round " + r);
                var delM = 0, delS = 0;
                for (var i = 0; i < 1500; i += 2) {
                    if (m.delete("k" + i)) delM++;
                    if (s.delete(i)) delS++;
                }
                assertEq(delM, 750, "map deleted even keys round " + r);
                assertEq(delS, 750, "set deleted even keys round " + r);
                // Deleting already-absent keys returns false.
                assertEq(s.delete(0), false, "set double delete 0");
                assertEq(s.delete(100), false, "set double delete 100");
                assertEq(s.size, 750, "set size after delete round " + r);
            }
            // Verify insertion order & open-cursor safety across in-place compaction.
            var s2 = new Set();
            for (var i = 0; i < 100; i++) s2.add(i);
            var it = s2.values();
            var seen = [];
            for (var step = 0; step < 10; step++) seen.push(it.next().value);
            for (var i = 10; i < 90; i++) s2.delete(i);
            var rest = [];
            for (var n = it.next(); !n.done; n = it.next()) rest.push(n.value);
            assertEq(seen.join(","), "0,1,2,3,4,5,6,7,8,9", "cursor prefix before compact");
            assertEq(rest.join(","), "90,91,92,93,94,95,96,97,98,99", "cursor suffix after compact");

            // All digit counts (1..6) and prefix lengths (1..3) for pack_short_prefix_u32.
            var m3 = new Map();
            var samples = [0, 5, 9, 10, 42, 99, 100, 507, 999, 1000, 4321, 9999, 10000, 54321, 99999, 100000, 654321, 999999];
            for (var i = 0; i < samples.length; i++) {
                var v = samples[i];
                m3.set("k" + v, v);
                if (v < 100000) m3.set("ab" + v, v + 1);
                if (v < 10000) m3.set("xyz" + v, v + 2);
            }
            for (var i = 0; i < samples.length; i++) {
                var v = samples[i];
                assertEq(m3.get("k" + v), v, "1-char prefix " + v);
                if (v < 100000) assertEq(m3.get("ab" + v), v + 1, "2-char prefix " + v);
                if (v < 10000) assertEq(m3.get("xyz" + v), v + 2, "3-char prefix " + v);
            }
        })();

        // 2. INLINE=15 strings, write_u32_utf16, and fast Array.prototype.join.
        (function () {
            var s = "";
            for (var i = 0; i < 2000; i++) s += "ab" + i;
            assertEq(s.slice(0, 12), "ab0ab1ab2ab3", "push_prefix_u32 prefix");
            assertEq(s.slice(-6), "ab1999", "push_prefix_u32 suffix");
            var parts = [];
            for (var i = 0; i < 1500; i++) parts.push("x" + i);
            var j1 = parts.join(",");
            assertEq(j1.slice(0, 11), "x0,x1,x2,x3", "join 1-char sep");
            assertEq(j1.slice(-6), ",x1499", "join 1-char sep tail");
            var j0 = parts.join("");
            assertEq(j0.slice(0, 8), "x0x1x2x3", "join empty sep");
            // Strings spanning lengths 1..=20 (crossing INLINE=15 boundary).
            var mixed = [];
            var cur = "";
            for (var i = 1; i <= 20; i++) {
                cur += String.fromCharCode(96 + i);
                mixed.push(cur);
            }
            assertEq(mixed.join("|").split("|").length, 20, "join across INLINE=15 boundary");
            assertEq(mixed[14], "abcdefghijklmno", "length 15 inline string");
            assertEq(mixed[15], "abcdefghijklmnop", "length 16 heap string");
        })();

        // 3. JSON.parse SSE2 8-u16 string scan & short key comparison.
        (function () {
            var arr = [];
            for (var i = 0; i < 200; i++) {
                arr.push({
                    id: i,
                    name: "item_long_ascii_" + i,
                    tags: ["a", "b"],
                    ok: (i % 2) === 0,
                    n: null,
                    v: i / 3,
                });
            }
            var json = JSON.stringify(arr);
            var back = JSON.parse(json);
            assertEq(back.length, 200, "json parsed length");
            assertEq(back[199].name, "item_long_ascii_199", "json SSE2 string");
            assertEq(back[198].ok, true, "json true lit");
            assertEq(back[199].ok, false, "json false lit");
            assertEq(back[199].n, null, "json null lit");
            // Control chars, escapes, and high code units at every lane offset 0..15.
            for (var pos = 0; pos < 16; pos++) {
                var pad = "a".repeat(pos);
                assertEq(JSON.parse('"' + pad + '\\n' + pad + '"'), pad + "\n" + pad, "escape at lane " + pos);
                assertEq(JSON.parse('"' + pad + '\u8000' + pad + '"'), pad + "\u8000" + pad, "high u16 at lane " + pos);
                var badThrew = false;
                try {
                    JSON.parse('"' + pad + '\u001f' + '"');
                } catch (e) {
                    badThrew = e instanceof SyntaxError;
                }
                assertEq(badThrew, true, "unescaped ctrl 0x1f rejected at lane " + pos);
            }
        })();

        // 4. RegExp cached plan + pure-case callback cache + MaybeUninit OutUnits (>128 spill).
        (function () {
            var longIn = "aB".repeat(90); // 180 chars -> overflows 128-unit OutUnits stack buffer
            var longOut = longIn.replace(/[A-Z]/g, function (c) { return "-" + c.toLowerCase(); });
            assertEq(longOut.length, 270, "OutUnits heap spillover length");
            assertEq(longOut.slice(0, 9), "a-ba-ba-b", "OutUnits heap spillover content");
            assertEq("alllower".replace(/[A-Z]/g, function (c) { return "-" + c.toLowerCase(); }), "alllower", "zero-match pure case");
        })();
    "##);

    // 5. INIT_INTERNER + FN_SHAPE cross-Runtime isolation (Symbol.for & function properties).
    let mut rt1 = slop_js::Runtime::new();
    rt1.eval("Symbol.for('sprint30.sym'); Function.prototype.s30 = 1;", "s30_1.js").unwrap();
    let mut rt2 = slop_js::Runtime::new();
    let ok = rt2
        .eval(
            "typeof Function.prototype.s30 === 'undefined' && Symbol.keyFor(Symbol('sprint30.sym')) === undefined && (function f(a, b) {}).length === 2",
            "s30_2.js",
        )
        .unwrap();
    assert_eq!(rt2.to_string(&ok), "true");
}

#[test]
fn jit_sprint32_fast_paths() {
    run(r##"
        // 1. Eisel-Lemire JSON.parse: 1..=25 significant digits, i/3, subnormals, boundaries, -0,
        //    scientific notation, exact midpoint ties — all verified bit-exact against Number(s).
        (function () {
            function checkNum(s) {
                var a = JSON.parse(s);
                var b = Number(s);
                assertEq(Object.is(a, b), true, "JSON.parse vs Number mismatch for " + s + ": got " + a + " expected " + b);
            }
            // 1..=25 significant digits (both positive and negative, with and without decimal/exponent)
            var base = "1234567890123456789012345";
            for (var len = 1; len <= 25; len++) {
                var d = base.slice(0, len);
                checkNum(d);
                checkNum("-" + d);
                if (len >= 2) {
                    checkNum(d.slice(0, 1) + "." + d.slice(1));
                    checkNum("-" + d.slice(0, 1) + "." + d.slice(1));
                    checkNum("0." + d);
                    checkNum("-0." + d);
                    checkNum(d.slice(0, 1) + "." + d.slice(1) + "e-15");
                    checkNum(d.slice(0, 1) + "." + d.slice(1) + "e+25");
                }
            }
            // i / 3 floats (the bench::json workload)
            for (var i = 1; i < 500; i++) {
                var v = i / 3;
                var s = JSON.stringify(v);
                assertEq(Object.is(JSON.parse(s), v), true, "i/3 roundtrip " + i);
                var nv = -v;
                var ns = JSON.stringify(nv);
                assertEq(Object.is(JSON.parse(ns), nv), true, "-i/3 roundtrip " + i);
            }
            // Negative zero variants
            var negZeros = ["-0", "-0.0", "-0.000000", "-0e0", "-0E+10", "-0.0e-500", "-0e999999"];
            for (var k = 0; k < negZeros.length; k++) {
                assertEq(Object.is(JSON.parse(negZeros[k]), -0), true, "negative zero " + negZeros[k]);
            }
            // Positive zero variants
            var posZeros = ["0", "0.0", "0.000", "0e0", "0e+999999", "0.000000000000000000000000000000000000"];
            for (var k = 0; k < posZeros.length; k++) {
                assertEq(Object.is(JSON.parse(posZeros[k]), 0), true, "positive zero " + posZeros[k]);
            }
            // Subnormals, min/max normals, overflow/underflow, midpoints
            var specials = [
                "5e-324",
                "-5e-324",
                "1e-323",
                "2.2250738585072009e-308",
                "2.225073858507201e-308",
                "2.2250738585072014e-308",
                "1e-308",
                "1.7976931348623157e308",
                "-1.7976931348623157e308",
                "1e309",
                "-1e309",
                "1e-325",
                "-1e-325",
                "0.00000000000000000000000000000000001",
                "9007199254740991",
                "9007199254740992",
                "9007199254740993",
                "9007199254740994",
                "9007199254740995",
                "9007199254740992.5",
                "9007199254740993.5",
                "18014398509481984.5",
                "1.00000000000000011102230246251565404236316680908203125",
                "1.00000000000000033306690738754696212708950042724609375",
                "2.22507385850720113605740979670913197593481954635164564e-308",
            ];
            for (var k = 0; k < specials.length; k++) {
                checkNum(specials[k]);
            }
            // Invalid JSON numbers must throw SyntaxError
            var bad = ["01", "-01", "00", "1.", "1e", "1e+", "1e-", "-", "+1", ".5", "-.5"];
            for (var k = 0; k < bad.length; k++) {
                var threw = false;
                try { JSON.parse(bad[k]); } catch (e) { threw = e instanceof SyntaxError; }
                assertEq(threw, true, "invalid JSON number rejected: " + bad[k]);
            }
        })();

        // 2. Map short-prefix get/set/delete with tombstone reuse, compaction (with & without cursor).
        (function () {
            var m = new Map();
            for (var r = 0; r < 5; r++) {
                for (var i = 0; i < 600; i++) m.set("k" + i, i * 3 + r);
                assertEq(m.size, 600, "map size after set round " + r);
                var sum = 0;
                for (var i = 0; i < 600; i++) sum += m.get("k" + i);
                assertEq(sum, 599 * 600 / 2 * 3 + 600 * r, "map sum round " + r);
                for (var i = 0; i < 600; i += 2) assertEq(m.delete("k" + i), true, "delete even " + i);
                assertEq(m.size, 300, "map size after delete round " + r);
                for (var i = 0; i < 600; i += 2) assertEq(m.delete("k" + i), false, "re-delete even " + i);
            }
            // Open cursor across compaction preserves order
            var m2 = new Map();
            for (var i = 0; i < 80; i++) m2.set("p" + i, i);
            var it = m2.keys();
            assertEq(it.next().value, "p0", "cursor first");
            for (var i = 1; i < 70; i++) m2.delete("p" + i);
            var rest = [];
            for (var step = it.next(); !step.done; step = it.next()) rest.push(step.value);
            assertEq(rest.length, 10, "cursor remaining count");
            assertEq(rest[0], "p70", "cursor next after compact");
            assertEq(rest[9], "p79", "cursor last after compact");
        })();

        // 3. string_concat: short-prefix append & array push + Array.prototype.join edge cases.
        (function () {
            var s1 = "", s2 = "", s3 = "", slong = "", suni = "";
            var p1 = [], p2 = [], p3 = [];
            for (var i = 0; i < 600; i++) {
                s1 += "a" + i;
                s2 += "ab" + i;
                s3 += "abc" + i;
                slong += "long_" + i;
                suni += "\u03b1" + i;
                p1.push("x" + i);
                p2.push("xy" + i);
                p3.push("xyz" + i);
            }
            assertEq(s1.startsWith("a0a1a2") && s1.endsWith("a598a599"), true, "1-char short prefix append");
            assertEq(s2.startsWith("ab0ab1") && s2.endsWith("ab598ab599"), true, "2-char short prefix append");
            assertEq(s3.startsWith("abc0abc1") && s3.endsWith("abc598abc599"), true, "3-char short prefix append");
            assertEq(slong.endsWith("long_598long_599"), true, "long prefix append");
            assertEq(suni.endsWith("\u03b1598\u03b1599"), true, "non-Latin1 prefix append");
            assertEq(p1.join(",").startsWith("x0,x1,x2") && p1.join(",").endsWith(",x598,x599"), true, "join 1-char sep");
            assertEq(p2.join("").startsWith("xy0xy1") && p2.join("").endsWith("xy598xy599"), true, "join empty sep");
            assertEq(p3.join("--").startsWith("xyz0--xyz1") && p3.join("--").endsWith("--xyz599"), true, "join multi-char sep");
            // Sparse arrays, holes, null/undefined, non-ASCII, >8-unit strings in join
            var sparse = ["a", , null, undefined, "b", "\u4e2d\u6587", "0123456789abcdef"];
            assertEq(sparse.join(","), "a,,,,b,\u4e2d\u6587,0123456789abcdef", "join mixed/sparse/non-ASCII/long");
            assertEq(sparse.join(""), "ab\u4e2d\u65870123456789abcdef", "join empty sep mixed");
        })();

        // 4. regex_short_strings: fast-path edge cases (RegExp.$1/lastMatch, astral, CharRangePlus, SingleChar, pure-case).
        (function () {
            var names = ["backgroundColor", "borderTopWidth", "marginLeft", "zIndex", "opacity", "WebkitTransform"];
            var n = 0;
            for (var r = 0; r < 400; r++) {
                var s = names[r % names.length];
                var k = s.replace(/[A-Z]/g, function (c) { return "-" + c.toLowerCase(); });
                n += k.replace(/-([a-z])/g, "$1").length;
                if (/^-?webkit/i.test(k)) n++;
                var m = k.match(/-/g);
                if (m) n += m.length;
                var caps = s.match(/[A-Z]/g);
                if (caps) n += caps.length;
                n += /x/g.flags.length;
            }
            assertEq(n > 0, true, "regex_short loop ran");
            // RegExp.$1 and RegExp.lastMatch updated accurately across 2-cap -> 1-cap transitions
            var r2 = "foo-bar-baz".replace(/-([a-z])/g, "$1");
            assertEq(r2, "foobarbaz", "LitCapRange replace $1");
            assertEq(RegExp.$1, "b", "RegExp.$1 after LitCapRange");
            assertEq(RegExp.lastMatch, "-b", "RegExp.lastMatch after LitCapRange");
            var r1 = "a-b-c".match(/-/g);
            assertEq(r1.length, 2, "SingleChar match count");
            assertEq(RegExp.$1, "", "RegExp.$1 cleared after 1-cap match");
            assertEq(RegExp.lastMatch, "-", "RegExp.lastMatch after SingleChar");
            // CharRangePlus (\d+ and [a-z]+)
            assertEq("u12@h345.com".replace(/\d+/g, "#"), "u#@h#.com", "CharRangePlus \\d+ global");
            assertEq("u12@h345.com".replace(/\d+/, "#"), "u#@h345.com", "CharRangePlus \\d+ non-global");
            assertEq("no_digits".replace(/\d+/g, "#"), "no_digits", "CharRangePlus zero match");
            assertEq("A12bc34DEF".replace(/[a-z]+/g, "_"), "A12_34DEF", "CharRangePlus [a-z]+");
            // SingleChar pure-case callback + unicode/astral preservation
            assertEq("a\uD83D\uDE00B\uD83D\uDE00C".replace(/[A-Z]/g, function (c) { return "-" + c.toLowerCase(); }), "a\uD83D\uDE00-b\uD83D\uDE00-c", "astral preserved in pure-case replace");
            assertEq("xAxAx".replace(/A/g, function (c) { return c.toLowerCase(); }), "xaxax", "SingleChar pure-case callback");
            assertEq("".replace(/[A-Z]/g, function (c) { return "-" + c.toLowerCase(); }), "", "empty string pure-case");
            assertEq("".match(/-/g), null, "empty string match");
        })();
    "##);
}

#[test]
fn jit_sprint34_fast_paths() {
    run(r##"
        // 1. MapData `prefix_slots` + Tier-2 inline x64 get/has/set-update fast paths,
        //    compaction, open cursors, mixed keys, leading zeros, and non-number value safety.
        (function () {
            var m = new Map();
            // Pre-insert a matching key via generic string path BEFORE `prefix_slots` activates
            // to verify migration from `ctrl`/`slots` into `prefix_slots` (no duplicates!).
            m.set("k5", 500);
            m.set("k00", 777);   // leading zero: must stay in buckets, never alias "k0"
            m.set("k", 888);     // no digits: must stay in buckets
            m.set("k1a", 999);   // non-digit suffix: must stay in buckets
            m.set("x0", 111);    // different prefix: must stay in buckets

            for (var r = 0; r < 4; r++) {
                for (var i = 0; i < 600; i++) {
                    m.set("k" + i, i + r * 10);
                }
                var sum = 0;
                var hits = 0;
                for (var i = 0; i < 600; i++) {
                    sum += m.get("k" + i);
                    if (m.has("k" + i)) hits++;
                }
                assertEq(hits, 600, "prefix_slots inline has all 600 r=" + r);
                assertEq(sum, 600 * 599 / 2 + 600 * r * 10, "prefix_slots inline get sum r=" + r);
                assertEq(m.get("k00"), 777, "leading zero k00 untouched");
                assertEq(m.get("k"), 888, "bare k untouched");
                assertEq(m.get("k1a"), 999, "non-digit k1a untouched");
                assertEq(m.get("x0"), 111, "other prefix x0 untouched");
                assertEq(m.size, 604, "no duplicate keys after migration r=" + r);

                // Delete even keys to trigger compaction across `prefix_slots` + buckets.
                for (var i = 0; i < 600; i += 2) {
                    assertEq(m.delete("k" + i), true, "delete even k" + i);
                    assertEq(m.has("k" + i), false, "deleted k" + i + " absent");
                }
                assertEq(m.size, 304, "size after deleting evens r=" + r);
            }

            // Open cursor across `prefix_slots` compaction preserves exact iteration order.
            var m2 = new Map();
            for (var i = 0; i < 300; i++) m2.set("p" + i, i);
            var it = m2.keys();
            for (var k = 0; k < 50; k++) assertEq(it.next().value, "p" + k);
            for (var i = 0; i < 300; i += 2) m2.delete("p" + i);
            assertEq(it.next().value, "p51", "open cursor survives prefix_slots compaction");

            // Overwriting a non-number (string/object) value in `prefix_slots` via Tier-2 `m.set('k'+i, i)`
            // must fall back cleanly (never clobbering Rc tag!) and `m.get` must deopt cleanly on non-number.
            var m3 = new Map();
            for (var i = 0; i < 200; i++) m3.set("v" + i, i);
            m3.set("v100", "str_val");
            m3.set("v101", { nested: 42 });
            assertEq(m3.get("v100"), "str_val", "string value in prefix_slots");
            assertEq(m3.get("v101").nested, 42, "object value in prefix_slots");
            for (var i = 0; i < 200; i++) m3.set("v" + i, i * 2);
            var s3 = 0;
            for (var i = 0; i < 200; i++) s3 += m3.get("v" + i);
            assertEq(s3, 200 * 199, "overwriting non-number values in prefix_slots");

            // Sparse key beyond grow window (`k20000`) migrates cleanly when dense keys grow past it.
            var m4 = new Map();
            m4.set("a0", 0);
            m4.set("a6000", 6000);
            assertEq(m4.get("a6000"), 6000, "sparse prefix key in buckets");
            for (var i = 0; i <= 6000; i++) m4.set("a" + i, i + 1);
            assertEq(m4.size, 6001, "sparse-to-dense prefix migration no duplicates");
            assertEq(m4.get("a6000"), 6001, "migrated prefix key updated");

            // Clear resets `prefix_tag` so a new prefix can take over `prefix_slots`.
            m4.clear();
            assertEq(m4.size, 0);
            for (var i = 0; i < 200; i++) m4.set("z" + i, i);
            assertEq(m4.get("z199"), 199, "new prefix after clear()");
            assertEq(m4.has("a0"), false, "old prefix gone after clear()");
        })();

        // 2. JSON.stringify specialized ASCII loop + JSON.parse pre-framed `"key":` & 1-char fast path.
        (function () {
            var arr = [];
            for (var i = 0; i < 200; i++) {
                arr.push({
                    id: i,
                    name: "item" + i,
                    tags: ["a", "b", ""],
                    ok: i % 2 === 0,
                    v: i / 3,
                });
            }
            var s = JSON.stringify(arr);
            var back = JSON.parse(s);
            assertEq(back.length, 200, "json roundtrip length");
            assertEq(back[199].id, 199);
            assertEq(back[199].name, "item199");
            assertEq(back[199].tags.join("|"), "a|b|");
            assertEq(back[199].ok, false);
            assertEq(back[199].v, 199 / 3);

            // Non-ASCII value mid-object and mid-leaf-array must rewind cleanly and widen to UTF-16.
            var uni = [
                { id: 1, name: "ascii", tags: ["a", "b"], ok: true, v: 0.5 },
                { id: 2, name: "caf\u00e9", tags: ["\u4e2d", "b"], ok: false, v: NaN },
                { id: 3, name: "ok", tags: ["x", { deep: 9 }, "y"], ok: null, v: Infinity },
            ];
            var us = JSON.stringify(uni);
            var uback = JSON.parse(us);
            assertEq(uback[1].name, "caf\u00e9", "mid-object non-ASCII widen");
            assertEq(uback[1].tags[0], "\u4e2d", "mid-leaf-array non-ASCII widen");
            assertEq(uback[1].v, null, "NaN in ASCII fast loop -> null");
            assertEq(uback[2].tags[1].deep, 9, "nested object inside leaf-array fallback");
            assertEq(uback[2].v, null, "Infinity in ASCII fast loop -> null");

            // Whitespace around keys/colons/commas and mismatched/shorter shapes in pre-framed parser.
            var spaced = '[{ "id" : 1 , "name" : "a" }, { "id" : 2 }, { "name" : "b", "id" : 3, "extra" : true }]';
            var sp = JSON.parse(spaced);
            assertEq(sp[0].id, 1);
            assertEq(sp[0].name, "a");
            assertEq(sp[1].id, 2);
            assertEq(sp[1].name, undefined);
            assertEq(sp[2].id, 3);
            assertEq(sp[2].extra, true);
        })();

        // 3. DenseArray `a[i] = a[i] * 2` tag CSE + DenseArrayOfObjs shape-implied `vals_len` guard.
        (function () {
            var a = [];
            for (var i = 0; i < 1000; i++) a.push(i);
            for (var r = 0; r < 5; r++) {
                for (var i = 0; i < a.length; i++) a[i] = a[i] * 2;
            }
            assertEq(a[0], 0);
            assertEq(a[1], 32);
            assertEq(a[999], 999 * 32);

            // Mid-loop non-number element triggers clean deopt on `a[i] = a[i] * 2`.
            a[500] = "10";
            for (var i = 0; i < a.length; i++) a[i] = a[i] * 2;
            assertEq(a[500], 20, "deopt on string element in DenseArray CSE");
            assertEq(a[999], 999 * 64);

            // DenseArrayOfObjs with shape mutation mid-array.
            function Pt(x, y) { this.x = x; this.y = y; }
            var pts = [];
            for (var i = 0; i < 100; i++) pts.push(new Pt(i, i + 1));
            var acc = 0;
            for (var k = 0; k < 200; k++) {
                for (var j = 0; j < pts.length; j++) {
                    var p = pts[j];
                    acc += p.x + p.y;
                    p.x = p.y;
                }
            }
            assertEq(acc, 2019900, "DenseArrayOfObjs shape-implied vals_len sum");
        })();
    "##);
}

#[test]
fn jit_sprint36_fast_paths() {
    run(r##"
        // 1. Shape::all_writable_data in Tier-2 DenseArrayOfObjs & ShapedObj + deopt on
        //    non-writable, frozen, and accessor transitions.
        (function () {
            function Pt(x, y) { this.x = x; this.y = y; }
            var pts = [];
            for (var i = 0; i < 100; i++) pts.push(new Pt(i, i + 1));

            function stepAll(arr, iters) {
                var s = 0;
                for (var k = 0; k < iters; k++) {
                    for (var j = 0; j < arr.length; j++) {
                        var p = arr[j];
                        s += p.x + p.y;
                        p.x = p.y;
                    }
                }
                return s;
            }
            // Warm up Tier-2 DenseArrayOfObjs with all_writable_data == true.
            var s0 = stepAll(pts, 200);
            assertEq(s0, 2019900, "DenseArrayOfObjs all_writable_data sum");

            // Make one element's `x` non-writable: must transition shape and deopt!
            pts[50] = new Pt(10, 99);
            Object.defineProperty(pts[50], "x", { writable: false });
            stepAll(pts, 5);
            assertEq(pts[50].x, 10, "non-writable property must not be overwritten by Tier-2");

            // Strict-mode write to non-writable property must throw TypeError.
            var threw = false;
            try {
                (function () {
                    "use strict";
                    for (var j = 0; j < pts.length; j++) {
                        var p = pts[j];
                        p.x = p.y;
                    }
                })();
            } catch (e) {
                threw = e instanceof TypeError;
            }
            assertEq(threw, true, "strict write to non-writable transitions shape and throws");

            // Freeze an element: must transition shape and keep value unchanged.
            pts[50] = new Pt(50, 51);
            pts[60] = new Pt(7, 88);
            Object.freeze(pts[60]);
            stepAll(pts, 5);
            assertEq(pts[60].x, 7, "frozen object must not be mutated by Tier-2");

            // Replace data slot with getter/setter accessor: must invoke both!
            pts[60] = new Pt(60, 61);
            var gets = 0, sets = 0, backing = 5;
            pts[70] = new Pt(1, 2);
            Object.defineProperty(pts[70], "x", {
                get: function () { gets++; return backing; },
                set: function (v) { sets++; backing = v + 100; },
                enumerable: true,
                configurable: true,
            });
            stepAll(pts, 3);
            assertEq(gets, 3, "accessor getter invoked after shape transition");
            assertEq(sets, 3, "accessor setter invoked after shape transition");
            assertEq(backing, 102, "accessor setter updated backing");

            // Hoisted ShapedObj with all_writable_data -> transition to non-writable / accessor.
            var box = { a: 1, b: 2 };
            function bump(o, n) {
                var sum = 0;
                for (var i = 0; i < n; i++) {
                    sum += o.a + o.b;
                    o.a = o.b;
                }
                return sum;
            }
            assertEq(bump(box, 1000), 3999, "ShapedObj all_writable_data fast path");
            box.a = 10;
            Object.defineProperty(box, "a", { writable: false });
            assertEq(bump(box, 100), 1200, "ShapedObj deopt on non-writable");
            assertEq(box.a, 10, "ShapedObj non-writable preserved");

            // JSON.stringify must still invoke getters on shaped objects whose shape became non-plain.
            var j1 = { a: 1, b: 2 };
            var j2 = { a: 1, b: 2 };
            Object.defineProperty(j2, "a", {
                get: function () { return 42; },
                enumerable: true,
                configurable: true,
            });
            assertEq(JSON.stringify([j1, j2]), '[{"a":1,"b":2},{"a":42,"b":2}]', "JSON.stringify respects non-plain shape");
        })();

        // 2. STR_BUF_HOT (16..64-unit Flat::Buf recycling), shared-string immutability,
        //    non-ASCII/surrogates, and string_concat / parts.push fast paths.
        (function () {
            var names = ["backgroundColor", "borderTopWidth", "marginLeft", "zIndex", "opacity", "WebkitTransform"];
            var n = 0;
            var saved = null;
            for (var r = 0; r < 600; r++) {
                var s = names[r % names.length];
                var k = s.replace(/[A-Z]/g, function (c) { return "-" + c.toLowerCase(); });
                if (r === 0) saved = k;
                n += k.replace(/-([a-z])/g, "$1").length;
                if (/^-?webkit/i.test(k)) n++;
                var m = k.match(/-/g);
                if (m) n += m.length;
                n += /x/g.flags.length;
            }
            assertEq(saved, "background-color", "saved 16-char Flat::Buf string stays immutable across recycling");
            assertEq(n, 8100, "regex_short_strings fast path sum");

            // Surrogate pairs & non-ASCII in 16..64-unit strings.
            var emoji = "\uD83D\uDE00".repeat(10); // 20 UTF-16 code units
            var copy = emoji.slice(0);
            var grown = emoji + "!";
            assertEq(copy.length, 20);
            assertEq(grown.length, 21);
            assertEq(copy.charCodeAt(0), 0xD83D);
            assertEq(copy.charCodeAt(1), 0xDE00);

            // In-place s += 'ab' + i and parts.push('x' + i).
            var acc = "";
            for (var i = 0; i < 2000; i++) acc += "ab" + i;
            assertEq(acc.length, 10890, "s += 'ab' + i length");
            var parts = [];
            for (var i = 0; i < 2000; i++) parts.push("x" + i);
            assertEq(parts.join(",").length, 10889, "parts.push + join length");
        })();

        // 3. RegExp.prototype.exec stack-captures fast path & RegExp.$1/$2.
        (function () {
            var re = /(\w+)@(\w+)\.com/g;
            var text = "";
            for (var i = 0; i < 50; i++) text += "user" + i + "@host" + i + ".com, ";
            var total = 0, count = 0;
            for (var r = 0; r < 10; r++) {
                re.lastIndex = 0;
                var m;
                while ((m = re.exec(text)) !== null) {
                    total += m[1].length + m[2].length;
                    count++;
                }
            }
            assertEq(count, 500, "re.exec match count");
            assertEq(total, 5800, "re.exec capture lengths");
            assertEq(RegExp.$1, "user49", "RegExp.$1 after stack-captures exec");
            assertEq(RegExp.$2, "host49", "RegExp.$2 after stack-captures exec");

            // Sticky and non-global exec.
            var sy = /abc(\d+)/y;
            sy.lastIndex = 3;
            var sm = sy.exec("xxxabc123yyy");
            assertEq(sm[1], "123", "sticky exec match");
            assertEq(sy.lastIndex, 9, "sticky exec updated lastIndex");
            assertEq(sy.exec("xxxabc123yyy"), null, "sticky exec miss");
            assertEq(sy.lastIndex, 0, "sticky exec reset lastIndex on miss");
        })();
    "##);
}

#[test]
fn jit_sprint38_fast_paths() {
    run(r##"
        function assertEq(a, b, msg) {
            if (a !== b) throw new Error((msg || "assertEq") + ": expected " + b + ", got " + a);
        }

        // 1. Inline Tier-2 Map.delete(prefix+u32) & Set.has/delete(prefix+u32):
        //    covers numeric inline hit, absent-slot inline miss, compaction fallback,
        //    String/Object value fallback (GC/Drop safety), and re-insertion.
        (function () {
            var m = new Map();
            var s = new Set();
            for (var r = 0; r < 3; r++) {
                for (var i = 0; i < 4000; i++) {
                    m.set("k" + i, i);
                    s.add("p" + i);
                }
                assertEq(m.size, 4000, "map size after set");
                assertEq(s.size, 4000, "set size after add");
                var delM = 0, delS = 0, hasS = 0;
                for (var i = 0; i < 4000; i += 2) {
                    if (m.delete("k" + i)) delM++;
                    if (s.has("p" + i)) hasS++;
                    if (s.delete("p" + i)) delS++;
                }
                assertEq(delM, 2000, "map inline prefix delete count");
                assertEq(hasS, 2000, "set inline prefix has count");
                assertEq(delS, 2000, "set inline prefix delete count");
                // Deleting absent slots must hit the inline slot==0 fast path and return false.
                var delAgainM = 0, delAgainS = 0;
                for (var i = 0; i < 4000; i += 2) {
                    if (m.delete("k" + i)) delAgainM++;
                    if (s.delete("p" + i)) delAgainS++;
                }
                assertEq(delAgainM, 0, "map repeat delete returns false");
                assertEq(delAgainS, 0, "set repeat delete returns false");
                assertEq(m.size, 2000, "map size after even delete");
                assertEq(s.size, 2000, "set size after even delete");
            }
            // Non-numeric values (String, Object) must bail out of inline delete to preserve Drop/GC.
            m.set("k1", "owned-string-value-0123456789");
            m.set("k3", { nested: [1, 2, 3] });
            var dropped = 0;
            for (var i = 1; i <= 5; i += 2) {
                if (m.delete("k" + i)) dropped++;
            }
            assertEq(dropped, 3, "map delete fallback for String/Object values");
            assertEq(m.has("k1"), false, "k1 deleted");
            assertEq(m.has("k3"), false, "k3 deleted");
            assertEq(m.size, 1997, "map size after mixed-value deletes");
        })();

        // 2. Large array & string buffer recycling across repeated loops + edge cases
        //    (sparse arrays, frozen arrays, non-writable length, saved string immutability).
        (function () {
            var savedAcc = null;
            for (var r = 0; r < 4; r++) {
                var acc = "";
                for (var i = 0; i < 2500; i++) acc += "ab" + i;
                assertEq(acc.length, 13890, "s += 'ab' + i length");
                if (r === 0) savedAcc = acc;

                var parts = [];
                for (var i = 0; i < 2500; i++) parts.push("x" + i);
                assertEq(parts.join(",").length, 13889, "parts.push + join length");

                var nums = [];
                for (var i = 0; i < 2500; i++) nums.push(i);
                var sum = 0;
                for (var i = 0; i < nums.length; i++) sum += nums[i];
                assertEq(sum, 3123750, "dense numeric push+sum");
            }
            assertEq(savedAcc.length, 13890, "saved large string stays immutable");
            assertEq(savedAcc.slice(0, 12), "ab0ab1ab2ab3", "saved large string prefix intact");

            // Sparse array and frozen array must deopt cleanly on push.
            var sparse = [];
            sparse[100] = 7;
            for (var i = 0; i < 200; i++) sparse.push(i);
            assertEq(sparse.length, 301, "sparse array push length");
            assertEq(sparse[100], 7, "sparse element preserved");

            var frozen = [1, 2, 3];
            Object.freeze(frozen);
            var threw = false;
            try {
                for (var i = 0; i < 10; i++) frozen.push(i);
            } catch (e) {
                threw = e instanceof TypeError;
            }
            assertEq(threw, true, "frozen array push throws TypeError");
            assertEq(frozen.length, 3, "frozen array length unchanged");
        })();

        // 3. JSON.stringify (JSON_SER_BUF, short-string quote_ascii_try, escapes, non-ASCII,
        //    getters) & JSON.parse (Box<CachedParseShape>, heterogeneous arrays, whitespace).
        (function () {
            var arr = [];
            for (var i = 0; i < 400; i++) {
                arr.push({ id: i, name: "item" + i, tags: ["a", "b"], ok: i % 2 === 0, v: i / 3 });
            }
            for (var r = 0; r < 3; r++) {
                var s = JSON.stringify(arr);
                var back = JSON.parse(s);
                assertEq(back.length, 400, "JSON roundtrip length");
                assertEq(back[399].name, "item399", "JSON roundtrip name");
                assertEq(back[399].tags[1], "b", "JSON roundtrip nested array");
                assertEq(back[398].ok, true, "JSON roundtrip bool true");
                assertEq(back[399].ok, false, "JSON roundtrip bool false");
            }
            // Short strings with escapes, control chars, and non-ASCII.
            var special = { a: 'x"y', b: "p\\q", c: "a\nb\tc", d: "\u0001", e: "caf\u00e9", f: "\uD83D\uDE00" };
            var spJson = JSON.stringify(special);
            var spBack = JSON.parse(spJson);
            assertEq(spBack.a, 'x"y', "JSON quote escape");
            assertEq(spBack.b, "p\\q", "JSON backslash escape");
            assertEq(spBack.c, "a\nb\tc", "JSON newline/tab escape");
            assertEq(spBack.d, "\u0001", "JSON control escape");
            assertEq(spBack.e, "caf\u00e9", "JSON Latin-1 non-ASCII");
            assertEq(spBack.f, "\uD83D\uDE00", "JSON surrogate pair");

            // Heterogeneous array + pretty-printed whitespace.
            var het = JSON.parse('[\n  { "a": 1, "b": 2 },\n  { "b": 3, "c": 4 },\n  { "a": 5 }\n]');
            assertEq(het.length, 3, "heterogeneous JSON array length");
            assertEq(het[0].b, 2);
            assertEq(het[1].c, 4);
            assertEq(het[2].a, 5);
            assertEq(het[2].b, undefined);

            // Getter on object must be invoked by JSON.stringify.
            var gObj = { x: 1 };
            Object.defineProperty(gObj, "y", { get: function () { return 77; }, enumerable: true });
            assertEq(JSON.stringify(gObj), '{"x":1,"y":77}', "JSON.stringify invokes getter");
        })();

        // 4. Regex literal epoch caches & prototype invalidation.
        (function () {
            var names = ["backgroundColor", "borderTopWidth", "marginLeft", "zIndex", "opacity", "WebkitTransform"];
            var n = 0;
            for (var r = 0; r < 300; r++) {
                var s = names[r % names.length];
                var k = s.replace(/[A-Z]/g, function (c) { return "-" + c.toLowerCase(); });
                n += k.replace(/-([a-z])/g, "$1").length;
                if (/^-?webkit/i.test(k)) n++;
                var m = k.match(/-/g);
                if (m) n += m.length;
                n += /x/g.flags.length;
            }
            assertEq(n, 4050, "regex_short_strings epoch-cached fast paths");

            // Override String.prototype.toLowerCase -> must invalidate string_case_ok_epoch!
            var origLower = String.prototype.toLowerCase;
            try {
                String.prototype.toLowerCase = function () { return "Z"; };
                var out = "aB".replace(/[A-Z]/g, function (c) { return "-" + c.toLowerCase(); });
                assertEq(out, "a-Z", "overridden toLowerCase must be observed");
            } finally {
                String.prototype.toLowerCase = origLower;
            }
            var restored = "aB".replace(/[A-Z]/g, function (c) { return "-" + c.toLowerCase(); });
            assertEq(restored, "a-b", "restored toLowerCase works again");
        })();
    "##);
}

#[test]
fn jit_sprint40_fast_paths() {
    // 1. Multiple Runtime::new() startups: CoW Interner, slab-allocated native functions,
    //    pre-initialized Dict globals/prototypes, property descriptors, and cross-runtime isolation.
    {
        let mut rt1 = slop_js::Runtime::new();
        let mut rt2 = slop_js::Runtime::new();
        let check_src = r##"
            (function () {
                var names = Object.getOwnPropertyNames(globalThis);
                if (names.indexOf("Array") < 0 || names.indexOf("DataView") < 0 || names.indexOf("DisposableStack") < 0) {
                    throw new Error("missing expected global names");
                }
                var d = Object.getOwnPropertyDescriptor(globalThis, "DataView");
                if (!d || d.writable !== true || d.enumerable !== false || d.configurable !== true || typeof d.value !== "function") {
                    throw new Error("bad DataView descriptor");
                }
                var md = Object.getOwnPropertyDescriptor(Math, "floor");
                if (!md || md.writable !== true || md.enumerable !== false || md.configurable !== true || md.value.length !== 1 || md.value.name !== "floor") {
                    throw new Error("bad Math.floor descriptor");
                }
                var apd = Object.getOwnPropertyDescriptor(Array.prototype, "push");
                if (!apd || apd.value.name !== "push" || apd.value.length !== 1) {
                    throw new Error("bad Array.prototype.push descriptor");
                }
                return names.length + ":" + String.fromCharCode(65) + ":" + (42).toString();
            })()
        "##;
        let v1 = rt1.eval(check_src, "s40_rt1.js").unwrap();
        let v2 = rt2.eval(check_src, "s40_rt2.js").unwrap();
        assert_eq!(rt1.to_string(&v1), rt2.to_string(&v2));
        // Mutating rt1 globals/prototypes/interner must not leak into rt2 or a fresh rt3.
        rt1.eval("globalThis.sprint40UniqueAtom = 123; Array.prototype.push = function() { return -1; };", "s40_mut.js").unwrap();
        let mut rt3 = slop_js::Runtime::new();
        let v3 = rt3.eval("typeof globalThis.sprint40UniqueAtom + ':' + [1,2].push(3)", "s40_rt3.js").unwrap();
        assert_eq!(rt3.to_string(&v3), "undefined:3");
    }

    run(r##"
        // 2. Cached (gpr_ptr, gpr_len) DenseArrayPush: growth, .length reads, GC stress, and deopt.
        (function () {
            var total = 0;
            for (var r = 0; r < 6; r++) {
                var a = [];
                for (var i = 0; i < 4000; i++) {
                    a.push(i);
                    if (i === 3999) total += a.length;
                }
                assertEq(a.length, 4000, "cached push length");
                var sum = 0;
                for (var i = 0; i < a.length; i++) sum += a[i];
                for (var i = 0; i < a.length; i++) a[i] = a[i] * 2;
                assertEq(sum, 4000 * 3999 / 2, "dense array sum after cached push");
                assertEq(a[3999], 7998, "dense array doubled element");
            }
            assertEq(total, 24000, "in-loop a.length matches cached gpr_len");

            // Deopt mid-loop when pushing onto a frozen array or after patching Array.prototype.push.
            var origPush = Array.prototype.push;
            try {
                function pushN(arr, n) {
                    for (var i = 0; i < n; i++) arr.push(i);
                    return arr.length;
                }
                var warm = [];
                assertEq(pushN(warm, 500), 500, "warm cached push");
                var calls = 0;
                Array.prototype.push = function (v) { calls++; return origPush.call(this, v + 10); };
                var patched = [];
                assertEq(pushN(patched, 20), 20, "patched push deopts cleanly");
                assertEq(calls, 20, "patched push invoked 20 times");
                assertEq(patched[0], 10, "patched push value observed");
            } finally {
                Array.prototype.push = origPush;
            }
        })();

        // 3. Multi-slot STR_LARGE_VEC + string_concat + JSON 1-char ASCII quoting.
        (function () {
            var n = 0;
            for (var r = 0; r < 4; r++) {
                var s = "";
                for (var i = 0; i < 4000; i++) s += "ab" + i;
                n += s.length;
                var parts = [];
                for (var i = 0; i < 2000; i++) parts.push("x" + i);
                var joined = parts.join(",");
                n += joined.length;
                assertEq(joined.startsWith("x0,x1,x2"), true, "joined prefix");
                assertEq(joined.endsWith("x1998,x1999"), true, "joined suffix");
            }
            assertEq(n > 0, true, "string_concat total length");

            var objs = [];
            for (var i = 0; i < 100; i++) {
                objs.push({ id: i, tags: ["a", "b", '"', "\\", "\n", "\u00e9"], v: i / 3 });
            }
            var js = JSON.stringify(objs);
            var parsed = JSON.parse(js);
            assertEq(parsed.length, 100);
            assertEq(parsed[7].tags[0], "a");
            assertEq(parsed[7].tags[2], '"');
            assertEq(parsed[7].tags[3], "\\");
            assertEq(parsed[7].tags[4], "\n");
            assertEq(parsed[7].tags[5], "\u00e9");
            assertEq(parsed[7].v, 7 / 3);
        })();

        // 4. Zero-alloc /lit/.flags.length and s.replace(/lit/, const_str).length fusion + side effects + invalidation.
        (function () {
            var acc = 0;
            for (var i = 0; i < 500; i++) {
                acc += "background-color".replace(/-([a-z])/g, "$1").length;
                acc += "a123b45c6".replace(/\d+/g, "#").length;
                acc += "a-b-c".replace(/-/g, "--").length;
                acc += "aBcDe".replace(/[A-Z]/g, "xy").length;
                acc += /x/gi.flags.length;
            }
            assertEq(acc, 500 * (15 + 6 + 7 + 7 + 2), "fused .replace(...).length and .flags.length");

            // RegExp.$1 and RegExp.lastMatch must still be updated by zero-alloc length fast paths!
            assertEq("foo-bar-baz".replace(/-([a-z])/g, "$1").length, 9);
            assertEq(RegExp.$1, "b", "RegExp.$1 updated by LitCapRange len fast path");
            assertEq(RegExp.lastMatch, "-b", "RegExp.lastMatch updated by LitCapRange len fast path");
            assertEq("x12y345z".replace(/\d+/g, "#").length, 5);
            assertEq(RegExp.lastMatch, "345", "RegExp.lastMatch updated by CharRangePlus len fast path");

            // Non-global replace().length must only replace the first match.
            assertEq("a-b-c".replace(/-([a-z])/, "$1").length, 4);
            assertEq(RegExp.$1, "b");
            assertEq("12-345".replace(/\d+/, "#").length, 5);
            assertEq(RegExp.lastMatch, "12");

            // Monkey-patching RegExp.prototype.flags must invalidate /lit/.flags.length fusion!
            var origFlagsDesc = Object.getOwnPropertyDescriptor(RegExp.prototype, "flags");
            try {
                Object.defineProperty(RegExp.prototype, "flags", {
                    get: function () { return "custom!"; },
                    configurable: true,
                });
                var fl = 0;
                for (var i = 0; i < 50; i++) fl = /x/g.flags.length;
                assertEq(fl, 7, "overridden RegExp.prototype.flags must be observed");
            } finally {
                Object.defineProperty(RegExp.prototype, "flags", origFlagsDesc);
            }
            assertEq(/x/gim.flags.length, 3, "restored .flags.length works again");
        })();
    "##);
}

#[test]
fn jit_sprint42_fast_paths() {
    run(r##"
        // 1. Inline Tier-2A x64 `s += short_prefix + u32` across 1/2/3-byte prefixes and 1..6 digit boundaries.
        (function () {
            function build(init, start, end) {
                var s = init;
                for (var i = start; i < end; i++) {
                    s += "ab" + i;
                }
                return s;
            }
            // Shared string initial value must not be mutated!
            var shared = "HEAD:";
            var out1 = build(shared, 0, 12005);
            assertEq(shared, "HEAD:", "shared initial string must remain immutable");
            assertEq(out1.startsWith("HEAD:ab0ab1ab2ab3ab4ab5ab6ab7ab8ab9ab10ab11"), true, "1-2 digit boundary");
            assertEq(out1.indexOf("ab99ab100ab101") > 0, true, "2-3 digit boundary");
            assertEq(out1.indexOf("ab999ab1000ab1001") > 0, true, "3-4 digit boundary");
            assertEq(out1.indexOf("ab9999ab10000ab10001") > 0, true, "4-5 digit boundary");
            assertEq(out1.endsWith("ab12003ab12004"), true, "5-digit tail");

            // >= 100_000 slow-path boundary + 1-byte & 3-byte prefixes
            var s1 = "";
            for (var i = 99997; i < 100005; i++) s1 += "x" + i;
            assertEq(s1, "x99997x99998x99999x100000x100001x100002x100003x100004");

            var s3 = "";
            for (var i = 0; i < 105; i++) s3 += "abc" + i;
            assertEq(s3.startsWith("abc0abc1abc2abc3abc4abc5abc6abc7abc8abc9abc10"), true);
            assertEq(s3.endsWith("abc99abc100abc104".slice(0, 11)) || s3.endsWith("abc103abc104"), true);

            // Non-string initial value must bail out cleanly in pre-header.
            var numInit = build(0, 0, 5);
            assertEq(numInit, "0ab0ab1ab2ab3ab4");
        })();

        // 2. MapKey::PrefixU32 + inline Tier-2A x64 Map.set fresh-insert / update / delete / compact / iterate.
        (function () {
            var m = new Map(), s = new Set(), n = 0;
            for (var r = 0; r < 3; r++) {
                for (var i = 0; i < 4000; i++) { m.set("k" + i, i + r); s.add(i); }
                for (var i = 0; i < 4000; i++) { n += m.get("k" + i); if (s.has(i * 2)) n++; }
                for (var i = 0; i < 4000; i += 2) { m.delete("k" + i); s.delete(i); }
            }
            assertEq(m.size, 2000, "Map size after 3 rounds of insert/delete");
            assertEq(s.size, 2000, "Set size after 3 rounds of insert/delete");
            assertEq(m.get("k1"), 3, "surviving odd key value");
            assertEq(m.has("k0"), false, "deleted even key absent");
            assertEq(m.has("k" + "3999"), true, "dynamic string lookup matches PrefixU32 key");
            // Verify insertion order + materialization via Map.prototype.keys()
            var keys = Array.from(m.keys());
            assertEq(keys.length, 2000);
            assertEq(keys[0], "k1", "first surviving key");
            assertEq(keys[1999], "k3999", "last surviving key");
            // Re-insert even keys via inline fresh insert and verify order (odd first, then even)
            for (var i = 0; i < 10; i += 2) m.set("k" + i, i * 10);
            assertEq(m.get("k0"), 0);
            assertEq(m.get("k8"), 80);
            var tailKeys = Array.from(m.keys()).slice(-5);
            assertEq(tailKeys.join(","), "k0,k2,k4,k6,k8", "re-inserted keys appended in insertion order");
        })();

        // 3. JSON.stringify outer-array leaf-object fast path + float formatting cache + edge cases.
        (function () {
            var arr = [];
            for (var i = 0; i < 300; i++) {
                arr.push({ id: i, name: "item" + i, tags: ["a", "b"], ok: i % 2 === 0, v: i / 3 });
            }
            var s1 = JSON.stringify(arr);
            var s2 = JSON.stringify(arr);
            assertEq(s1, s2, "cached float formatting must be bit-for-bit identical");
            var back = JSON.parse(s1);
            assertEq(back.length, 300);
            assertEq(back[17].id, 17);
            assertEq(back[17].name, "item17");
            assertEq(back[17].tags.join(","), "a,b");
            assertEq(back[17].ok, false);
            assertEq(back[17].v, 17 / 3);

            // Edge floats: -0, negative, tiny/large exponents, NaN/Infinity
            assertEq(JSON.stringify([-0, -1 / 3, 1e-7, -1e-7, 1e21, -1.7976931348623157e308, NaN, Infinity]),
                "[0,-0.3333333333333333,1e-7,-1e-7,1e+21,-1.7976931348623157e+308,null,null]");

            // Circular child array inside leaf shaped object must throw TypeError!
            var cyc = [];
            cyc.push({ a: 1, b: cyc });
            var threw = false;
            try { JSON.stringify(cyc); } catch (e) { threw = (e instanceof TypeError); }
            assertEq(threw, true, "circular reference in outer-array leaf object must throw TypeError");

            // Non-ASCII string and getter fallback inside array of shaped objects
            var mixed = [
                { a: 1, b: "ok" },
                { a: 2, b: "caf\u00e9" },
                { a: 3, get b() { return "dyn"; } },
            ];
            assertEq(JSON.stringify(mixed), '[{"a":1,"b":"ok"},{"a":2,"b":"caf\u00e9"},{"a":3,"b":"dyn"}]');
        })();

        // 4. DenseArrayOfObjs pre-verified loop + heterogeneous fallback + DenseArrayPush pop_next.
        (function () {
            function P(x, y) { this.x = x; this.y = y; }
            function sumPts(ps, iters) {
                var s = 0;
                for (var k = 0; k < iters; k++) {
                    for (var j = 0; j < ps.length; j++) {
                        var p = ps[j];
                        s += p.x + p.y;
                        p.x = p.y;
                    }
                }
                return s;
            }
            var ps = [];
            for (var i = 0; i < 100; i++) ps.push(new P(i, i + 1));
            assertEq(sumPts(ps, 50), 504900, "pre-verified DenseArrayOfObjs sum");
            // Mutate one element to a string property -> pre-header verifier must bail out cleanly!
            ps[50].x = "50";
            assertEq(typeof sumPts(ps, 2), "string", "heterogeneous DenseArrayOfObjs bails out cleanly");

            // DenseArrayPush pop_next (discarded return) AND used return value
            var a = [];
            for (var i = 0; i < 3000; i++) a.push(i);
            assertEq(a.length, 3000);
            assertEq(a[0] + a[2999], 2999);
            var lastLen = 0;
            for (var i = 0; i < 100; i++) lastLen = a.push(i);
            assertEq(lastLen, 3100, "used a.push() return value still materialized");
        })();
    "##);
}

#[test]
fn jit_sprint46_fast_paths() {
    run(r##"
        // 1. Nested Tier-2 loops with DenseArrayOfObjs + maybe_undef inner counter + safepoints.
        (function () {
            function P(x, y) { this.x = x; this.y = y; }
            function nestedSum(ps, iters) {
                var s = 0;
                var j;
                for (var k = 0; k < iters; k++) {
                    for (j = 0; j < 100; j++) {
                        var p = ps[j];
                        s += p.x + p.y;
                        p.x = p.y;
                    }
                }
                return [s, typeof j];
            }
            var ps = [];
            for (var i = 0; i < 100; i++) ps.push(new P(i, i + 1));
            // 0-iteration outer loop must preserve `j === undefined`!
            var r0 = nestedSum(ps, 0);
            assertEq(r0[0], 0, "0-iter nested outer loop sum");
            assertEq(r0[1], "undefined", "0-iter nested outer loop preserves undefined inner counter");
            // 60 * 100 = 6000 > OPT_TICK_BATCH (4096) exercises inner-loop safepoint!
            var r60 = nestedSum(ps, 60);
            assertEq(r60[0], 605900, "60-iter nested DenseArrayOfObjs sum");
            assertEq(r60[1], "number", "inner counter boxed after nested loop");
            // Mutate element to string -> pre-header verifier bails out cleanly.
            ps[42].x = "42";
            var rMut = nestedSum(ps, 2);
            assertEq(typeof rMut[0], "string", "mutated nested DenseArrayOfObjs bails out cleanly");
        })();

        // 2. Map/Set Safe48 inline paths (`s.has(i * 2)`), `i += 2` Counter promotion, & nested map_set.
        (function () {
            var m = new Map(), s = new Set(), n = 0;
            for (var r = 0; r < 3; r++) {
                for (var i = 0; i < 200; i++) { m.set("k" + i, i); s.add(i); }
                for (var i = 0; i < 200; i++) { n += m.get("k" + i); if (s.has(i * 2)) n++; }
                for (var i = 0; i < 200; i += 2) { m.delete("k" + i); s.delete(i); }
            }
            assertEq(n + m.size + s.size, 60200, "nested map_set with i += 2 and s.has(i * 2)");

            // Safe48 negative and >= INT_BITS_MAX edge cases on Set.has / Set.add / Map.has!
            var sEdge = new Set();
            sEdge.add(-4);
            sEdge.add(2000000);
            var mEdge = new Map();
            mEdge.set(-4, 1);
            mEdge.set(2000000, 1);
            var hits = 0;
            for (var i = -5; i <= 5; i++) {
                if (sEdge.has(i * 2)) hits++;
                if (mEdge.has(i * 2)) hits++;
            }
            for (var i = 999998; i <= 1000002; i++) {
                if (sEdge.has(i * 2)) hits++;
                if (mEdge.has(i * 2)) hits++;
            }
            assertEq(hits, 4, "Safe48 negative and >= INT_BITS_MAX keys fall back cleanly");

            // `i += 2` Counter crossing 2^30 boundary must bail out safely without i32 overflow.
            var c = 0;
            var idx = 1073741804;
            for (; idx < 1073741844; idx += 2) c++;
            assertEq(c, 20, "i += 2 crossing 2^30 count");
            assertEq(idx, 1073741844, "i += 2 crossing 2^30 final value");
        })();

        // 3. GPR-pinned StrAppendCursor (`s += short_prefix + u32`) with growth, safepoints, & >=100k.
        (function () {
            var s = "";
            for (var i = 0; i < 12000; i++) { s += "ab" + i; }
            assertEq(s.length, 72890, "GPR-pinned StrAppendCursor length across growth & safepoints");
            assertEq(s.slice(0, 9), "ab0ab1ab2");
            assertEq(s.slice(-7), "ab11999");

            var sBig = "pre:";
            for (var i = 99998; i < 100003; i++) { sBig += "x" + i; }
            assertEq(sBig, "pre:x99998x99999x100000x100001x100002", "StrAppendCursor >= 100k fallback");
        })();

        // 4. DenseArray GetElem/SetElem CSE across fused `ArithTI` (`a[i] = a[i] * 2`) + deopt.
        (function () {
            var a = [];
            for (var i = 0; i < 1000; i++) a.push(i);
            for (var i = 0; i < a.length; i++) a[i] = a[i] * 2;
            assertEq(a[0], 0);
            assertEq(a[500], 1000);
            assertEq(a[999], 1998);
            a[500] = "5";
            for (var i = 0; i < a.length; i++) a[i] = a[i] * 2;
            assertEq(a[500], 10, "non-number element in a[i] = a[i] * 2 deopts cleanly");
            assertEq(a[999], 3996);
        })();

        // 5. JSON.parse / JSON.stringify fast-path edge cases (8/16-char ASCII, leading-zero fracs, escapes).
        (function () {
            var obj = {
                a: "item1000",
                b: "0123456789abcdef",
                c: "item100\"\\",
                d: 0.0005,
                e: 666.3333333333334,
                f: -0.00125,
                g: 0.0,
                h: 1e-5,
            };
            var s = JSON.stringify(obj);
            var back = JSON.parse(s);
            assertEq(back.a, "item1000");
            assertEq(back.b, "0123456789abcdef");
            assertEq(back.c, "item100\"\\");
            assertEq(back.d, 0.0005);
            assertEq(back.e, 666.3333333333334);
            assertEq(back.f, -0.00125);
            assertEq(back.g, 0.0);
            assertEq(back.h, 1e-5);
        })();
    "##);
}

#[test]
fn jit_sprint48_fast_paths() {
    run(r##"
        // 1. Nested outer-loop `prop_access` (`DenseArrayOfObjs` + deferred `DynObjReg` + `verified_num_mask` on `GetRegProp`).
        (function () {
            function P(x, y) { this.x = x; this.y = y; }
            var ps = [];
            for (var i = 0; i < 50; i++) ps.push(new P(i, i + 1));
            var s = 0;
            for (var k = 0; k < 200; k++) {
                for (var j = 0; j < 50; j++) {
                    var p = ps[j];
                    s += p.x + p.y;
                    p.x = p.y;
                }
            }
            assertEq(s, 509950, "prop_access nested outer-loop sum");
            assertEq(j, 50, "inner counter j after nested loop");
            assertEq(k, 200, "outer counter k after nested loop");
            assertEq(p === ps[49], true, "deferred DynObjReg p synced on exit");
            assertEq(ps[49].x, 50, "ps[49].x mutated");
        })();

        // 2. `num_map` `maybe_undef`: 0-iteration `undefined` preservation, >5 GPR pressure, and early deopt.
        (function () {
            function nestedNumMaybeUndef(n, a, b) {
                var s = 0;
                for (var k = 0; k < n; k++) {
                    var acc = 0.5;
                    for (var j = 0; j < 4; j++) {
                        acc += a[j] + b[j];
                    }
                    s += acc;
                }
                return [s, typeof acc, typeof j];
            }
            var a = [1, 2, 3, 4];
            var b = [10, 20, 30, 40];
            var r1 = nestedNumMaybeUndef(50, a, b);
            assertEq(r1[0], 50 * 110.5, "nested num_map maybe_undef sum");
            assertEq(r1[1], "number");
            assertEq(r1[2], "number");
            // 0-iteration exit must preserve `undefined` for both `acc` and `j`!
            var r0 = nestedNumMaybeUndef(0, a, b);
            assertEq(r0[0], 0, "0-iter outer loop sum");
            assertEq(r0[1], "undefined", "0-iter preserves undefined for num_map acc");
            assertEq(r0[2], "undefined", "0-iter preserves undefined for inner counter j");

            // Early deopt before inner init must preserve `undefined` if it throws.
            function deoptBeforeInit(arr) {
                var s = 0;
                for (var k = 0; k < arr.length; k++) {
                    var v = arr[k];
                    var innerInit = 1.5;
                    s += v + innerInit;
                }
                return [s, typeof innerInit];
            }
            var good = [1, 2, 3, 4];
            for (var t = 0; t < 20; t++) assertEq(deoptBeforeInit(good)[0], 16);
            var bad = [];
            Object.defineProperty(bad, "0", { get() { throw new Error("boom"); } });
            bad.length = 1;
            var caught = false;
            try { deoptBeforeInit(bad); } catch (e) { caught = e.message === "boom"; }
            assertEq(caught, true, "deopt before innerInit throws cleanly");
        })();

        // 3. Inline `JsStr` `DenseArrayPush` (`'x' + i` across 1..6 digits, 1..3-byte prefixes, STR_POOL reuse, fallbacks).
        (function () {
            for (var round = 0; round < 3; round++) {
                var parts = [];
                for (var i = 0; i < 150; i++) parts.push("x" + i);
                assertEq(parts.length, 150);
                assertEq(parts[0], "x0");
                assertEq(parts[9], "x9");
                assertEq(parts[10], "x10");
                assertEq(parts[99], "x99");
                assertEq(parts[100], "x100");
                assertEq(parts[149], "x149");

                var p2 = [];
                for (var i = 998; i <= 1002; i++) p2.push("ab" + i);
                assertEq(p2.join(","), "ab998,ab999,ab1000,ab1001,ab1002");

                var p3 = [];
                for (var i = 9998; i <= 10002; i++) p3.push("xyz" + i);
                assertEq(p3.join(","), "xyz9998,xyz9999,xyz10000,xyz10001,xyz10002");

                var p56 = [];
                for (var i = 99998; i <= 100002; i++) p56.push("x" + i);
                assertEq(p56.join(","), "x99998,x99999,x100000,x100001,x100002");

                var p7 = [];
                for (var i = 999998; i <= 1000002; i++) p7.push("x" + i);
                assertEq(p7.join(","), "x999998,x999999,x1000000,x1000001,x1000002");

                var pFallback = [];
                for (var i = 0; i < 10; i++) pFallback.push("longprefix_" + i);
                assertEq(pFallback[0], "longprefix_0");
                assertEq(pFallback[9], "longprefix_9");

                var pUnicode = [];
                for (var i = 0; i < 10; i++) pUnicode.push("\u03b1" + i);
                assertEq(pUnicode[0], "\u03b10");
                assertEq(pUnicode[9], "\u03b19");
            }
        })();

        // 4. `JSON.parse` shape-transition template cache (homogeneous, alternating, reordered, duplicate, `__proto__`).
        (function () {
            var src = [];
            for (var i = 0; i < 200; i++) {
                src.push({ id: i, name: "item" + i, tags: ["a", "b"], ok: i % 2 === 0, v: i / 3 });
            }
            var parsed = JSON.parse(JSON.stringify(src));
            assertEq(parsed.length, 200);
            assertEq(parsed[0].id, 0);
            assertEq(parsed[199].name, "item199");
            assertEq(parsed[199].tags[1], "b");
            assertEq(parsed[198].ok, true);
            assertEq(parsed[199].ok, false);

            // Alternating 2-shape array (2-entry MRU template cache)
            var alt = JSON.parse('[{"a":1,"b":2},{"x":10,"y":20},{"a":3,"b":4},{"x":30,"y":40}]');
            assertEq(alt[0].a + alt[1].y + alt[2].b + alt[3].x, 55);

            // Reordered keys, shorter object, extra key, whitespace
            var mixed = JSON.parse('[{"a":1,"b":2},{"b":20,"a":10},{"a":5},{"a":1,"b":2,"c":3},{ "a" : 7 , "b" : 8 }]');
            assertEq(mixed[1].a, 10);
            assertEq(mixed[1].b, 20);
            assertEq(mixed[2].a, 5);
            assertEq("b" in mixed[2], false);
            assertEq(mixed[3].c, 3);
            assertEq(mixed[4].a + mixed[4].b, 15);

            // Duplicate keys: last value wins
            var dup = JSON.parse('[{"a":1,"b":2},{"a":1,"b":2,"a":99},{"a":1,"a":77}]');
            assertEq(dup[1].a, 99);
            assertEq(dup[1].b, 2);
            assertEq(dup[2].a, 77);

            // `__proto__` must create an own data property, NOT mutate Object.prototype or the object's [[Prototype]]!
            var protoArr = JSON.parse('[{"__proto__":{"polluted":1},"x":1},{"__proto__":{"polluted":2},"x":2}]');
            assertEq(Object.prototype.hasOwnProperty.call(protoArr[0], "__proto__"), true);
            assertEq(Object.prototype.hasOwnProperty.call(protoArr[1], "__proto__"), true);
            assertEq(Object.getPrototypeOf(protoArr[0]), Object.prototype);
            assertEq(Object.getPrototypeOf(protoArr[1]), Object.prototype);
            assertEq(protoArr[0]["__proto__"].polluted, 1);
            assertEq(protoArr[1]["__proto__"].polluted, 2);
            assertEq(({}).polluted, undefined);
        })();

        // 5. `array_push_index` BCE (Pattern A & Pattern B) + tag CSE + mid-array deopt.
        (function () {
            var a = [];
            for (var i = 0; i < 500; i++) a.push(i);
            for (var i = 0; i < a.length; i++) a[i] = a[i] * 2;
            assertEq(a[0], 0);
            assertEq(a[250], 500);
            assertEq(a[499], 998);
            // Pattern B (`a.length > i`)
            for (var i = 0; a.length > i; i++) a[i] = a[i] + 1;
            assertEq(a[0], 1);
            assertEq(a[250], 501);
            assertEq(a[499], 999);
            // Non-number element mid-array deopts cleanly
            a[123] = "4";
            for (var i = 0; i < a.length; i++) a[i] = a[i] * 2;
            assertEq(a[123], 8);
            assertEq(a[499], 1998);
        })();
    "##);
}

#[test]
fn jit_sprint50_fast_paths() {
    run(r##"
        // 1. DenseArrayOfObjs pre-verified flat (vals_ptr, obj_id) cache + deferred DynObjReg writeback + bailouts.
        (function () {
            function P(x, y) { this.x = x; this.y = y; }
            var ps = [];
            for (var i = 0; i < 100; i++) ps.push(new P(i, i + 1));
            var s = 0, p;
            for (var k = 0; k < 200; k++) {
                for (var j = 0; j < 100; j++) {
                    p = ps[j];
                    s += p.x + p.y;
                    p.x = p.y;
                }
            }
            assertEq(s, 2019900, "DenseObjEntry cached nested prop_access sum");
            assertEq(p === ps[99], true, "deferred DynObjReg obj_id writeback");
            assertEq(ps[0].x, 1, "mutated ps[0].x");
            assertEq(ps[99].x, 100, "mutated ps[99].x");

            // Two DenseArrayOfObjs in the same loop must not clobber each other's cache.
            var qs = [];
            for (var i = 0; i < 50; i++) qs.push(new P(i * 2, i * 3));
            var s2 = 0;
            for (var k = 0; k < 100; k++) {
                for (var j = 0; j < 50; j++) {
                    var a = ps[j], b = qs[j];
                    s2 += a.y + b.x;
                }
            }
            // sum(j=0..49) of ((j+1) + 2j) = sum(3j+1) = 3*1225 + 50 = 3725; * 100 = 372500
            assertEq(s2, 372500, "dual DenseArrayOfObjs sum");

            // Empty array + shape mismatch + non-number property bailout.
            function sumArr(arr) {
                var acc = 0;
                for (var k = 0; k < 4; k++) {
                    for (var j = 0; j < arr.length; j++) {
                        var item = arr[j];
                        acc += item.x + item.y;
                    }
                }
                return acc;
            }
            assertEq(sumArr([]), 0, "empty DenseArrayOfObjs");
            assertEq(sumArr(qs), 4 * 5 * 1225, "warm sumArr");
            var mixed = [new P(1, 2), { x: 3, y: 4, z: 5 }, new P(5, 6)];
            assertEq(sumArr(mixed), 4 * 21, "shape mismatch bailout");
            var nonNum = [new P(1, 2), new P("3", 4)];
            assertEq(sumArr(nonNum), "334334334334", "non-number prop bailout");
        })();

        // 2. SysV tick_reg=Rsi across Safepoint (>20k iters) + ToInt32 / ToUint32 / Math.floor cold stubs.
        (function () {
            function P(a, b) { this.a = a; this.b = b; }
            var ps = [];
            for (var i = 0; i < 16; i++) ps.push(new P(i + 1, i + 2));
            var sum = 0;
            // Exceeds OPT_TICK_BATCH to force Safepoint reload of tick_reg, and exercises ToInt32/ToUint32/Math.floor.
            for (var k = 0; k < 2000; k++) {
                for (var j = 0; j < 16; j++) {
                    var p = ps[j];
                    var v = p.a * 1.5 + 4294967296.0;
                    sum += Math.floor(p.b / 2) + (v | 0) + (v >>> 0);
                }
            }
            // Per inner loop: j=0..15, a=j+1, b=j+2
            // v = (j+1)*1.5 + 2^32 -> ToInt32(v) = floor((j+1)*1.5), ToUint32(v) = floor((j+1)*1.5)
            var one = 0;
            for (var j = 0; j < 16; j++) {
                var f = Math.floor((j + 1) * 1.5);
                one += Math.floor((j + 2) / 2) + f + f;
            }
            assertEq(sum, one * 2000, "tick_reg Rsi across safepoint + cold stubs");
        })();

        // 3. 2-way FLOAT_FMT_CACHE in JSON.stringify / JSON.parse round-trip.
        (function () {
            var arr = [];
            for (var i = 0; i < 2000; i++) {
                arr.push({ id: i, v: i / 3, neg: -i / 7 });
            }
            var s1 = JSON.stringify(arr);
            var s2 = JSON.stringify(arr);
            assertEq(s1, s2, "2-way float fmt cache deterministic");
            var back = JSON.parse(s2);
            assertEq(back.length, 2000, "parsed length");
            for (var i = 1; i < 2000; i += 137) {
                assertEq(back[i].v, i / 3, "float v roundtrip " + i);
                assertEq(back[i].neg, -i / 7, "float neg roundtrip " + i);
            }
            assertEq(JSON.stringify([-0, 0, NaN, Infinity, -Infinity]), "[0,0,null,null,null]", "special floats");
        })();

        // 4. SSE2 FastPlan::find_from_into (Unit & AsciiRange) across boundaries and high-UTF-16 code units.
        (function () {
            var reUnit = /host1\d\./;
            var pad = "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx";
            for (var off = 0; off <= 24; off++) {
                var s = pad.slice(0, off) + "host17.com";
                assertEq(reUnit.test(s), true, "SSE2 Unit match at offset " + off);
            }
            assertEq(reUnit.test(pad + "host27.com"), false, "SSE2 Unit no match");

            // High-UTF-16 code units (>= 0x8000) must NEVER falsely match ASCII range /\d+/.
            var hi = "\u8000\u8030\u8039\u9999\uFFFF\uD83D\uDE00\u8001\u8002";
            assertEq(/\d+/.test(hi), false, "SSE2 AsciiRange ignores >= 0x8000");
            assertEq((hi + "42" + hi).replace(/\d+/g, "#"), hi + "#" + hi, "SSE2 AsciiRange replace with high UTF-16");
            var m = (hi + "abc987def").match(/\d+/);
            assertEq(m !== null && m[0] === "987", true, "SSE2 AsciiRange match after high UTF-16");
        })();
    "##);
}

#[test]
fn jit_sprint52_fast_paths() {
    run(r##"
        // 1. Flat 8-byte DENSE_OBJ_CACHE.vals + inner-loop constant-bound BCE + cold obj_id recovery.
        (function () {
            function P(x, y) { this.x = x; this.y = y; }
            var ps = [];
            for (var i = 0; i < 64; i++) ps.push(new P(i, i + 1));
            var s = 0, p = null;
            for (var k = 0; k < 150; k++) {
                for (var j = 0; j < 64; j++) {
                    p = ps[j];
                    s += p.x + p.y;
                    p.x = p.y;
                }
            }
            // k=0: sum(2j+1) = 4096; k=1..149: sum(2j+2) = 4160 each -> 4096 + 149*4160 = 623936
            assertEq(s, 623936, "sprint52 dense obj + inner BCE sum");
            assertEq(p === ps[63], true, "sprint52 cold jit_dense_obj_id_for_vals recovery");

            // Pre-header length guard must bail out cleanly if array is shorter than constant bound!
            function runBound(arr) {
                var acc = 0, last = null;
                for (var k = 0; k < 4; k++) {
                    for (var j = 0; j < 10; j++) {
                        last = arr[j];
                        if (last) acc += last.x + last.y;
                    }
                }
                return acc;
            }
            assertEq(runBound(ps), 4 * (10 * 11), "warm runBound with len >= 10");
            var shortArr = [new P(1, 2), new P(3, 4), new P(5, 6)];
            assertEq(runBound(shortArr), 4 * 21, "pre-header BCE guard bailout when len < 10");
        })();

        // 2. Direct XMM register reads + direct s += expr accumulation + unalias_xmm aliasing safety.
        (function () {
            var a = [];
            for (var i = 0; i < 500; i++) a.push(i + 0.5);
            var s = 0, acc = 0;
            for (var i = 0; i < a.length; i++) {
                s += a[i];
                // Read s onto stack BEFORE mutating s in the same expression to stress unalias_xmm!
                acc += s + (s = s + 1);
            }
            var es = 0, eacc = 0;
            for (var i = 0; i < 500; i++) {
                es += i + 0.5;
                var prev = es;
                es = es + 1;
                eacc += prev + es;
            }
            assertEq(s, es, "sprint52 direct XMM s");
            assertEq(acc, eacc, "sprint52 unalias_xmm aliasing safety");
        })();

        // 3. Cold STR_POOL batch refill in parts.push('x' + i) + join.
        (function () {
            var parts = [];
            for (var i = 0; i < 1000; i++) parts.push('x' + i);
            assertEq(parts.length, 1000, "parts length");
            assertEq(parts[0], "x0", "parts[0]");
            assertEq(parts[999], "x999", "parts[999]");
            var joined = parts.join(',');
            assertEq(joined.slice(0, 8), "x0,x1,x2", "joined prefix");
            assertEq(joined.slice(-9), "x998,x999", "joined suffix");
        })();
    "##);
}

#[test]
fn jit_sprint56_fast_paths() {
    run(r##"
        // 1. Outer-loop Tier-2 entry with uninitialized (TAG_NONE) inner counter & zero-trip preservation.
        (function () {
            function P(x, y) { this.x = x; this.y = y; }
            var ps = [];
            for (var i = 0; i < 64; i++) ps.push(new P(i, i + 1));

            function runNested(outerN) {
                var s = 0;
                for (var k = 0; k < outerN; k++) {
                    for (var j = 0; j < 64; j++) {
                        var p = ps[j];
                        s += p.x + p.y;
                        p.x = p.y;
                    }
                }
                return [s, typeof j, typeof p];
            }
            var r1 = runNested(200);
            assertEq(r1[1], "number", "j initialized after non-zero outer loop");
            assertEq(r1[2], "object", "p initialized after non-zero outer loop");
            var r0 = runNested(0);
            assertEq(r0[0], 0, "zero-trip outer loop sum");
            assertEq(r0[1], "undefined", "zero-trip outer loop preserves uninitialized j");
            assertEq(r0[2], "undefined", "zero-trip outer loop preserves uninitialized p");
        })();

        // 2. Single-pass MapData::compact() + compact-before-grow preserving insertion order & values.
        (function () {
            var m = new Map(), s = new Set();
            for (var r = 0; r < 5; r++) {
                for (var i = 0; i < 2000; i++) {
                    m.set('k' + i, r * 10000 + i);
                    s.add(i);
                }
                for (var i = 0; i < 2000; i += 2) {
                    assertEq(m.delete('k' + i), true, "map delete even " + i);
                    assertEq(s.delete(i), true, "set delete even " + i);
                }
            }
            assertEq(m.size, 1000, "map size after churn");
            assertEq(s.size, 1000, "set size after churn");
            // All remaining keys must be the odd numbers 1, 3, ..., 1999 in exact insertion order!
            var mk = [], sk = [];
            m.forEach(function (v, k) {
                mk.push(k);
                assertEq(v, 40000 + Number(k.slice(1)), "map value for " + k);
            });
            s.forEach(function (v) { sk.push(v); });
            assertEq(mk.length, 1000, "map key count");
            assertEq(sk.length, 1000, "set key count");
            for (var idx = 0; idx < 1000; idx++) {
                var want = idx * 2 + 1;
                assertEq(mk[idx], 'k' + want, "map order at " + idx);
                assertEq(sk[idx], want, "set order at " + idx);
            }
        })();
    "##);
}

/// `typedArray.length` in compiled code must still go through the prototype chain: an own
/// `length`, a replaced prototype or a redefined getter win over the intrinsic length
/// (found by differential fuzzing, fuzz/fuzzilli).
#[test]
fn jit_typed_array_length_respects_prototype_chain() {
    run(r#"
        function len(x) { return x.length; }
        function sumTo(ta) { let s = 0; for (let i = 0; i < ta.length; i++) s += i; return s; }

        const a = new Int32Array(2);
        for (let t = 0; t < 200; t++) { assertEq(len(a), 2); assertEq(sumTo(a), 1); }
        Object.setPrototypeOf(a, [7, 7, 7, 7]);
        assertEq(len(a), 4, "prototype replaced by an array");
        assertEq(sumTo(a), 6, "loop bound after prototype replaced");

        const b = new Float64Array(3);
        for (let t = 0; t < 200; t++) assertEq(sumTo(b), 3);
        Object.defineProperty(b, "length", { value: 5 });
        assertEq(len(b), 5, "own length");
        assertEq(sumTo(b), 10, "loop bound with own length");

        const c = new Uint8Array(2);
        for (let t = 0; t < 200; t++) assertEq(len(c), 2);
        Object.defineProperty(Uint8Array.prototype, "length", { value: 9, configurable: true });
        assertEq(len(c), 9, "length on the element type's prototype");
        delete Uint8Array.prototype.length;
        assertEq(len(c), 2, "back to the intrinsic getter");

        const d = new Int16Array(4);
        for (let t = 0; t < 200; t++) assertEq(len(d), 4);
        const TA = Object.getPrototypeOf(Int8Array.prototype);
        const orig = Object.getOwnPropertyDescriptor(TA, "length");
        Object.defineProperty(TA, "length", { get() { return 42; }, configurable: true });
        assertEq(len(d), 42, "redefined %TypedArray%.prototype.length");
        Object.defineProperty(TA, "length", orig);
        assertEq(len(d), 4, "restored getter");

        // An array in the chain above the element type's prototype has its own length.
        const e = new Int32Array(3);
        for (let t = 0; t < 200; t++) assertEq(len(e), 3);
        const mid = [1, 2, 3, 4, 5];
        Object.setPrototypeOf(mid, Int32Array.prototype);
        Object.setPrototypeOf(e, mid);
        assertEq(len(e), 5, "array between the typed array and its prototype");
        "ok"
    "#);
}

/// `arr.push(x)` called from compiled code must go through indices on the prototype chain like
/// `Array.prototype.push` does: a setter on `Array.prototype[n]` runs, and if it freezes the
/// array or makes `length` non-writable, setting `length` throws (test262
/// `Array/prototype/push/set-length-array-*`, found with `SLOP_JIT_THRESHOLD=1`).
#[test]
fn jit_array_push_respects_prototype_setters() {
    run(r#"
        function tryPush(a, v) { try { a.push(v); return "ok " + a.length; } catch (e) { return e.constructor.name; } }
        for (let t = 0; t < 200; t++) assertEq(tryPush([], 1), "ok 1");

        const a = [];
        let calls = 0;
        Object.defineProperty(Array.prototype, "0", { set(_) { calls++; Object.freeze(a); }, configurable: true });
        assertEq(tryPush(a, 1), "TypeError", "frozen by the prototype's setter");
        assertEq(a.length, 0);
        assertEq(a.hasOwnProperty(0), false);
        assertEq(calls, 1);
        delete Array.prototype[0];

        const b = [1, 2];
        Object.defineProperty(Array.prototype, "2", { set(_) { Object.defineProperty(b, "length", { writable: false }); }, configurable: true });
        assertEq(tryPush(b, 3), "TypeError", "length made non-writable by the setter");
        assertEq(b.length, 2);
        delete Array.prototype[2];

        for (let t = 0; t < 50; t++) assertEq(tryPush([7], 8), "ok 2", "fast path again afterwards");

        // Indices added to Object.prototype after `push` has seen it without any
        // (builtins::array::proto_has_indices remembers that until the prototype changes).
        let seen = 0;
        Object.defineProperty(Object.prototype, "1", { set(_) { seen++; }, configurable: true });
        const c = [0];
        assertEq(tryPush(c, 5), "ok 2", "setter on Object.prototype[1]");
        assertEq(seen, 1);
        assertEq(c.hasOwnProperty(1), false);
        delete Object.prototype[1];
        Object.prototype[3] = "inherited";
        const d = [0, 1, 2];
        assertEq(tryPush(d, 9), "ok 4");
        assertEq(d[3], 9, "a plain inherited index does not stop the push");
        delete Object.prototype[3];
        "ok"
    "#);
}
