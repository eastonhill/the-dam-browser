//! Interpreter micro benchmarks. Ignored by default; run with
//!
//! ```sh
//! cargo test --release -p slop_js --test bench -- --ignored --nocapture --test-threads 1
//! ```
//!
//! Each benchmark evaluates a script in a fresh runtime, checks its result
//! (so the work cannot be skipped and a broken fast path fails loudly) and
//! prints the best time of a few runs. On Linux and Windows the time is the
//! thread's CPU time (so other load on the machine disturbs it less; on
//! Windows in scheduler ticks of about 16 ms), elsewhere wall time.

use slop_js::Runtime;
use std::time::Duration;

#[cfg(target_os = "linux")]
fn now() -> Duration {
    #[repr(C)]
    struct Timespec {
        sec: i64,
        nsec: i64,
    }
    unsafe extern "C" {
        fn clock_gettime(clock: i32, ts: *mut Timespec) -> i32;
    }
    const CLOCK_THREAD_CPUTIME_ID: i32 = 3;
    let mut ts = Timespec { sec: 0, nsec: 0 };
    // SAFETY: plain libc call writing into a properly laid out timespec.
    unsafe { clock_gettime(CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    Duration::new(ts.sec as u64, ts.nsec as u32)
}

#[cfg(windows)]
fn now() -> Duration {
    unsafe extern "system" {
        fn GetCurrentThread() -> isize;
        fn GetThreadTimes(thread: isize, creation: *mut u64, exit: *mut u64, kernel: *mut u64, user: *mut u64) -> i32;
    }
    let (mut c, mut e, mut k, mut u) = (0u64, 0u64, 0u64, 0u64);
    // SAFETY: the pseudo handle of this thread and four FILETIME-sized outputs.
    unsafe { GetThreadTimes(GetCurrentThread(), &mut c, &mut e, &mut k, &mut u) };
    Duration::from_nanos((k + u) * 100)
}

#[cfg(not(any(target_os = "linux", windows)))]
fn now() -> Duration {
    use std::sync::OnceLock;
    use std::time::Instant;
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed()
}

fn bench(name: &str, src: &str, expect: &str) {
    let mut best = Duration::MAX;
    for _ in 0..5 {
        let mut rt = Runtime::new();
        rt.set_console_sink(|_, _| {});
        let t = now();
        let v = rt.eval(src, "bench.js").unwrap_or_else(|e| panic!("{}: {} {}", name, e.name, e.message));
        let dt = now() - t;
        let got = rt.to_string(&v);
        assert_eq!(got, expect, "{}", name);
        best = best.min(dt);
    }
    println!("\nbench {:<16} {:>9.2} ms", name, best.as_secs_f64() * 1000.0);
}

#[test]
#[ignore]
fn prop_access() {
    bench(
        "prop_access",
        r#"(function () {
            function P(x, y) { this.x = x; this.y = y; }
            P.prototype.len2 = function () { return this.x * this.x + this.y * this.y; };
            var ps = [];
            for (var i = 0; i < 100; i++) ps.push(new P(i, i + 1));
            var s = 0;
            for (var k = 0; k < 20000; k++) {
                for (var j = 0; j < 100; j++) { var p = ps[j]; s += p.x + p.y; p.x = p.y; }
            }
            return s;
        })()"#,
        "201999900",
    );
}

#[test]
#[ignore]
fn method_calls() {
    bench(
        "method_calls",
        r#"(function () {
            class V { constructor(a) { this.a = a; } get() { return this.a; } add(o) { return this.a + o.get(); } }
            var a = new V(1), b = new V(2), s = 0;
            for (var i = 0; i < 1000000; i++) s += a.add(b);
            return s;
        })()"#,
        "3000000",
    );
}

#[test]
#[ignore]
fn calls() {
    bench(
        "calls",
        r#"(function () {
            function fib(n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); }
            return fib(27);
        })()"#,
        "196418",
    );
}

#[test]
#[ignore]
fn closures() {
    bench(
        "closures",
        r#"(function () {
            function counter() { var c = 0; return function () { c++; return c; }; }
            var s = 0;
            for (var i = 0; i < 100000; i++) { var f = counter(); f(); s += f(); }
            var g = counter();
            for (var i = 0; i < 1000000; i++) g();
            return s + g();
        })()"#,
        "1200001",
    );
}

#[test]
#[ignore]
fn array_push_index() {
    bench(
        "array_push_index",
        r#"(function () {
            var s = 0;
            for (var r = 0; r < 20; r++) {
                var a = [];
                for (var i = 0; i < 50000; i++) a.push(i);
                for (var i = 0; i < a.length; i++) s += a[i];
                for (var i = 0; i < a.length; i++) a[i] = a[i] * 2;
            }
            return s;
        })()"#,
        "24999500000",
    );
}

