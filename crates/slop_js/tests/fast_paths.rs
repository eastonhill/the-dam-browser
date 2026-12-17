//! Semantics of the interpreter's fast paths: fused instructions, number
//! fast paths, inline caches and the other shortcuts must behave exactly like
//! the general code they replace.

mod common;
use common::{check, run, runtime};

#[test]
fn fused_local_updates() {
    check(&[
        // Statement increments on var and let bindings (fused into one instruction).
        ("(function () { var i = 0; i++; i++; ++i; i--; return i; })()", "2"),
        ("(function () { let i = 0; i++; ++i; --i; i--; i++; return i; })()", "1"),
        ("(function () { var s = '5'; s++; return typeof s + s; })()", "number6"),
        ("(function () { var b = 5n; b++; ++b; return String(b); })()", "7"),
        ("(function () { var u; u++; return u; })()", "NaN"),
        ("(function () { var o = { valueOf() { return 41; } }; o++; return o; })()", "42"),
        // valueOf may reassign the variable; the increment result still wins.
        ("(function () { var i = { valueOf() { i = 100; return 1; } }; i++; return i; })()", "2"),
        // Closure-captured counter (hops > 0).
        ("(function () { var c = 0; function f() { c++; ++c; } f(); f(); return c; })()", "4"),
        // Temporal dead zone is still detected.
        ("(function () { x++; let x = 1; })()", "ReferenceError: Cannot access 'x' before initialization"),
        ("(function () { ++x; let x = 1; })()", "ReferenceError: Cannot access 'x' before initialization"),
        ("(function () { const c = 1; c++; })()", "TypeError: Assignment to constant variable."),
        // Value of an update used as an expression is untouched by the fusion.
        ("(function () { var i = 1; var a = i++; var b = ++i; return [a, b, i].join(); })()", "1,3,3"),
        // Increment of a loop variable that is the target of a `continue`.
        ("(function () { var n = 0; for (var i = 0; i < 10; i++) { if (i % 2) continue; n++; } return n; })()", "5"),
        // Global (non-local) increments are not fused.
        ("var g = 1; g++; ++g; g", "3"),
    ]);
}

#[test]
fn fused_assignment_statements() {
    check(&[
        ("(function () { var a; a = 1; a = a + 1; return a; })()", "2"),
        ("(function () { let a; a = 1; a += 2; return a; })()", "3"),
        // A conditional's end label lands on the fused store.
        ("(function () { var a, c = true; a = c ? 1 : 2; c = false; a += c ? 10 : 20; return a; })()", "21"),
        ("(function () { var o = {}; o.x = 1; o.y = o.x + 1; o['z'] = o.y * 2; return JSON.stringify(o); })()", "{\"x\":1,\"y\":2,\"z\":4}"),
        ("(function () { var a = []; for (var i = 0; i < 3; i++) a[i] = i * i; return a.join(); })()", "0,1,4"),
        // Assignment results used as values.
        ("(function () { var a, b; a = b = 3; var o = {}; var r = (o.p = 5); var q = (o['k'] = 6); return [a, b, r, q].join(); })()", "3,3,5,6"),
        // Strict-mode failures of the fused stores still throw.
        ("(function () { 'use strict'; var o = Object.freeze({ x: 1 }); o.x = 2; })()", "TypeError: Cannot assign to read only property 'x'"),
        ("(function () { 'use strict'; var a = Object.freeze([1]); a[0] = 2; })()", "TypeError: Cannot assign to read only property '0'"),
        ("(function () { var o = Object.freeze({ x: 1 }); o.x = 2; o[0] = 1; return o.x + ',' + o[0]; })()", "1,undefined"),
        ("(function () { var u; u.x = 1; })()", "TypeError: Cannot set properties of undefined (setting 'x')"),
        ("(function () { var u = null; u[0] = 1; })()", "TypeError: Cannot set properties of null (setting 0)"),
        // Setters run once and their return value is ignored.
        ("(function () { var n = 0, o = { set x(v) { n += v; return 99; } }; o.x = 2; o.x = 3; return n; })()", "5"),
    ]);
}

#[test]
fn fused_property_reads_and_method_calls() {
    check(&[
        ("(function () { var o = { a: { b: 2 } }; return o.a.b; })()", "2"),
        ("(function () { let o = { a: 1 }; const p = { a: 2 }; return o.a + p.a; })()", "3"),
        ("(function () { return o.a; let o = { a: 1 }; })()", "ReferenceError: Cannot access 'o' before initialization"),
        ("(function () { var u; return u.x; })()", "TypeError: Cannot read properties of undefined (reading 'x')"),
        ("(function () { let n = null; return n.x; })()", "TypeError: Cannot read properties of null (reading 'x')"),
        ("(function () { var s = 'abc'; return s.length + s.toUpperCase(); })()", "3ABC"),
        ("(function () { var n = 255; return n.toString(16); })()", "ff"),
        ("(function () { var o = { get g() { return this === o; } }; return o.g; })()", "true"),
        // Method calls get the right receiver, including on primitives.
        ("(function () { var o = { v: 4, f() { return this.v; } }; return o.f(); })()", "4"),
        ("(function () { 'use strict'; var t; Number.prototype.me = function () { return typeof this; }; return (5).me(); })()", "number"),
        ("(function () { var o = {}; o.f(); })()", "TypeError: o.f is not a function"),
        ("(function () { var o = { f: 1 }; o.f(); })()", "TypeError: o.f is not a function"),
        ("(function () { var u; u.f(); })()", "TypeError: Cannot read properties of undefined (reading 'f')"),
        // Optional calls still short-circuit.
        ("(function () { var u; return u?.f() === undefined && ({})?.f?.() === undefined; })()", "true"),
    ]);
}

#[test]
fn fused_compare_and_branch() {
    check(&[
        ("(function () { var n = 0; for (var i = 0; i < 5; i++) n += i; return n; })()", "10"),
        ("(function () { var r = []; for (var i = 3; i > 0; i--) r.push(i); for (var j = 0; j <= 2; j++) r.push(j); for (var k = 2; k >= 1; k--) r.push(k); return r.join(''); })()", "32101221"),
        ("(function () { return [NaN < 1, NaN >= 1, 1 <= NaN].map(function (b) { if (b) return 'y'; return 'n'; }).join(''); })()", "nnn"),
        ("(function () { var r = ''; if ('a' < 'b') r += 1; if ('10' < '9') r += 2; if (10 < '9') r += 3; if (2n < 3) r += 4; return r; })()", "124"),
        ("(function () { var r = ''; if (NaN === NaN) r += 1; if (0 === -0) r += 2; if ('a' !== 'a') r += 3; if (null !== undefined) r += 4; return r; })()", "24"),
        ("(function () { var log = []; var a = { valueOf() { log.push('a'); return 1; } }, b = { valueOf() { log.push('b'); return 2; } }; if (a < b) log.push('lt'); if (b > a) log.push('gt'); return log.join(); })()", "a,b,lt,b,a,gt"),
        ("(function () { var x = 'x'; switch (true) { case x === 'y': return 1; default: return 2; } })()", "2"),
        ("(function () { var i = 0; while (i < 3) i++; do { i--; } while (i >= 1); return i; })()", "0"),
    ]);
}

#[test]
fn number_fast_paths() {
    check(&[
        ("(function () { var a = 7, b = 2; return [a + b, a - b, a * b, a / b, a % b, a ** b, -a % b].join(); })()", "9,5,14,3.5,1,49,-1"),
        ("(function () { var a = 1, b = '2'; return a + b; })()", "12"),
        ("(function () { var z = -0; return Object.is(z - 0, -0) && Object.is(z + 0, 0); })()", "true"),
        ("(function () { var t = typeof 1, u = typeof 'x', f = typeof function () {}; return t + u + f + typeof t; })()", "numberstringfunctionstring"),
        ("(function () { var s = 'n'; return [s + 0, s + -0, s + -12, s + 1.5, s + 1e15, s + 1e21, s + NaN, s + Infinity, s + 255, s + 256].join(); })()", "n0,n0,n-12,n1.5,n1000000000000000,n1e+21,nNaN,nInfinity,n255,n256"),
        ("[1, -2, 1.5, 1e21, -0, NaN, null, , 'x', 123456789012].join()", "1,-2,1.5,1e+21,0,NaN,,,x,123456789012"),
        ("(function () { var n = 0; for (var i = 0; i < 2000; i += 7) n += ('k' + i).length + String(i).length; return n; })()", "2254"),
    ]);
}