#[test]
#[ignore]
fn string_concat() {
    bench(
        "string_concat",
        r#"(function () {
            var n = 0;
            for (var r = 0; r < 10; r++) {
                var s = '';
                for (var i = 0; i < 50000; i++) { s += 'ab' + i; }
                n += s.length;
                var parts = [];
                for (var i = 0; i < 20000; i++) parts.push('x' + i);
                n += parts.join(',').length;
            }
            return n;
        })()"#,
        "4677790",
    );
}

#[test]
#[ignore]
fn json() {
    bench(
        "json",
        r#"(function () {
            var o = [];
            for (var i = 0; i < 2000; i++) o.push({ id: i, name: 'item' + i, tags: ['a', 'b'], ok: i % 2 == 0, v: i / 3 });
            var n = 0;
            for (var r = 0; r < 10; r++) {
                var s = JSON.stringify(o);
                var back = JSON.parse(s);
                n += s.length + back.length;
            }
            return n;
        })()"#,
        "1497610",
    );
}

#[test]
#[ignore]
fn regex_exec() {
    bench(
        "regex_exec",
        r#"(function () {
            var re = /(\w+)@(\w+)\.com/g;
            var text = '';
            for (var i = 0; i < 200; i++) text += 'user' + i + '@host' + i + '.com, ';
            var n = 0;
            for (var r = 0; r < 50; r++) {
                re.lastIndex = 0;
                var m;
                while ((m = re.exec(text)) !== null) n += m[1].length;
                n += text.replace(/\d+/g, '#').length;
                if (/host1\d\./.test(text)) n++;
            }
            return n;
        })()"#,
        "234550",
    );
}

/// Many small replace/test/match calls on short strings, as pages do when
/// they turn property names into CSS names and back.
#[test]
#[ignore]
fn regex_short_strings() {
    bench(
        "regex_short",
        r#"(function () {
            var names = ['backgroundColor', 'borderTopWidth', 'marginLeft', 'zIndex', 'opacity', 'WebkitTransform'];
            var n = 0;
            for (var r = 0; r < 20000; r++) {
                var s = names[r % names.length];
                var k = s.replace(/[A-Z]/g, function (c) { return '-' + c.toLowerCase(); });
                n += k.replace(/-([a-z])/g, '$1').length;
                if (/^-?webkit/i.test(k)) n++;
                var m = k.match(/-/g);
                if (m) n += m.length;
                n += /x/g.flags.length;
            }
            return n;
        })()"#,
        "270007",
    );
}

#[test]
#[ignore]
fn map_set() {
    bench(
        "map_set",
        r#"(function () {
            var m = new Map(), s = new Set(), n = 0;
            for (var r = 0; r < 5; r++) {
                for (var i = 0; i < 50000; i++) { m.set('k' + i, i); s.add(i); }
                for (var i = 0; i < 50000; i++) { n += m.get('k' + i); if (s.has(i * 2)) n++; }
                for (var i = 0; i < 50000; i += 2) { m.delete('k' + i); s.delete(i); }
            }
            return n + m.size + s.size;
        })()"#,
        "6250050000",
    );
}

#[test]
#[ignore]
fn object_alloc() {
    bench(
        "object_alloc",
        r#"(function () {
            var s = 0;
            for (var i = 0; i < 300000; i++) { var o = { a: i, b: i + 1, c: [i] }; s += o.a + o.b + o.c[0]; }
            return s;
        })()"#,
        "134999850000",
    );
}

#[test]
#[ignore]
fn builtin_calls() {
    bench(
        "builtin_calls",
        r#"(function () {
            var s = 0, a = [], str = 'hello world', o = { k: 1 };
            for (var i = 0; i < 300000; i++) {
                s += Math.floor(i / 3) + Math.max(i, 5) + str.charCodeAt(i % 11);
                a.push(i); if (a.length > 100) a.pop();
                if (o.hasOwnProperty('k')) s++;
            }
            return s;
        })()"#,
        "60030436361",
    );
}

#[test]
#[ignore]
fn array_callbacks() {
    bench(
        "array_callbacks",
        r#"(function () {
            var a = [];
            for (var i = 0; i < 1000; i++) a.push(i);
            var n = 0;
            for (var r = 0; r < 100; r++) {
                n += a.map(function (x) { return x * 2; }).filter(function (x) { return x % 3 == 0; }).reduce(function (p, x) { return p + x; }, 0);
                a.forEach(function (x) { n += x & 1; });
                n += a.indexOf(999) + (a.some(function (x) { return x > 998; }) ? 1 : 0);
            }
            return n;
        })()"#,
        "33516600",
    );
}

#[test]
#[ignore]
fn globals() {
    // Classic (non-module) page script style: top-level functions and vars
    // are properties of the global object.
    bench(
        "globals",
        r#"
            var counter = 0, limit = 400000;
            function step(x) { counter += x; return counter; }
            function twice(x) { return step(x) + step(x); }
            for (var i = 0; i < limit; i++) twice(i & 3);
            counter + Math.max(1, 2)
        "#,
        "1200002",
    );
}