#[test]
fn error_positions_survive_fusion() {
    run(r#"
        function f() {
            var o;
            return o.x;
        }
        try { f(); throw 1; } catch (e) {
            assert(e instanceof TypeError);
            assertEq(e.lineNumber, 4);
        }
    "#);
}

#[test]
fn inline_caches_see_every_change() {
    run(r#"
        function getX(o) { return o.x; }
        function setX(o, v) { o.x = v; }
        function callM(o) { return o.m(); }

        // Monomorphic own property, then changed values and layouts.
        var a = { x: 1 }, b = { x: 2 }, c = { y: 0, x: 3 };
        for (var i = 0; i < 3; i++) { assertEq(getX(a), 1); assertEq(getX(b), 2); assertEq(getX(c), 3); }
        a.x = 10; assertEq(getX(a), 10);
        delete a.x; assertEq(getX(a), undefined);
        a.x = 11; assertEq(getX(a), 11);
        Object.defineProperty(b, 'x', { get: function () { return 'got'; } });
        assertEq(getX(b), 'got');
        assertEq(getX({}), undefined);

        // Prototype hits, shadowing, replacement and a changed prototype.
        function P() {} P.prototype.m = function () { return 'p'; }; P.prototype.x = 'px';
        var p = new P();
        for (var i = 0; i < 3; i++) { assertEq(callM(p), 'p'); assertEq(getX(p), 'px'); }
        P.prototype.m = function () { return 'p2'; };
        assertEq(callM(p), 'p2');
        p.m = function () { return 'own'; };
        assertEq(callM(p), 'own');
        delete p.m;
        assertEq(callM(p), 'p2');
        var q = new P();
        Object.setPrototypeOf(q, { m: function () { return 'other'; }, x: 'ox' });
        assertEq(callM(q), 'other'); assertEq(getX(q), 'ox');
        assertEq(callM(new P()), 'p2');
        Object.defineProperty(P.prototype, 'x', { get: function () { return this === p ? 'getter' : 'wrong'; } });
        assertEq(getX(p), 'getter');
        // Grandparent properties (not cached) still resolve.
        assertEq(getX(Object.create(p)), 'wrong');

        // Stores: plain, read-only, setters, frozen, accessor on the prototype.
        var s = { x: 0 };
        for (var i = 0; i < 3; i++) setX(s, i);
        assertEq(s.x, 2);
        Object.defineProperty(s, 'x', { writable: false });
        setX(s, 5); assertEq(s.x, 2);
        assertThrows(function () { 'use strict'; s.x = 6; }, TypeError);
        var log = [];
        var t = { set x(v) { log.push(v); } };
        setX(t, 7); setX(t, 8);
        assertEq(log.join(), '7,8');
        var f = Object.freeze({ x: 1 });
        setX(f, 9); assertEq(f.x, 1);
        var proto = { set x(v) { this._x = v * 2; } };
        var r = Object.create(proto);
        setX(r, 4); assertEq(r._x, 8); assertEq(Object.keys(r).join(), '_x');

        // Proxies and exotic objects at a site that cached plain objects.
        var px = new Proxy({}, { get: function (t, k) { return 'trap:' + String(k); } });
        assertEq(getX(px), 'trap:x');
        assertEq(callM({ m: function () { return 1; } }), 1);
        assertEq(getX(Object.assign([1, 2], { x: 'arr' })), 'arr');
        assertEq(getX(Object.assign(function () {}, { x: 'fn' })), 'fn');

        // Large objects (dictionary mode) and many layouts at one site.
        var big = {};
        for (var i = 0; i < 100; i++) big['k' + i] = i;
        big.x = 'big';
        for (var i = 0; i < 3; i++) assertEq(getX(big), 'big');
        delete big.k5; big.x = 'big2';
        assertEq(getX(big), 'big2');
        var objs = [];
        for (var i = 0; i < 50; i++) { var o = {}; o['f' + (i % 7)] = i; o.x = i; objs.push(o); }
        for (var i = 0; i < 50; i++) assertEq(getX(objs[i]), i);
        assertEq(Object.keys(objs[3]).join(), 'f3,x');
    "#);
}

#[test]
fn shapes_keep_property_order_and_attributes() {
    check(&[
        ("var a = { p: 1, q: 2 }, b = { p: 3, q: 4 }; b.r = 5; delete a.p; a.p = 6; Object.keys(a).join() + '|' + Object.keys(b).join()", "q,p|p,q,r"),
        ("var o = {}; for (var i = 0; i < 40; i++) o['k' + i] = i; delete o.k0; Object.keys(o).length + ':' + o.k39 + ':' + ('k0' in o)", "39:39:false"),
        ("var o = { a: 1 }; Object.defineProperty(o, 'b', { value: 2, enumerable: false }); var p = { a: 3 }; p.b = 4; JSON.stringify([o, p])", "[{\"a\":1},{\"a\":3,\"b\":4}]"),
        ("var o = { 2: 'b', 1: 'a', x: 'x' }; Object.keys(o).join()", "1,2,x"),
        // Object literals with static keys.
        ("var o = { a: 1, b: 2, a: 3 }; Object.keys(o).join() + o.a", "a,b3"),
        ("var o = { get a() { return 1; }, a: 2 }; o.a + typeof Object.getOwnPropertyDescriptor(o, 'a').get", "2undefined"),
        ("var __proto__ = 5; var o = { __proto__ }; Object.keys(o).join() + o.__proto__ + (Object.getPrototypeOf(o) === Object.prototype)", "__proto__5true"),
        ("var o = { __proto__: Array.prototype, f: function () {}, g: class {} }; (o instanceof Array) + o.f.name + o.g.name", "truefg"),
        ("var a = 1; var o = { a, 'b-c': 2, 3: 4, ['d' + 1]: 5 }; JSON.stringify(o)", "{\"3\":4,\"a\":1,\"b-c\":2,\"d1\":5}"),
    ]);
}

#[test]
fn global_variable_caches() {
    let mut rt = runtime();
    let mut ev = |src: &str| -> String {
        match rt.eval(src, "g.js") {
            Ok(v) => rt.to_string(&v),
            Err(e) => format!("{}: {}", e.name, e.message),
        }
    };
    ev("var gv = 1; function readGv() { return gv; } function readOpt() { return typeof maybe; }");
    assert_eq!(ev("readGv() + readGv()"), "2");
    assert_eq!(ev("gv = 5; readGv()"), "5");
    assert_eq!(ev("globalThis.gv = 6; readGv()"), "6");
    // Adding other globals changes the global object's layout; still correct.
    assert_eq!(ev("for (var i = 0; i < 50; i++) globalThis['extra' + i] = i; readGv()"), "6");
    assert_eq!(ev("readOpt()"), "undefined");
    assert_eq!(ev("var maybe = 1; readOpt()"), "number");
    // An accessor replacing the data property.
    ev("globalThis.ga = 1; function readGa() { return ga; }");
    assert_eq!(ev("readGa() + readGa()"), "2");
    assert_eq!(ev("Object.defineProperty(globalThis, 'ga', { get: function () { return 'acc'; }, configurable: true }); readGa()"), "acc");
    assert_eq!(ev("Object.defineProperty(globalThis, 'ga', { value: 7, writable: true, configurable: true }); readGa()"), "7");
    // A global lexical binding declared by a later script shadows the property
    // for code compiled earlier.
    ev("globalThis.shadowed = 'prop'; function readShadowed() { return shadowed; }");
    assert_eq!(ev("readShadowed()"), "prop");
    assert_eq!(ev("let shadowed = 'lexical'; readShadowed()"), "lexical");
    assert_eq!(ev("shadowed = 'changed'; readShadowed() + globalThis.shadowed"), "changedprop");
    // Deleting the global makes the next read a ReferenceError.
    ev("globalThis.gone = 1; function readGone() { return gone; }");
    assert_eq!(ev("readGone()"), "1");
    assert_eq!(ev("delete globalThis.gone; readGone()"), "ReferenceError: gone is not defined");
}

#[test]
fn parameters_bound_by_the_call() {
    check(&[
        ("(function (a, b, c) { return [a, b, c].join('|'); })(1, 2)", "1|2|"),
        ("(function (a) { return a; })(1, 2, 3)", "1"),
        ("(function (a, a) { return a; })(1, 2)", "2"),
        ("(function (a, b) { return arguments.length + ':' + arguments[2] + ':' + b; })(1, 2, 3)", "3:3:2"),
        ("(function (a, b = a + 1) { return a + b; })(1)", "3"),
        ("(function (a, ...r) { return a + ':' + r.join(); })(1, 2, 3)", "1:2,3"),
        ("(function (a, { x }, [y]) { return a + x + y; })(1, { x: 2 }, [3])", "6"),
        ("(function (a) { return function () { return a++; }; })(5)()", "5"),
        ("(function (n) { return n < 2 ? n : arguments.callee(n - 1) + arguments.callee(n - 2); })(10)", "55"),
        ("function* g(a, b) { yield a; yield b; } [...g(1, 2)].join()", "1,2"),
        ("function P(x, y) { this.s = x + y; } new P(2, 3).s", "5"),
        ("class A { constructor(a, b) { this.v = a * b; } } class B extends A {} new B(3, 4).v", "12"),
        ("(async function (a, b) { return a + b; })(1, 2) instanceof Promise", "true"),
        ("[1, 2, 3].map(function (x, i) { return x * i; }).join()", "0,2,6"),
        ("(function (a, b) { 'use strict'; a = 10; return arguments[0] + b; })(1, 2)", "3"),
    ]);
}

#[test]
fn direct_closure_calls() {
    check(&[
        // `this` of a sloppy function is coerced; strict and arrow functions keep theirs.
        ("(function () { function f() { return typeof this; } return f.call(5) + ',' + f() + ',' + [1].map(function () { return typeof this; })[0]; })()", "object,object,object"),
        ("(function () { function f() { 'use strict'; return this; } var o = { f }; return [f(), o.f() === o, String(f.call(7))].join(); })()", ",true,7"),
        ("(function () { var o = { m() { return () => this; } }; return o.m()() === o; })()", "true"),
        ("(function () { var o = { v: 3, m(x) { return this.v + x; } }; var s = 0; for (var i = 0; i < 5; i++) s += o.m(i); return s; })()", "25"),
        // Missing and extra arguments.
        ("(function () { function f(a, b) { return a + '/' + b; } return [f(), f(1), f(1, 2, 3)].join(); })()", "undefined/undefined,1/undefined,1/2"),
        // Deep recursion through the direct path still hits the frame limit.
        ("(function () { function r(n) { return r(n + 1); } try { r(0); } catch (e) { return e.constructor.name; } })()", "RangeError"),
        // Class constructors called without new still throw.
        ("(function () { class K {} try { K(); } catch (e) { return e.constructor.name; } })()", "TypeError"),
        // A callee that is not callable.
        ("(function () { var o = {}; try { o.nope(1); } catch (e) { return e.name; } })()", "TypeError"),
    ]);
}

#[test]
fn environments_freed_on_return() {
    check(&[
        // Functions without closures reuse environments; values must not leak
        // between calls, also through blocks, loops with let and early returns.
        ("(function () { function f(x) { let y; if (x) { let z = x * 2; y = z; } return y; } return [f(1), f(0), f(3), f()].join(); })()", "2,,6,"),
        ("(function () { function f(n) { for (let i = 0; i < n; i++) { const k = i * i; if (k > 10) return k; } return -1; } var r = []; for (var j = 0; j < 6; j++) r.push(f(j)); return r.join(); })()", "-1,-1,-1,-1,-1,16"),
        ("(function () { function fib(n) { if (n < 2) { let r = n; return r; } return fib(n - 1) + fib(n - 2); } return fib(20); })()", "6765"),
        ("(function () { function t(x) { try { let a = x; if (a) throw a; return 'ok'; } catch (e) { let b = e + '!'; return b; } finally { let c = 1; } } return [t(0), t('x'), t(0)].join(); })()", "ok,x!,ok"),
        // A function that does create closures keeps its environment alive.
        ("(function () { function mk(v) { let w = v; return () => w; } var a = mk(1), b = mk(2); mk(3); return a() + b(); })()", "3"),
        ("(function () { function g() { var x = 0; with ({ x: 5 }) { x; } return x; } return g() + g(); })()", "0"),
        // Lots of calls with collections in between.
        ("(function () { function f(a, b) { let t = { a, b }; return t.a + t.b; } var s = 0; for (var i = 0; i < 50000; i++) s += f(i, 1); return s; })()", "1250025000"),
    ]);
}

#[test]
fn length_and_cached_property_fast_paths() {
    check(&[
        ("(function () { var a = [1, 2, 3], s = 'abcd', n = 0; for (var i = 0; i < a.length; i++) n += a[i]; return n + ':' + s.length + ':' + [].length; })()", "6:4:0"),
        ("(function () { var a = [1, 2]; a.length = 5; a[9] = 1; return a.length; })()", "10"),
        ("(function () { var o = { length: 7 }; var f = function () { return arguments.length; }; return o.length + f(1, 2) + new String('xy').length; })()", "11"),
        // Stores through the cache respect writability changes.
        ("(function () { 'use strict'; var o = { x: 1 }; function set(v) { o.x = v; } set(2); Object.defineProperty(o, 'x', { writable: false }); try { set(3); } catch (e) { return o.x + e.name; } })()", "2TypeError"),
        // A data property replaced by an accessor is seen by the cached read.
        ("(function () { var o = { x: 1 }, r = []; function get() { return o.x; } r.push(get()); Object.defineProperty(o, 'x', { get() { return 9; } }); r.push(get()); return r.join(); })()", "1,9"),
        // Method reads on prototypes see redefinitions.
        ("(function () { function A() {} A.prototype.m = function () { return 1; }; var a = new A(), r = []; for (var i = 0; i < 3; i++) { r.push(a.m()); if (i == 1) A.prototype.m = function () { return 2; }; } return r.join(); })()", "1,1,2"),
    ]);
}

#[test]
fn deep_prototype_caches() {
    check(&[
        // A method three prototypes up, then shadowed on an intermediate prototype.
        ("(function () { class A { m() { return 'a'; } } class B extends A {} class C extends B {} var c = new C(), r = ''; for (var i = 0; i < 4; i++) { r += c.m(); if (i == 1) B.prototype.m = function () { return 'b'; }; } return r; })()", "aabb"),
        // Shadowed by an own property of the receiver.
        ("(function () { class A { m() { return 1; } } class B extends A {} class C extends B {} var c = new C(), s = 0; for (var i = 0; i < 4; i++) { s += c.m(); if (i == 1) c.m = function () { return 10; }; } return s; })()", "22"),
        // The chain re-linked with setPrototypeOf.
        ("(function () { var a = { v: 1 }, b = Object.create(a), c = Object.create(b), d = Object.create(c), s = ''; for (var i = 0; i < 4; i++) { s += d.v; if (i == 1) Object.setPrototypeOf(c, { v: 2 }); } return s; })()", "1122"),
        // Deleted from the holder.
        ("(function () { var a = { v: 1 }, b = Object.create(a), c = Object.create(b), s = ''; for (var i = 0; i < 4; i++) { s += c.v; if (i == 1) delete a.v; } return s; })()", "11undefinedundefined"),
        // An accessor three levels up sees its receiver.
        ("(function () { var a = { get g() { return this.x; } }, b = Object.create(a), c = Object.create(b), s = ''; for (var i = 0; i < 3; i++) { var o = Object.create(c); o.x = i; s += o.g; } return s; })()", "012"),
        // Polymorphic receivers at one site.
        ("(function () { class A { m() { return 1; } } class B extends A {} class C extends B { m() { return 2; } } class D extends C {} var xs = [new B(), new D(), new B(), new D()], s = 0; for (var r = 0; r < 10; r++) for (var x of xs) s += x.m(); return s; })()", "60"),
        // A proxy in the chain is never cached past.
        ("(function () { var a = { v: 1 }, n = 0, p = new Proxy(a, { get(t, k) { n++; return t[k]; } }), b = Object.create(p), c = Object.create(b); for (var i = 0; i < 3; i++) c.v; return n; })()", "3"),
    ]);
}

#[test]
fn string_method_caches() {
    check(&[
        ("(function () { var s = 'abc', r = ''; for (var i = 0; i < 4; i++) { r += s.charAt(1); if (i == 1) String.prototype.charAt = function () { return 'X'; }; } return r; })()", "bbXX"),
        ("(function () { var r = []; for (var i = 0; i < 3; i++) r.push('ab'.length, 'xy'.toUpperCase()); return r.join(); })()", "2,XY,2,XY,2,XY"),
        ("(function () { var r = 0; for (var i = 0; i < 3; i++) { r += 'abc'.indexOf('c'); if (i == 0) Object.prototype.indexOf = 5; } return r; })()", "6"),
        ("(function () { String.prototype.extra = 7; var r = ''; for (var i = 0; i < 3; i++) { r += 'q'.extra; if (i == 1) delete String.prototype.extra; } return r; })()", "77undefined"),
        ("(function () { var r = ''; for (var i = 0; i < 3; i++) r += 'abc'[1] + 'abc'.missing; return r; })()", "bundefinedbundefinedbundefined"),
    ]);
}

#[test]
fn loose_equality_fast_paths() {
    check(&[
        ("[null == undefined, undefined == null, null == null, null != undefined].join()", "true,true,true,false"),
        ("[null == 0, undefined == '', null == false, ({}) == null, null == 'null'].join()", "false,false,false,false,false"),
        ("[1 == '1', '1' == 1, true == 1, 0 == '', '0' == false].join()", "true,true,true,true,true"),
        ("[NaN == NaN, 0 == -0, 'a' == 'a', 'a' != 'b', true == true, false != true].join()", "false,true,true,true,true,true"),
        ("(function () { var o = {}, p = {}; return [o == o, o == p, o != p].join(); })()", "true,false,true"),
        ("[({ valueOf() { return 3; } }) == 3, ({ toString() { return 'x'; } }) == 'x', [1] == 1].join()", "true,true,true"),
        ("[1n == 1, 1n == '1', Symbol.iterator == Symbol.iterator].join()", "true,true,true"),
    ]);
}

#[test]
fn dictionary_objects_and_weak_maps() {
    check(&[
        // Past 32 keys and after deletes (dictionary mode); caches must see changes.
        ("(function () { var o = {}; for (var i = 0; i < 40; i++) o['k' + i] = i; var s = 0; for (var r = 0; r < 4; r++) { s += o.k5; if (r == 1) o.k5 = 100; } return s; })()", "210"),
        ("(function () { var o = {}; for (var i = 0; i < 40; i++) o['k' + i] = i; var s = ''; for (var r = 0; r < 4; r++) { s += o.k7 + ','; if (r == 1) delete o.k7; } return s; })()", "7,7,undefined,undefined,"),
        ("(function () { var o = { a: 1, b: 2 }; delete o.a; var s = 0; for (var r = 0; r < 4; r++) { s += o.b; if (r == 1) o.b = 10; } return s; })()", "24"),
        ("(function () { var p = {}; for (var i = 0; i < 40; i++) p['k' + i] = i; var c = Object.create(p), s = 0; for (var r = 0; r < 4; r++) { s += c.k3; if (r == 1) p.k3 = 30; } return s; })()", "66"),
        // WeakMap and WeakSet entries survive collections while their keys live.
        ("(function () { var wm = new WeakMap(), ks = []; for (var i = 0; i < 100; i++) { var k = {}; ks.push(k); wm.set(k, { v: i }); } for (var r = 0; r < 50; r++) { var junk = []; for (var j = 0; j < 2000; j++) junk.push({ j: j }); } var s = 0; for (var i = 0; i < 100; i++) s += wm.get(ks[i]).v; return s; })()", "4950"),
        ("(function () { var ws = new WeakSet(), k = {}; ws.add(k); for (var r = 0; r < 50; r++) { var junk = []; for (var j = 0; j < 2000; j++) junk.push([j]); } return ws.has(k) + ',' + ws.has({}); })()", "true,false"),
    ]);
}

/// Found in review: page scripts that used to panic or overflow the stack.
#[test]
fn hostile_inputs_fail_cleanly() {
    check(&[
        // valueOf shortens the array while splice's arguments are converted.
        ("(function () { var a = [1, 2, 3, 4, 5]; var r = a.splice(0, { valueOf() { a.length = 0; return 5; } }); return r.length + ':' + a.length; })()", "5:0"),
    ]);
    let deep = format!("1{}", "**1".repeat(100_000));
    let mut rt = runtime();
    assert!(rt.eval(&deep, "deep.js").is_err());
}

/// Plain RegExps skip the flags getters and the match arrays in test, match
/// and replace; anything a script changed must still be honoured.
#[test]
fn regexp_builtin_shortcuts() {
    check(&[
        // Built-in flags in the getter's order, whatever order they were given in.
        ("new RegExp('a', 'yigmsd').flags", "dgimsy"),
        ("/a/v.flags", "v"),
        // A getter replaced on RegExp.prototype is still read (flags, then sticky).
        ("(function () { var d = Object.getOwnPropertyDescriptor(RegExp.prototype, 'flags'); Object.defineProperty(RegExp.prototype, 'flags', { configurable: true, get() { return ''; } }); try { return 'aa'.replace(/a/g, 'b') + /a/g.flags; } finally { Object.defineProperty(RegExp.prototype, 'flags', d); } })()", "ba"),
        ("(function () { var d = Object.getOwnPropertyDescriptor(RegExp.prototype, 'sticky'); Object.defineProperty(RegExp.prototype, 'sticky', { configurable: true, get() { return true; } }); try { return /a/g.flags; } finally { Object.defineProperty(RegExp.prototype, 'sticky', d); } })()", "gy"),
        // A user-defined exec is called and its results used.
        ("(function () { var r = /a/g, n = 0; r.exec = function (s) { return n++ < 2 ? { 0: 'x', index: n, length: 1 } : null; }; return 'abcd'.replace(r, '-') + n; })()", "a--d3"),
        // Named groups reach a replacer function and $<name> substitutions.
        ("'2024-05'.replace(/(?<y>\\d+)-(?<m>\\d+)/, (...a) => a[a.length - 1].m + '/' + a[a.length - 1].y)", "05/2024"),
        ("'2024-05'.replace(/(?<y>\\d+)-(?<m>\\d+)/, '$<m>/$<y>')", "05/2024"),
        // Empty matches advance lastIndex (by code point with u); match collects all.
        ("'abc'.replace(/x*/g, '-')", "-a-b-c-"),
        ("'a\\u{1F600}b'.replace(/(?:)/gu, '-').length", "8"),
        ("'aXbX'.match(/x/gi).join()", "X,X"),
        ("'abc'.match(/x*/g).length", "4"),
        // lastIndex: sticky test, global replace resets it.
        ("(function () { var r = /a/y; r.lastIndex = 1; return [r.test('ba'), r.lastIndex, r.test('ba'), r.lastIndex].join(); })()", "true,2,false,0"),
        ("(function () { var r = /a/g; r.lastIndex = 5; var x = 'aaa'.replace(r, 'b'); return x + r.lastIndex; })()", "bbb0"),
        // Captures that did not participate, and the replacer's arguments.
        ("'abc'.replace(/(b)|(z)/, '[$1$2]')", "a[b]c"),
        ("'abc'.replace(/(b)|(z)/, function (m, p1, p2, pos, s) { return [m, p1, p2, pos, s].join('|'); })", "ab|b||1|abcc"),
        // A read-only lastIndex makes a global replace throw.
        ("(function () { var r = /b/g; Object.defineProperty(r, 'lastIndex', { writable: false, value: 0 }); try { 'abc'.replace(r, 'x'); return 'no error'; } catch (e) { return e.name; } })()", "TypeError"),
    ]);
}

#[test]
fn method_call_via_script_getter_inline_cache() {
    run(r#"
        var proto = {};
        var calls = 0;
        Object.defineProperty(proto, 'greet', {
            get: function () {
                calls++;
                return function (x) { return this.tag + ':' + x; };
            },
            configurable: true,
        });
        function runMethod(o, x) { return o.greet(x); }
        var a = Object.create(proto);
        a.tag = 'A';
        // 1st call misses the IC and populates it; 2nd+ calls hit the accessor IC
        // and must still push `this` above the resolved callee.
        assertEq(runMethod(a, 1), 'A:1');
        assertEq(runMethod(a, 2), 'A:2');
        assertEq(runMethod(a, 3), 'A:3');
        assertEq(calls, 3);
        // Same for an own script getter.
        var b = { tag: 'B', get greet() { return function (x) { return this.tag + '!' + x; }; } };
        assertEq(runMethod(b, 4), 'B!4');
        assertEq(runMethod(b, 5), 'B!5');
    "#);
}

#[test]
fn iterator_fast_paths_and_deopt() {
    run(r#"
        // Pristine Map, Set, String (with surrogate pair), Array.entries() in hot loops.
        const m = new Map([['a', 1], ['b', 2], ['c', 3]]);
        const s = new Set([10, 20, 30]);
        function sumAll() {
            let acc = 0;
            for (const [k, v] of m) acc += k.charCodeAt(0) + v;
            for (const k of m.keys()) acc += k.charCodeAt(0);
            for (const v of m.values()) acc += v;
            for (const x of s) acc += x;
            for (const ch of 'A😀B') acc += ch.codePointAt(0);
            for (const [i, v] of [4, 5, 6].entries()) acc += i + v;
            return acc;
        }
        let expected = sumAll();
        for (let i = 0; i < 60; i++) assertEq(sumAll(), expected);

        // Early break must close Map/Set cursors cleanly without corrupting future iterations.
        for (let i = 0; i < 40; i++) {
            for (const x of s) { if (x === 20) break; }
            for (const [k] of m) { if (k === 'b') break; }
        }
        assertEq(sumAll(), expected);

        // Own [Symbol.iterator] override on a Set instance must bypass pristine fast path.
        const customSet = new Set([1, 2, 3]);
        customSet[Symbol.iterator] = function () {
            let i = 0;
            return { next() { return i < 2 ? { value: 99 + i++, done: false } : { value: undefined, done: true }; } };
        };
        assertEq([...customSet].join(','), '99,100');

        // Prototype .next override on MapIteratorPrototype must be observed.
        const mapIterProto = Object.getPrototypeOf(m[Symbol.iterator]());
        const origNext = mapIterProto.next;
        let customHits = 0;
        mapIterProto.next = function () {
            customHits++;
            return origNext.call(this);
        };
        const out = [];
        for (const [k, v] of m) out.push(k + v);
        mapIterProto.next = origNext;
        assertEq(out.join(','), 'a1,b2,c3');
        assertEq(customHits, 4);

        // Hot function with `for..of` + `try/catch` + throw inside `for..of` must run
        // in baseline JIT and invoke iterator `return()` on abrupt throw completion.
        function hotTryForOf(iterable, throwAt) {
            let sum = 0;
            try {
                for (const v of iterable) {
                    if (v === throwAt) throw new Error('stop:' + v);
                    sum += v;
                }
            } catch (e) {
                return sum + ':' + e.message;
            }
            return String(sum);
        }
        for (let i = 0; i < 80; i++) assertEq(hotTryForOf([1, 2, 3, 4], -1), '10');
        let closed = 0;
        const closable = {
            [Symbol.iterator]() {
                let n = 0;
                return {
                    next() { return n < 5 ? { value: ++n, done: false } : { value: undefined, done: true }; },
                    return() { closed++; return { value: undefined, done: true }; },
                };
            },
        };
        assertEq(hotTryForOf(closable, 3), '3:stop:3');
        assertEq(closed, 1);
    "#);
}

#[test]
fn jit_equality_typeof_instanceof_in_and_finally() {
    run(r#"
        class Base {}
        class Derived extends Base {}
        const d = new Derived();
        const obj = { a: 1, b: undefined };
        const evil = { valueOf() { return 42; } };

        function hotOps(x, y, o, ctor, key, shouldThrow) {
            let acc = 0;
            if (x === y) acc += 1;
            if (x !== y) acc += 2;
            if (x == y) acc += 4;
            if (x != y) acc += 8;
            if (typeof x === 'string') acc += 16;
            if (typeof x === 'object') acc += 32;
            if (o instanceof ctor) acc += 64;
            if (key in o) acc += 128;
            let fin = 0;
            try {
                if (shouldThrow) throw 'boom';
                acc += 256;
            } finally {
                fin = 512;
            }
            return acc + fin;
        }

        // Warm past baseline JIT threshold across mixed types (numbers, strings, null, objects).
        for (let i = 0; i < 80; i++) {
            assertEq(hotOps(10, 10, d, Base, 'a', false), 1 + 4 + 64 + 256 + 512);
            assertEq(hotOps('div', 'div', obj, Object, 'a', false), 1 + 4 + 16 + 64 + 128 + 256 + 512);
            assertEq(hotOps('div', 'span', obj, Object, 'b', false), 2 + 8 + 16 + 64 + 128 + 256 + 512);
            assertEq(hotOps(null, undefined, obj, Base, 'c', false), 2 + 4 + 32 + 256 + 512);
            assertEq(hotOps(null, 'x', obj, Object, 'a', false), 2 + 8 + 32 + 64 + 128 + 256 + 512);
            assertEq(hotOps(evil, 42, d, Derived, 'x', false), 2 + 4 + 32 + 64 + 256 + 512);
        }

        // Verify throw propagation through JIT PushFinally/EndFinally.
        let caught = '';
        let finallyRan = false;
        function hotThrowFinally(flag) {
            try {
                try {
                    if (flag) throw new Error('fin-err');
                    return 'ok';
                } finally {
                    finallyRan = true;
                }
            } catch (e) {
                caught = e.message;
                return 'caught';
            }
        }
        for (let i = 0; i < 80; i++) assertEq(hotThrowFinally(false), 'ok');
        finallyRan = false;
        assertEq(hotThrowFinally(true), 'caught');
        assertEq(finallyRan, true);
        assertEq(caught, 'fin-err');

        // Verify `in` on non-object throws TypeError in JIT.
        function hotIn(k, target) { return k in target; }
        for (let i = 0; i < 80; i++) assertEq(hotIn('a', obj), true);
        let inErr = '';
        try { hotIn('a', 123); } catch (e) { inErr = e.name; }
        assertEq(inErr, 'TypeError');

        // Verify nullish coalescing, optional chaining, default args, captured-local props,
        // PushEnv/PopEnv, destructuring (IterValue), and JumpIfNotCmp on strings/objects in JIT.
        const capturedObj = { tag: 'div', len: 3 };
        function hotCapturedAndNullish(a = 7, b, pair) {
            const [p0, p1] = pair;
            let res = (b ?? a) + p0 + p1;
            if (capturedObj.tag === 'div') res += capturedObj.len;
            if (b?.x === 5) res += 100;
            {
                let inner = res;
                const fn = () => inner;
                res = fn();
            }
            return res;
        }
        for (let i = 0; i < 80; i++) {
            assertEq(hotCapturedAndNullish(undefined, null, [1, 2]), 7 + 1 + 2 + 3);
            assertEq(hotCapturedAndNullish(4, { x: 5 }, [10, 20]), '[object Object]10203100');
            assertEq(hotCapturedAndNullish(4, 10, [1, 2]), 10 + 1 + 2 + 3);
        }
    "#);
}

#[test]
fn setter_inline_caches_and_jit_accessors() {
    run(r#"
        class Base {
            constructor() { this._val = 0; this._log = 0; }
            get val() { return this._val; }
            set val(v) {
                if (v < 0) throw new RangeError('neg');
                this._val = v * 2;
                this._log++;
            }
        }
        class Mid extends Base {}
        class Leaf extends Mid {}

        function setDirect(o, v) { o.val = v; }
        function setDeep(o, v) { o.val = v; }
        function readVal(o) { return o.val; }

        const b = new Base();
        const l = new Leaf();
        for (let i = 0; i < 100; i++) {
            setDirect(b, i);
            setDeep(l, i + 1);
            assertEq(readVal(b), i * 2);
            assertEq(readVal(l), (i + 1) * 2);
        }
        assertEq(b._log, 100);
        assertEq(l._log, 100);

        // Throwing inside a hot JIT setter must propagate cleanly.
        let errName = '';
        try { setDirect(b, -1); } catch (e) { errName = e.name; }
        assertEq(errName, 'RangeError');

        // Redefining the prototype setter must invalidate the setter IC.
        Object.defineProperty(Base.prototype, 'val', {
            configurable: true,
            get() { return this._val; },
            set(v) { this._val = v * 10; },
        });
        setDirect(b, 7);
        setDeep(l, 8);
        assertEq(b._val, 70);
        assertEq(l._val, 80);

        // Shadowing on an intermediate prototype must invalidate deep setter IC.
        Object.defineProperty(Mid.prototype, 'val', {
            configurable: true,
            get() { return this._val; },
            set(v) { this._val = v + 1000; },
        });
        setDeep(l, 5);
        assertEq(l._val, 1005);

        // Re-linking prototype with setPrototypeOf must invalidate setter IC.
        const alt = {};
        Object.defineProperty(alt, 'val', { set(v) { this._val = -v; } });
        Object.setPrototypeOf(b, alt);
        setDirect(b, 9);
        assertEq(b._val, -9);

        // Verify RestArgs, Array.prototype.slice fast path, ArraySpread, and CallSpread in JIT.
        function sumFour(a, b, c, d) { return a * 1000 + b * 100 + c * 10 + d; }
        function forward(...args) { return sumFour(1, ...args.slice(0, 3)); }
        for (let i = 0; i < 80; i++) {
            assertEq(forward(2, 3, 4, 5), 1234);
            assertEq(Math.max(1, ...[4, 9, 2].slice(0, 2)), 9);
        }
    "#);
}
