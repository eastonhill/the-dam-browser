//! Language semantics: scoping, functions, classes, control flow, generators, async.

mod common;
use common::{check, eval, eval_log, run};

#[test]
fn literals_and_operators() {
    check(&[
        ("1 + 2 * 3", "7"),
        ("(1 + 2) * 3", "9"),
        ("2 ** 3 ** 2", "512"),
        ("(-2) ** 2", "4"),
        ("7 % 3 + -7 % 3", "0"),
        ("5 / 2 | 0", "2"),
        ("1 << 31", "-2147483648"),
        ("-1 >>> 0", "4294967295"),
        ("-1 >> 1", "-1"),
        ("~5", "-6"),
        ("0x10 + 0o10 + 0b10 + 1_000", "1026"),
        ("10n ** 2n + 0xFFn", "355"),
        ("010", "8"),
        (".5 + 5.", "5.5"),
        ("1e3", "1000"),
        ("'a' + 1 + 2", "a12"),
        ("1 + 2 + 'a'", "3a"),
        ("'3' * '4'", "12"),
        ("'b' > 'a'", "true"),
        ("'10' < '9'", "true"),
        ("10 < 9", "false"),
        ("null ?? 'd'", "d"),
        ("0 ?? 'd'", "0"),
        ("0 || 'd'", "d"),
        ("1 && 2", "2"),
        ("typeof null + typeof undefined + typeof (()=>1) + typeof 1 + typeof '' + typeof Symbol() + typeof {}", "objectundefinedfunctionnumberstringsymbolobject"),
        ("typeof notDefinedAnywhere", "undefined"),
        ("void 0", "undefined"),
        ("1, 2, 3", "3"),
        ("var a = 1; a += 2; a *= 3; a **= 2; a", "81"),
        ("var a = null; a ??= 5; a ||= 6; a &&= 7; a", "7"),
        ("var i = 1; [i++, i, ++i, i--, --i].join()", "1,2,3,3,1"),
        ("var o = {n: 1}; [o.n++, ++o.n, o['n']--, o.n].join()", "1,3,3,2"),
        ("var s = '5'; s++; typeof s + s", "number6"),
        ("'\\x41\\u0042\\u{43}\\n'.length", "4"),
        ("'a\\\nb'", "ab"),
        ("`x${1 + 1}y${'z'}`", "x2yz"),
        ("`a\nb`.length", "3"),
        ("String.raw`a\\n${1}`", "a\\n1"),
        ("(function(s, ...v){ return s.raw.join('|') + s.length + v.join() })`a${1}b${2}c`", "a|b|c31,2"),
        ("/a+/.test('caat')", "true"),
        ("4 / 2 / 1", "2"),
        ("var a = 4, b = 2, g = 1; a /b/ g", "2"),
        ("NaN === NaN", "false"),
        ("0 === -0", "true"),
        ("-0", "-0"),
        ("1 / (0 * -1)", "-Infinity"),
    ]);
}

#[test]
fn equality_and_coercion() {
    check(&[
        ("null == undefined", "true"),
        ("null == 0", "false"),
        ("'' == 0", "true"),
        ("'1' == 1", "true"),
        ("true == 1", "true"),
        ("true == '1'", "true"),
        ("[] == ''", "true"),
        ("[1,2] == '1,2'", "true"),
        ("({}) == '[object Object]'", "true"),
        ("[] + []", ""),
        ("[] + {}", "[object Object]"),
        ("1 + null", "1"),
        ("1 + undefined", "NaN"),
        ("'5' - 2", "3"),
        ("'5' + 2", "52"),
        ("+'  12  '", "12"),
        ("+'0x1f'", "31"),
        ("+'1e3'", "1000"),
        ("+''", "0"),
        ("+'abc'", "NaN"),
        ("+[]", "0"),
        ("+[5]", "5"),
        ("+{}", "NaN"),
        ("+true", "1"),
        ("!!'0' + '' + !!''+ !!NaN + !![]", "truefalsefalsetrue"),
        ("var o = {valueOf(){return 42}, toString(){return 'x'}}; [o + 1, `${o}`, o * 2].join()", "43,x,84"),
        ("var o = {[Symbol.toPrimitive](h){return h}}; [`${o}`, o + '', +o].join()", "string,default,NaN"),
        ("var d = new Date(0); typeof (d + 1)", "string"),
        ("Symbol() + ''", "TypeError: Cannot convert a Symbol value to a string"),
        ("null instanceof Object", "false"),
        ("[] instanceof Array && [] instanceof Object", "true"),
        ("'x' in {x: 1}", "true"),
        ("1 in [5, 6]", "true"),
        ("2 in [5, 6]", "false"),
        ("'a' in 'abc'", "TypeError: Cannot use 'in' operator to search for 'a' in abc"),
    ]);
}

#[test]
fn number_formatting() {
    check(&[
        ("0.1 + 0.2", "0.30000000000000004"),
        ("1e21", "1e+21"),
        ("1e-7", "1e-7"),
        ("123456789012345680000", "123456789012345680000"),
        ("0.000001", "0.000001"),
        ("1/3", "0.3333333333333333"),
        ("(255).toString(16)", "ff"),
        ("(255).toString(2)", "11111111"),
        ("(-255).toString(36)", "-73"),
        ("(0.5).toString(2)", "0.1"),
        ("(1.005).toFixed(2)", "1.00"),
        ("(1.45).toFixed(1)", "1.4"),
        ("(0.5).toFixed(0)", "1"),
        ("(2.5).toFixed(0)", "3"),
        ("(1234.5678).toFixed(2)", "1234.57"),
        ("(0).toFixed(2)", "0.00"),
        ("(-1.5).toFixed(0)", "-2"),
        ("(1e21).toFixed(2)", "1e+21"),
        ("(123.456).toPrecision(4)", "123.5"),
        ("(0.00001).toPrecision(1)", "0.00001"),
        ("(1234567).toPrecision(2)", "1.2e+6"),
        ("(123.456).toExponential(2)", "1.23e+2"),
        ("(0).toExponential()", "0e+0"),
        ("5e-324", "5e-324"),
        ("1.7976931348623157e308", "1.7976931348623157e+308"),
        ("100 .toString()", "100"),
        ("parseInt('42px') + parseInt('0x1f') + parseInt('101', 2)", "78"),
        ("parseInt('abc')", "NaN"),
        ("parseFloat('3.14abc') + parseFloat('.5') + parseFloat('-1e2x')", "-96.36"),
        ("Number('12px')", "NaN"),
        ("Number('') + Number(' 12 ') + Number(null) + Number(true)", "13"),
        ("Number.MAX_SAFE_INTEGER", "9007199254740991"),
        ("9007199254740993", "9007199254740992"),
        ("0.1 * 3", "0.30000000000000004"),
        ("Number.isInteger(5.0) && !Number.isInteger(5.1) && Number.isSafeInteger(2**53 - 1) && !Number.isSafeInteger(2**53)", "true"),
        ("[Math.round(2.5), Math.round(-2.5), Math.round(0.49999999999999994), Math.max(), Math.min(1, '2'), Math.hypot(3, 4), Math.sign(-3), Math.trunc(-4.7), Math.cbrt(27), Math.clz32(1), Math.fround(5.5), Math.imul(0xffffffff, 5)].join()", "3,-2,0,-Infinity,1,5,-1,-4,3,31,5.5,-5"),
    ]);
}

#[test]
fn var_let_const_scoping() {
    check(&[
        ("var x = 1; { var x = 2 } x", "2"),
        ("let x = 1; { let x = 2 } x", "1"),
        ("typeof hoisted; var hoisted = 1; function f(){ return typeof h2; var h2 } f()", "undefined"),
        ("f(); function f(){ return 1 } f()", "1"),
        ("{ x; let x = 1 }", "ReferenceError: Cannot access 'x' before initialization"),
        ("function f(){ return x } let x = 5; f()", "5"),
        ("function f(){ return x } var r; try { f() } catch (e) { r = e.name } let x; r", "ReferenceError"),
        ("const c = 1; c = 2", "TypeError: Assignment to constant variable."),
        ("const o = {a: 1}; o.a = 2; o.a", "2"),
        ("let a = 1; let a = 2", "SyntaxError: Identifier 'a' has already been declared"),
        ("var fs = []; for (let i = 0; i < 3; i++) fs.push(() => i); fs.map(f => f()).join()", "0,1,2"),
        ("var fs = []; for (var i = 0; i < 3; i++) fs.push(() => i); fs.map(f => f()).join()", "3,3,3"),
        ("var fs = []; for (let i = 0; i < 3; i++) { fs.push(() => i); i++ } fs.map(f => f()).join()", "1,3"),
        ("var fs = []; for (const k in {a: 1, b: 2}) fs.push(() => k); fs.map(f => f()).join()", "a,b"),
        ("var fs = []; for (const v of [7, 8]) fs.push(() => v); fs.map(f => f()).join()", "7,8"),
        ("x = 5; x", "5"),
        ("'use strict'; undeclared = 5", "ReferenceError: undeclared is not defined"),
        ("undeclaredRead", "ReferenceError: undeclaredRead is not defined"),
        ("function f(){ 'use strict'; return this } f() === undefined", "true"),
        ("function f(){ return this } f() === globalThis", "true"),
        ("function outer(){ var a = 1; function inner(){ return a++ } return [inner(), inner(), a] } outer().join()", "1,2,3"),
        ("var a = 1; function f(){ var a = 2; return g() } function g(){ return a } f()", "1"),
        ("{ function inBlock(){ return 1 } } typeof inBlock", "function"),
        ("switch (1) { case 1: let z = 5; var r = z } r", "5"),
        ("try { throw 1 } catch (e) { var fromCatch = e } fromCatch", "1"),
        ("var e = 'outer'; try { throw 'inner' } catch (e) { } e", "outer"),
        ("globalThis.gv = 3; gv + this.gv + (typeof window)", "6undefined"),
        ("var gvar = 1; let glet = 2; [globalThis.gvar, globalThis.glet].join()", "1,"),
        ("delete globalThis.undefined", "false"),
        ("var keep = 1; delete keep", "false"),
        ("(function(){ return typeof arguments })()", "object"),
        ("typeof arguments", "undefined"),
        // A lexical `arguments` in the body replaces the arguments object
        // (§10.2.11 step 18); WPT's canvas-tests.js declares one.
        ("(function(){ const arguments = [1, 2]; return arguments.length })(9, 9, 9)", "2"),
        ("(function(){ let arguments; arguments = 5; return arguments })()", "5"),
        ("(function(){ class arguments {} return typeof arguments })(1)", "function"),
        ("(function(a){ { let arguments = 1 } return arguments[0] })(7)", "7"),
        ("(function(a = 1){ let arguments = 3; return arguments })()", "3"),
        ("(function(){ let arguments; var arguments })", "SyntaxError: Identifier 'arguments' has already been declared"),
    ]);
}

#[test]
fn functions_and_closures() {
    check(&[
        ("function f(a, b = a + 1, ...rest) { return [a, b, rest.length].join() } f(1) + ';' + f(1, 5, 6, 7) + ';' + f.length", "1,2,0;1,5,2;1"),
        ("function f(a, b) { return arguments.length + ':' + arguments[1] } f(1) + f(1, 2, 3)", "1:undefined3:2"),
        ("(function(){ return Array.prototype.slice.call(arguments, 1).join() })(1, 2, 3)", "2,3"),
        // Legacy f.caller / f.arguments: null on sloppy functions, TypeError elsewhere.
        ("function f() { return [f.caller, f.arguments].join() + typeof arguments.callee } f.caller = 1; f()", ",function"),
        ("(function() { 'use strict'; return function() {} })().caller", "TypeError: 'caller', 'callee', and 'arguments' properties may not be accessed on strict mode functions or the arguments objects for calls to them"),
        ("(() => {}).arguments", "TypeError: 'caller', 'callee', and 'arguments' properties may not be accessed on strict mode functions or the arguments objects for calls to them"),
        ("(class {}).caller", "TypeError: 'caller', 'callee', and 'arguments' properties may not be accessed on strict mode functions or the arguments objects for calls to them"),
        ("var f = function fact(n) { return n <= 1 ? 1 : n * fact(n - 1) }; f(5)", "120"),
        ("var f = function g() { g = 1; return typeof g }; f()", "function"),
        ("var add = a => b => a + b; add(2)(3)", "5"),
        ("var o = { v: 1, f() { return (() => this.v)() } }; o.f()", "1"),
        ("var o = { v: 1, f: function() { return function() { return this === globalThis }() } }; o.f()", "true"),
        ("function F() { this.a = 1 } F.prototype.g = function() { return this.a }; new F().g()", "1"),
        ("function F() { return {x: 1} } new F().x", "1"),
        ("function F() { this.y = 2; return 5 } new F().y", "2"),
        ("function F() { return new.target === F } [F(), new F() instanceof F].join()", "false,true"),
        ("function f() { return this.v } [f.call({v: 1}), f.apply({v: 2}, []), f.bind({v: 3})()].join()", "1,2,3"),
        ("function f(a, b, c) { return [this.x, a, b, c].join() } var g = f.bind({x: 0}, 1); g(2, 3) + '|' + g.length + '|' + g.name", "0,1,2,3|2|bound f"),
        ("function F(a) { this.a = a } var B = F.bind(null, 7); new B().a + '' + (new B() instanceof F)", "7true"),
        ("(function(a, a2){ 'use strict'; a = 5; return arguments[0] })(1)", "1"),
        ("var f = function(){}; var g = () => {}; var o = {h(){}, ['k' + 1]: function(){}}; [f.name, g.name, o.h.name, o.k1.name, (class Q{}).name, (function(){}).name].join()", "f,g,h,k1,Q,"),
        ("function f(x) { return x }; f.toString()", "function f(x) { return x }"),
        ("Math.max.toString().includes('[native code]')", "true"),
        ("(function f(n) { return n === 0 ? 'done' : f(n - 1) })(5000)", "done"),
        ("(function f() { return f() })()", "RangeError: Maximum call stack size exceeded"),
        ("var count = 0; function r() { count++; r() } try { r() } catch (e) {} count > 1000", "true"),
        ("new Function('a', 'b', 'return a * b')(6, 7)", "42"),
        ("new Function('return this')() === globalThis", "true"),
        ("(0, eval)('var ev = 4; ev * 2') + ev", "12"),
        ("eval('1 + 1')", "2"),
        ("eval(5)", "5"),
        ("var getter = { get x() { return 7 }, set x(v) { this._x = v } }; getter.x = 3; getter.x + getter._x", "10"),
        ("function d({a, b: [c, d = 4]}, [e] = [9]) { return [a, c, d, e].join() } d({a: 1, b: [2]})", "1,2,4,9"),
        ("var f = (a, b) => { return a + b }; var g = async x => x; var h = x => ({v: x}); f(1, 2) + h(3).v", "6"),
        ("(() => {})()", "undefined"),
        ("(function(){ return (() => arguments[0])() })(8)", "8"),
        ("null()", "TypeError: null is not a function"),
        ("var o = {}; o.missing()", "TypeError: o.missing is not a function"),
        ("new (class { constructor() { this.v = new.target.name } })().v", ""),
    ]);
}

#[test]
fn objects_and_properties() {
    check(&[
        ("var k = 'x'; var o = {a: 1, 'b c': 2, [k + 1]: 3, 4: 4, k}; Object.keys(o).join()", "4,a,b c,x1,k"),
        ("var o = {b: 1, 2: 1, a: 1, 1: 1, [Symbol()]: 1, '-1': 1, '01': 1}; Object.keys(o).join()", "1,2,b,a,-1,01"),
        ("var o = {a: 1, ...{b: 2, a: 3}, ...null, ...'hi'}; JSON.stringify(o)", "{\"0\":\"h\",\"1\":\"i\",\"a\":3,\"b\":2}"),
        ("var o = {__proto__: {inherited: 1}, own: 2}; var ks = []; for (var k in o) ks.push(k); ks.join() + Object.keys(o)", "own,inheritedown"),
        ("var o = {a: 1}; delete o.a; 'a' in o", "false"),
        ("var o = {}; Object.defineProperty(o, 'x', {value: 1}); o.x = 2; delete o.x; o.x + ',' + Object.keys(o).length", "1,0"),
        ("'use strict'; var o = Object.freeze({a: 1}); o.a = 2", "TypeError: Cannot assign to read only property 'a'"),
        ("var o = Object.freeze({a: {b: 1}}); o.a.b = 2; o.c = 1; o.a.b + ',' + o.c + ',' + Object.isFrozen(o)", "2,undefined,true"),
        ("var o = Object.seal({a: 1}); o.a = 2; delete o.a; o.b = 1; JSON.stringify(o) + Object.isSealed(o)", "{\"a\":2}true"),
        ("var p = {get v() { return this.n * 2 }}; var c = Object.create(p); c.n = 4; c.v", "8"),
        ("var hits = []; var p = {set v(x) { hits.push(this === c) }}; var c = Object.create(p); c.v = 1; hits + ',' + c.hasOwnProperty('v')", "true,false"),
        ("var p = {}; Object.defineProperty(p, 'ro', {value: 1, writable: false}); var c = Object.create(p); c.ro = 2; c.ro + ',' + c.hasOwnProperty('ro')", "1,false"),
        ("var o = Object.create(null); o.x = 1; typeof o.toString + Object.getPrototypeOf(o)", "undefinednull"),
        ("var d = Object.getOwnPropertyDescriptor({get a() { return 1 }}, 'a'); typeof d.get + d.set + d.enumerable + d.configurable", "functionundefinedtruetrue"),
        ("JSON.stringify(Object.getOwnPropertyDescriptor([1], 'length'))", "{\"value\":1,\"writable\":true,\"enumerable\":false,\"configurable\":false}"),
        ("JSON.stringify(Object.entries({a: 1, b: [2]}))", "[[\"a\",1],[\"b\",[2]]]"),
        ("JSON.stringify(Object.fromEntries(new Map([['a', 1], ['b', 2]])))", "{\"a\":1,\"b\":2}"),
        ("JSON.stringify(Object.assign({a: 1}, {b: 2}, null, {a: 3}))", "{\"a\":3,\"b\":2}"),
        ("Object.is(NaN, NaN) + ',' + Object.is(0, -0) + ',' + Object.is('a', 'a')", "true,false,true"),
        ("Object.getOwnPropertyNames('ab').join()", "0,1,length"),
        ("var s = Symbol('d'); var o = {[s]: 1}; Object.getOwnPropertySymbols(o)[0] === s && o[s] === 1 && s.toString() === 'Symbol(d)' && s.description === 'd'", "true"),
        ("Symbol.for('k') === Symbol.for('k') && Symbol('k') !== Symbol('k') && Symbol.keyFor(Symbol.for('k')) === 'k'", "true"),
        ("Object.prototype.toString.call([]) + Object.prototype.toString.call(null) + Object.prototype.toString.call(function(){}) + Object.prototype.toString.call(new Date(0)) + Object.prototype.toString.call(/x/)", "[object Array][object Null][object Function][object Date][object RegExp]"),
        ("var o = {[Symbol.toStringTag]: 'Custom'}; String(o)", "[object Custom]"),
        ("var o = {a: 1}; o?.a + (o?.b?.c ?? 'none') + (null)?.x + o.f?.() + o?.['a']", "1noneundefinedundefined1"),
        ("var n = null; var called = 0; n?.[called++]; n?.f(called++); called", "0"),
        ("var o = {x: 1}; with (o) { x = 2; var y = x + 1 } o.x + ',' + y", "2,3"),
        ("var a = [1, 2]; a.foo = 'x'; var ks = []; for (var k in a) ks.push(k); ks.join()", "0,1,foo"),
        ("var o = {a: 1, b: 2, c: 3}; var ks = []; for (var k in o) { ks.push(k); delete o.b } ks.join()", "a,c"),
        ("Object.keys('abc').join() + Object.values({a: 1, b: 2}).join()", "0,1,21,2"),
        ("var o = {}; o.__proto__ = Array.prototype; o instanceof Array", "true"),
        ("var o = {get ['computed' + 1]() { return 5 }}; o.computed1", "5"),
        ("var obj = {toString() { return 'key' }}; var o = {[obj]: 1}; Object.keys(o)[0]", "key"),
        ("var o = {}; o[1.0] = 'a'; o['1'] + o[1]", "aa"),
    ]);
}

#[test]
fn destructuring_and_spread() {
    check(&[
        ("var [a, , b = 5, ...c] = [1, 2, undefined, 4, 5]; [a, b, c].join('|')", "1|5|4,5"),
        ("var {a, b: {c = 3, ...d} = {}, ...e} = {a: 1, b: {x: 9}, y: 2, z: 3}; JSON.stringify([a, c, d, e])", "[1,3,{\"x\":9},{\"y\":2,\"z\":3}]"),
        ("var a = 1, b = 2; [a, b] = [b, a]; a + ',' + b", "2,1"),
        ("var o = {}; [o.x, o['y']] = [1, 2]; ({z: o.z} = {z: 3}); JSON.stringify(o)", "{\"x\":1,\"y\":2,\"z\":3}"),
        ("var calls = []; function d(n) { calls.push(n); return n } var {a = d(1), b = d(2)} = {a: 0}; calls.join() + a + b", "202"),
        ("var {length} = 'hello'; length", "5"),
        ("var [x, y] = 'ab'; x + y", "ab"),
        ("var [a] = new Set([7]); var [[k, v]] = new Map([['key', 'val']]); a + k + v", "7keyval"),
        ("var {a} = null", "TypeError: Cannot destructure 'null' as it is null."),
        ("var [a] = {}", "TypeError: #<Object> is not iterable"),
        ("var key = 'dyn'; var {[key]: v} = {dyn: 4}; v", "4"),
        ("function f({a, b} = {a: 1, b: 2}) { return a + b } f() + f({a: 5, b: 5})", "13"),
        ("Math.max(...[1, 5, 3], ...new Set([9]))", "9"),
        ("[...'héy', ...[1, 2]].length", "5"),
        ("[...'a𝒳b'].length + ',' + 'a𝒳b'.length", "3,4"),
        ("var a = [1, 2]; var b = [0, ...a, 3]; b.join() + a.concat([3], 4).join()", "0,1,2,31,2,3,4"),
        ("var closed = false; var it = {[Symbol.iterator]() { return {next() { return {value: 1, done: false} }, return() { closed = true; return {} }} }}; var [first] = it; first + ',' + closed", "1,true"),
        ("var x; ({x = 5} = {}); x", "5"),
        ("for (var [k, v] of Object.entries({a: 1})) var r = k + v; r", "a1"),
        ("for (var {a, b = 2} of [{a: 1}]) var r = a + b; r", "3"),
        ("var r = []; for (var [i, [x, y]] of [[0, [1, 2]]].entries()) r.push(i, x, y); r.join()", "0,0,1,2"),
    ]);
}

#[test]
fn control_flow() {
    check(&[
        ("var r = ''; outer: for (var i = 0; i < 3; i++) { for (var j = 0; j < 3; j++) { if (j == 1) continue outer; if (i == 2) break outer; r += i + '' + j + ' ' } } r", "00 10 "),
        ("var r = 0; blk: { r = 1; break blk; r = 2 } r", "1"),
        ("var r = ''; a: { b: { r += 1; break a; } r += 2 } r", "1"),
        ("var i = 0; do { i++ } while (i < 5); i", "5"),
        ("var i = 0; while (true) { if (++i > 4) break } i", "5"),
        ("var r = ''; for (var i = 0; i < 5; i++) { if (i % 2) continue; r += i } r", "024"),
        ("function f(x) { switch (x) { case 1: return 'one'; case 2: case 3: return 'few'; default: return 'many' } } f(1) + f(2) + f(3) + f(4)", "onefewfewmany"),
        ("var r = ''; switch (2) { default: r += 'd'; case 1: r += '1'; break; case 2: r += '2' } r", "2"),
        ("var r = ''; switch (9) { case 1: r += '1'; default: r += 'd'; case 2: r += '2' } r", "d2"),
        ("var r = ''; switch ('1') { case 1: r = 'num'; break; case '1': r = 'str' } r", "str"),
        ("var r = []; for (var x of [1, 2, 3]) { if (x == 2) continue; r.push(x) } r.join()", "1,3"),
        ("function f() { try { return 'try' } finally { log.push('fin') } } f() + log", "tryfin"),
        ("function f() { try { throw 1 } catch (e) { return 'c' + e } finally { log.push('f') } } f() + log", "c1f"),
        ("function f() { try { return 1 } finally { return 2 } } f()", "2"),
        ("function f() { for (var i = 0; i < 3; i++) { try { if (i == 1) continue; if (i == 2) break; log.push('b' + i) } finally { log.push('f' + i) } } return log.join() } f()", "b0,f0,f1,f2"),
        ("function f() { try { try { throw new Error('in') } finally { log.push(1) } } catch (e) { log.push(e.message) } finally { log.push(2) } return log.join() } f()", "1,in,2"),
        ("function f() { l: try { return 1 } finally { break l } return 2 } f()", "2"),
        ("var r; try { null.x } catch { r = 'no binding' } r", "no binding"),
        ("try { throw {code: 7} } catch ({code}) { code }", "7"),
        ("throw new TypeError('boom')", "TypeError: boom"),
        ("throw 42", "Error: 42"),
        ("function f() { try { throw 1 } finally { log.push('f') } } try { f() } catch (e) { log.push('c' + e) } log.join()", "f,c1"),
        ("var r = 0; for (;;) { if (r++ > 3) break } r", "5"),
        ("var i = 0, j = 10; for (; i < j; i++, j--); i + ',' + j", "5,5"),
        ("if (0) 1; else if ('') 2; else 3", "3"),
        ("var x = 5; x > 3 ? x < 10 ? 'mid' : 'big' : 'small'", "mid"),
        ("var r = []; for (var k in 'ab') r.push(k); for (var k in null) r.push('never'); r.join()", "0,1"),
        ("var n = 0; for (var i = 0; i < 100000; i++) { n += i } n", "4999950000"),
    ]);
}

#[test]
fn asi_and_lexical_details() {
    check(&[
        ("var a = 1\nvar b = 2\na + b", "3"),
        ("var a = 1\n;[1, 2].forEach(function(){})\na", "1"),
        ("function f() { return\n1 } f()", "undefined"),
        ("var a = 1\n++a\na", "2"),
        ("var a = 1, b = 2\na\n++b\nb", "3"),
        ("var x = 1\n/2/ 1\nx", "0.5"),
        ("var a = 5; var r = a\n(function(){})\n", "TypeError: a is not a function"),
        ("var i = 0; i\n++\ni", "1"),
        ("var o = {a: 1,}; var arr = [1, 2,]; arr.length + Object.keys(o).length", "3"),
        ("[, , 1].length + ',' + (0 in [, 1])", "3,false"),
        ("var x = 1 <!-- comment\n; x", "1"),
        ("var x = 2;\n--> comment\nx", "2"),
        ("#!/usr/bin/env node\n3", "3"),
        ("/* multi\nline */ 4 // trailing", "4"),
        ("var \\u0061bc = 5; abc", "5"),
        ("var ünïcödé = 1, $ = 2, _ = 3; ünïcödé + $ + _", "6"),
        ("var let = 1; var yield = 2; var async = 3; var of = 4; var get = 5; var static = 6; let + yield + async + of + get + static", "21"),
        ("({if: 1, class: 2, new: 3}).class", "2"),
        ("var o = {get: 1, set: 2, async: 3, static: 4}; o.get + o.set + o.async + o.static", "10"),
        ("var a = 8\n;/x/g.test('x')", "true"),
        ("var g = 2, x = 8, a = x / 2 / g; a", "2"),
        ("a = 1; b = 2; c = a\n+b\nc", "3"),
        ("let\nx = 5; x", "5"),
        ("1 +\n2", "3"),
        ("(function(){ return /* c */ 7 })()", "7"),
        ("if (true) function declInIf() { return 1 }\ntypeof declInIf", "function"),
        ("'\\u{1F600}'.length + '😀'.codePointAt(0).toString(16)", "21f600"),
        ("1..toString() + 1.5.toFixed(1) + 1 .valueOf()", "11.51"),
        ("var a = [1,2,3]; a\n[0]", "1"),
        ("x = {}\n;(function(){ x.v = 1 })()\nx.v", "1"),
        ("var s = 'a'\n`b`", "TypeError: \"a\" is not a function"),
        ("0\n++\n[0]", "SyntaxError: Invalid left-hand side expression in prefix/postfix operation"),
        ("{}\n[1,2].length", "2"),
        ("var a = 1; { a = 2 } a", "2"),
        ("a: 1", "1"),
        ("({}).x.y", "TypeError: Cannot read properties of undefined (reading 'y')"),
    ]);
}

#[test]
fn syntax_errors_have_positions() {
    let mut rt = common::runtime();
    let e = rt.eval("var a = 1;\nvar b = ;\n", "pos.js").unwrap_err();
    assert_eq!(e.name, "SyntaxError");
    assert_eq!((e.line, e.column), (2, 9));
    assert_eq!(e.file, "pos.js");
    let e = rt.eval("function f() {\n  return (1 + ;\n}", "pos2.js").unwrap_err();
    assert_eq!((e.name.as_str(), e.line), ("SyntaxError", 2));
    let e = rt.eval("\n\n  null.prop", "rt.js").unwrap_err();
    // V8 points at the property name.
    assert_eq!((e.name.as_str(), e.line, e.column), ("TypeError", 3, 8));
    assert!(e.stack.contains("rt.js:3"), "{}", e.stack);
    let e = rt.eval("function thrower() {\n  throw new RangeError('r');\n}\nthrower();", "st.js").unwrap_err();
    assert_eq!((e.name.as_str(), e.message.as_str(), e.line), ("RangeError", "r", 2));
    assert!(e.stack.contains("at thrower (st.js:2"), "{}", e.stack);
    assert!(e.stack.contains("st.js:4"), "{}", e.stack);
    for bad in ["var 1x", "a b", "if (", "x = ", "function(){}", "({a:1", "'unterminated", "/unterminated", "`unterminated", "1 +* 2", "for (;;", "class { }", "let x; let x", "break", "continue", "return 1", "a => { ", "var x = 08n", "x = 1 = 2", "({a}) = 1", "import x from 'y'", "export var x", "new.target", "yield => 1; function* g(){ var yield }", "'use strict'; with (a) {}", "'use strict'; var public", "\\u0000", "@", "a?.b = 1", "async () => await", "class A { constructor(){} constructor(){} }", "function f(a, ...b, c) {}", "({a: 1} = 1)", "for (let x of [], []) ;", "label: label: ;", "try {}", "switch (1) { default: default: }", "(a, b) => { 'use strict'; with (a) {} }", "0++", "x = {a = 1}"] {
        let e = rt.eval(bad, "bad.js").err().unwrap_or_else(|| panic!("no error for {bad:?}"));
        assert_eq!(e.name, "SyntaxError", "{bad:?} gave {e}");
        assert!(e.line >= 1, "{bad:?}");
    }
}

#[test]
fn classes() {
    check(&[
        ("class A { constructor(x) { this.x = x } get double() { return this.x * 2 } set double(v) { this.x = v / 2 } static make(x) { return new this(x) } m() { return 'A' + this.x } } var a = A.make(2); a.double = 10; [a.x, a.double, a.m(), typeof A, Object.keys(a).join()].join('|')", "5|10|A5|function|x"),
        ("class A { m() { return 'a' } } class B extends A { m() { return super.m() + 'b' } } class C extends B { m() { return super.m() + 'c' } } new C().m()", "abc"),
        ("class A { constructor(v) { this.v = v } } class B extends A { constructor() { super(1); this.w = 2 } } var b = new B(); [b.v, b.w, b instanceof A, b instanceof B, B.__proto__ === A, Object.getPrototypeOf(B.prototype) === A.prototype].join()", "1,2,true,true,true,true"),
        ("class A { constructor() { this.args = [...arguments] } } class B extends A {} new B(1, 2).args.join()", "1,2"),
        ("class A {} class B extends A { constructor() { this.x = 1 } } new B()", "ReferenceError: Must call super constructor in derived class before accessing 'this' or returning from derived constructor"),
        ("class A {} class B extends A { constructor() { super(); super() } } new B()", "ReferenceError: Super constructor may only be called once"),
        ("class A {} A()", "TypeError: Class constructor A cannot be invoked without 'new'"),
        ("class A { static s = 1; static #p = 2; f = this.g(); #priv = 3; g() { return 'g' } getPriv() { return this.#priv + A.#p } static has(o) { return #priv in o } } var a = new A(); [A.s, a.f, a.getPriv(), A.has(a), A.has({}), Object.keys(a).join()].join()", "1,g,5,true,false,f"),
        ("class A { #x = 1; static read(o) { return o.#x } } A.read({})", "TypeError: Cannot read private member from an object whose class did not declare it"),
        ("class A { #m() { return 1 } get #g() { return 2 } static #s() { return 3 } t() { return this.#m() + this.#g + A.#s() } } new A().t()", "6"),
        ("class C { static count = 0; static { C.count = 5; C.init = true } } C.count + ',' + C.init", "5,true"),
        ("class A { x = 1; y = this.x + 1; } class B extends A { z = this.y + 1 } var b = new B(); [b.x, b.y, b.z].join()", "1,2,3"),
        ("var hits = []; class A { constructor() { hits.push('A') } } class B extends A { f = hits.push('field'); constructor() { hits.push('pre'); super(); hits.push('post') } } new B(); hits.join()", "pre,A,field,post"),
        ("class A { ['comp' + 'uted']() { return 1 } static ['s' + 1] = 2; [Symbol.iterator]() { return [3][Symbol.iterator]() } } [new A().computed(), A.s1, ...new A()].join()", "1,2,3"),
        ("class A { static m() { return 'sA' } } class B extends A { static m() { return super.m() + 'sB' } } B.m()", "sAsB"),
        ("class MyArr extends Array { sum() { return this.reduce((a, b) => a + b, 0) } } var m = MyArr.from([1, 2, 3]); [m.sum(), m.length, m instanceof MyArr, m.map(x => x * 2) instanceof MyArr, Array.isArray(m)].join()", "6,3,true,true,true"),
        ("class MyErr extends Error { constructor(m) { super(m); this.name = 'MyErr' } } var e = new MyErr('bad'); [e instanceof MyErr, e instanceof Error, e.message, String(e), typeof e.stack].join()", "true,true,bad,MyErr: bad,string"),
        ("class A { constructor() { return {custom: 1} } } class B extends A { constructor() { super(); this.added = 2 } } JSON.stringify(new B())", "{\"custom\":1,\"added\":2}"),
        ("var C = class Named { who() { return Named.name } }; new C().who() + typeof Named", "Namedundefined"),
        ("class A { static get v() { return 1 } } class B extends A {} B.v", "1"),
        ("var o = { m() { return super.toString === Object.prototype.toString } }; o.m()", "true"),
        ("var base = { hi() { return 'base ' + this.n } }; var o = { __proto__: base, n: 1, hi() { return super.hi() + '!' } }; o.hi()", "base 1!"),
        ("class A { m() { return () => super.constructor.name } } class B extends A { m() { return super.m() } } new B().m()()", "Object"),
        ("class A { constructor() { this.f = () => this } } var a = new A(); a.f.call(null) === a", "true"),
        ("class B { constructor() { this.t = new.target.name } } class D extends B {} new D().t", "D"),
        ("class A { toString() { return 'custom' } } `${new A()}`", "custom"),
        ("typeof class {} + (class {}).prototype.constructor.name.length", "function0"),
        ("class A { static x = this.name } A.x", "A"),
        ("class A extends null { static s() { return 1 } } A.s() + String(Object.getPrototypeOf(A.prototype))", "1null"),
        ("function Old() {} Old.prototype.m = function() { return 'old' }; class New extends Old {} new New().m()", "old"),
        ("class A { get x() { return 1 } } var a = new A(); a.x = 5; a.x", "1"),
        ("'use strict'; class A { get x() { return 1 } } new A().x = 5", "TypeError: Cannot assign to read only property 'x'"),
        ("class A { m() {} } Object.getOwnPropertyDescriptor(A.prototype, 'm').enumerable + ',' + Object.keys(A.prototype).length", "false,0"),
        ("class A { 'quoted key'() { return 1 } 42() { return 2 } } var a = new A(); a['quoted key']() + a[42]()", "3"),
        ("class Counter { #n = 0; inc() { this.#n++; return this } get value() { return this.#n } } new Counter().inc().inc().value", "2"),
        ("class A { static #count = 0; static next() { return ++A.#count } } A.next() + A.next()", "3"),
    ]);
}

#[test]
fn getters_setters_inheritance() {
    run(r#"
        var log = [];
        var base = {
            get v() { log.push('get on ' + this.name); return this._v },
            set v(x) { log.push('set on ' + this.name); this._v = x },
            name: 'base'
        };
        var child = Object.create(base);
        child.name = 'child';
        child.v = 5;
        assertEq(child.v, 5);
        assertEq(base._v, undefined);
        assert(child.hasOwnProperty('_v') && !child.hasOwnProperty('v'));
        assertEq(log, ['set on child', 'get on child']);
        // Overriding only the getter hides the inherited setter.
        var half = Object.create(base, { v: { get() { return 'own' }, configurable: true } });
        half.v = 1;
        assertEq(half.v, 'own');
        assertEq(half._v, undefined);
        // defineProperty attribute defaults.
        var o = {};
        Object.defineProperty(o, 'a', { get() { return 1 } });
        var d = Object.getOwnPropertyDescriptor(o, 'a');
        assertEq([d.enumerable, d.configurable, d.set], [false, false, undefined]);
        assertThrows(() => Object.defineProperty(o, 'a', { value: 2 }), TypeError);
        assertThrows(() => Object.defineProperty({}, 'x', { get() {}, value: 1 }), TypeError);
        // Accessors on classes are inherited through the prototype chain.
        class A { get kind() { return 'A:' + this.constructor.name } }
        class B extends A {}
        assertEq(new B().kind, 'A:B');
        class C extends A { get kind() { return 'C>' + super.kind } }
        assertEq(new C().kind, 'C>A:C');
        // Array length is an accessor-like exotic property.
        var arr = [1, 2, 3]; arr.length = 1; assertEq(arr, [1]);
        arr[5] = 6; assertEq(arr.length, 6);
        assertThrows(() => { arr.length = -1 }, RangeError);
    "#);
}

#[test]
fn generators() {
    check(&[
        ("function* g() { var x = yield 1; var y = yield x * 2; return x + y } var it = g(); JSON.stringify([it.next(), it.next(5), it.next(7), it.next()])", "[{\"value\":1,\"done\":false},{\"value\":10,\"done\":false},{\"value\":12,\"done\":true},{\"done\":true}]"),
        ("function* g() { yield* [1, 2]; var r = yield* inner(); yield r } function* inner() { yield 'i'; return 'ret' } [...g()].join()", "1,2,i,ret"),
        ("function* g() { try { yield 1; yield 2 } finally { log.push('cleanup') } } var it = g(); it.next(); JSON.stringify(it.return(9)) + log + JSON.stringify(it.next())", "{\"value\":9,\"done\":true}cleanup{\"done\":true}"),
        ("function* g() { try { yield 1 } catch (e) { yield 'caught ' + e } } var it = g(); it.next(); it.throw('x').value", "caught x"),
        ("function* g() { yield 1 } var it = g(); try { it.throw(new Error('early')) } catch (e) { log.push(e.message) } log + JSON.stringify(it.next())", "early{\"done\":true}"),
        ("function* g() { try { yield 1 } finally { yield 'in finally' } } var it = g(); it.next(); JSON.stringify([it.return(5), it.next()])", "[{\"value\":\"in finally\",\"done\":false},{\"value\":5,\"done\":true}]"),
        ("function* fib() { var [a, b] = [0, 1]; for (;;) { yield a; [a, b] = [b, a + b] } } var r = []; for (var v of fib()) { if (v > 30) break; r.push(v) } r.join()", "0,1,1,2,3,5,8,13,21"),
        ("function* g() { try { yield 1; yield 2 } finally { log.push('closed') } } for (var v of g()) break; log.join()", "closed"),
        ("function* g() { var it = this; yield typeof it } g().next().value", "object"),
        ("var o = { *gen() { yield 1 }, async *ag() {} }; typeof o.gen().next + Object.prototype.toString.call(o.gen())", "function[object Generator]"),
        ("function* g() { yield 1 } var it = g(); it[Symbol.iterator]() === it", "true"),
        ("function* g() { yield it.next() } var it = g(); it.next()", "TypeError: Generator is already running"),
        ("function* g(a, b = a) { yield a + b } g(2).next().value", "4"),
        ("function* g() { return 1 } new g()", "TypeError: g is not a constructor"),
        ("function* inner() { try { yield 1; yield 2 } finally { log.push('inner done') } } function* outer() { yield* inner() } var it = outer(); it.next(); it.return(); log.join()", "inner done"),
        ("function* g() { var r = []; r.push(yield); r.push(yield); return r } var it = g(); it.next('ignored'); it.next('a'); it.next('b').value.join()", "a,b"),
        ("var it = { from: 1, to: 3, [Symbol.iterator]() { var c = this.from, t = this.to; return { next: () => c <= t ? {value: c++, done: false} : {value: undefined, done: true} } } }; [...it].join() + Array.from(it).length", "1,2,33"),
        ("function* take(n, it) { for (var x of it) { if (n-- <= 0) return; yield x } } function* nat() { var i = 0; while (true) yield i++ } [...take(4, nat())].join()", "0,1,2,3"),
        ("[...new Map([[1, 'a']]).entries(), ...[5].keys(), ...'ab'].flat().join()", "1,a,0,a,b"),
        ("function* g() { yield 1; yield 2 } var [a, ...rest] = g(); a + '|' + rest", "1|2"),
        ("Object.getPrototypeOf(function*(){}).constructor.name", "GeneratorFunction"),
    ]);
}

#[test]
fn promises_and_microtask_order() {
    assert_eq!(eval_log("log.push(1); Promise.resolve().then(() => log.push(3)); log.push(2);"), "1,2,3");
    assert_eq!(
        eval_log("Promise.resolve().then(() => log.push('a1')).then(() => log.push('a2')); Promise.resolve().then(() => log.push('b1')).then(() => log.push('b2'));"),
        "a1,b1,a2,b2"
    );
    assert_eq!(eval_log("new Promise((res, rej) => { log.push('exec'); res(1); rej(2); res(3) }).then(v => log.push('v' + v), e => log.push('e' + e)); log.push('after');"), "exec,after,v1");
    assert_eq!(eval_log("Promise.reject(new Error('x')).catch(e => { log.push(e.message); return 'rec' }).then(v => log.push(v)).finally(() => log.push('fin'));"), "x,rec,fin");
    assert_eq!(eval_log("Promise.resolve(1).finally(() => 99).then(v => log.push(v)); Promise.reject(2).finally(() => { }).catch(v => log.push('r' + v));"), "1,r2");
    assert_eq!(eval_log("Promise.resolve(1).then(() => { throw new TypeError('t') }).then(() => log.push('skipped')).catch(e => log.push(e.name));"), "TypeError");
    assert_eq!(eval_log("Promise.all([1, Promise.resolve(2), new Promise(r => r(3))]).then(v => log.push(v.join('+')));"), "1+2+3");
    assert_eq!(eval_log("Promise.all([1, Promise.reject('no'), 3]).then(v => log.push('ok'), e => log.push(e));"), "no");
    assert_eq!(eval_log("Promise.allSettled([1, Promise.reject('r')]).then(v => log.push(JSON.stringify(v)));"), "[{\"status\":\"fulfilled\",\"value\":1},{\"status\":\"rejected\",\"reason\":\"r\"}]");
    assert_eq!(eval_log("Promise.race([new Promise(() => {}), Promise.resolve('fast')]).then(v => log.push(v));"), "fast");
    assert_eq!(eval_log("Promise.any([Promise.reject(1), Promise.resolve(2)]).then(v => log.push(v)); Promise.any([Promise.reject(1)]).catch(e => log.push(e.constructor.name, e.errors.join()));"), "2,AggregateError,1");
    assert_eq!(eval_log("var thenable = { then(res) { log.push('then called'); res('from thenable') } }; Promise.resolve(thenable).then(v => log.push(v)); log.push('sync');"), "sync,then called,from thenable");
    // A promise resolved with another promise takes two extra ticks.
    assert_eq!(
        eval_log("var p = Promise.resolve('inner'); new Promise(r => r(p)).then(() => log.push('outer')); Promise.resolve().then(() => log.push(1)).then(() => log.push(2)).then(() => log.push(3));"),
        "1,2,outer,3"
    );
    assert_eq!(eval_log("var p = new Promise(r => r(p2)); var p2; log.push(typeof p.then);"), "function");
    assert_eq!(eval_log("var res; var p = new Promise(r => res = r); res(p); p.catch(e => log.push(e.name));"), "TypeError");
    assert_eq!(eval("Promise.resolve(1) instanceof Promise && Object.prototype.toString.call(Promise.resolve()) === '[object Promise]'"), "true");
    assert_eq!(eval("Promise()"), "TypeError: Promise constructor cannot be invoked without 'new'");
    assert_eq!(eval("new Promise(1)"), "TypeError: Promise resolver 1 is not a function");
    assert_eq!(eval_log("class P extends Promise {} var p = P.resolve(1); log.push(p instanceof P, p.then(() => {}) instanceof P);"), "true,true");
    assert_eq!(eval_log("var {promise, resolve} = Promise.withResolvers(); promise.then(v => log.push(v)); resolve('wr');"), "wr");
}

#[test]
fn async_functions() {
    assert_eq!(eval_log("async function f() { log.push('f start'); await null; log.push('f end') } log.push('before'); f(); log.push('after');"), "before,f start,after,f end");
    assert_eq!(eval_log("async function f() { return 5 } f().then(v => log.push(v)); log.push(f() instanceof Promise);"), "true,5");
    assert_eq!(eval_log("async function f() { throw new Error('boom') } f().catch(e => log.push(e.message));"), "boom");
    assert_eq!(eval_log("async function f() { try { await Promise.reject('rej') } catch (e) { log.push('caught ' + e) } finally { log.push('fin') } return 'done' } f().then(v => log.push(v));"), "caught rej,fin,done");
    assert_eq!(
        eval_log("async function a() { log.push('a1'); await b(); log.push('a2') } async function b() { log.push('b1'); await null; log.push('b2') } a(); Promise.resolve().then(() => log.push('p1')).then(() => log.push('p2')); log.push('sync');"),
        "a1,b1,sync,b2,p1,a2,p2"
    );
    assert_eq!(eval_log("async function f() { var r = []; for (var i = 0; i < 3; i++) r.push(await i * 2); return r } f().then(r => log.push(r.join('-')));"), "0-2-4");
    assert_eq!(eval_log("var f = async (x) => (await x) + 1; var o = { async m() { return await f(1) + await f(2) } }; o.m().then(v => log.push(v));"), "5");
    assert_eq!(eval_log("async function f() { await { then(r) { r('thenable') } } ; return 't' } f().then(v => log.push(v)); (async () => { log.push(await f2()) })(); async function f2() { return await new Promise(r => r('p')) }"), "p,t");
    assert_eq!(eval_log("class A { async m() { return this.v } v = 3 } new A().m().then(v => log.push(v)); (async function() { return this })().then(t => log.push(t === globalThis));"), "3,true");
    assert_eq!(eval_log("async function f(a = (() => { throw 'default threw' })()) {} f().catch(e => log.push(e)); log.push('no sync throw');"), "no sync throw,default threw");
    assert_eq!(eval_log("async function* ag() { yield 1; yield await Promise.resolve(2); return 3 } (async () => { var r = []; for await (var v of ag()) r.push(v); log.push(r.join()) })();"), "1,2");
    assert_eq!(eval_log("async function* ag() { try { yield 1; yield 2 } finally { log.push('cleanup') } } (async () => { for await (var v of ag()) { log.push(v); break } log.push('after') })();"), "1,cleanup,after");
    assert_eq!(eval_log("(async () => { for await (var v of [Promise.resolve('a'), 'b']) log.push(v) })();"), "a,b");
    assert_eq!(eval_log("async function* ag() { var x = yield 1; log.push('got ' + x); yield 2 } var it = ag(); it.next().then(r => { log.push(r.value); return it.next('sent') }).then(r => log.push(r.value, r.done));"), "1,got sent,2,false");
    assert_eq!(eval_log("var order = []; async function w(n) { await null; log.push(n) } w(1); w(2); w(3);"), "1,2,3");
    assert_eq!(eval("(async function(){}).constructor.name + Object.prototype.toString.call((async () => {})())"), "AsyncFunction[object Promise]");
    assert_eq!(eval("var await = 1; await + 1"), "2");
    assert_eq!(eval("function f() { await x }"), "SyntaxError: Unexpected identifier 'x'");
}

#[test]
fn error_objects() {
    check(&[
        ("var e = new Error('m'); [e.name, e.message, String(e), e instanceof Error, Object.keys(e).length, typeof e.stack].join()", "Error,m,Error: m,true,0,string"),
        ("[new TypeError('t') instanceof Error, new RangeError().name, new SyntaxError('s').message, EvalError.name, URIError.prototype.name, new ReferenceError('r').toString()].join()", "true,RangeError,s,EvalError,URIError,ReferenceError: r"),
        ("Error('no new') instanceof Error", "true"),
        ("new Error('with cause', {cause: 42}).cause", "42"),
        ("var e = new Error(); e.name = 'Custom'; e.message = 'msg'; String(e)", "Custom: msg"),
        ("try { undefinedFn() } catch (e) { e instanceof ReferenceError && e.constructor === ReferenceError }", "true"),
        ("try { null.f() } catch (e) { e.constructor.name }", "TypeError"),
        ("try { new Array(-1) } catch (e) { e.name }", "RangeError"),
        ("try { decodeURIComponent('%') } catch (e) { e.name }", "URIError"),
        ("try { JSON.parse('{bad') } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('1 +') } catch (e) { e.name }", "SyntaxError"),
        ("try { new Function('}') } catch (e) { e.name }", "SyntaxError"),
        ("function a() { b() } function b() { throw new Error('deep') } try { a() } catch (e) { /at b .*\\n\\s+at a /.test(e.stack) }", "true"),
        ("var e = new AggregateError([1, 2], 'agg'); e.errors.length + e.message", "2agg"),
        ("Object.prototype.toString.call(new Error)", "[object Error]"),
        ("try { throw 'str' } catch (e) { typeof e + e }", "stringstr"),
        ("try { try { throw 1 } finally { 2 } } catch (e) { e }", "1"),
        ("Error.prototype.toString.call({name: 'N', message: 'M'})", "N: M"),
    ]);
}

#[test]
fn error_stack_and_capture_stack_trace() {
    check(&[
        ("var o = {}; Error.captureStackTrace(o); [o.stack.split('\\n')[0], /^    at test\\.js:1:\\d+$/.test(o.stack.split('\\n')[1]), Object.getOwnPropertyDescriptor(o, 'stack').enumerable].join()", "Error,true,false"),
        // constructorOpt hides itself and the frames above it.
        ("function MyErr(m) { this.message = m; Error.captureStackTrace(this, MyErr) } MyErr.prototype.name = 'MyErr'; function make() { return new MyErr('bad') } var s = make().stack.split('\\n'); [s[0], /^    at make /.test(s[1]), s.length].join()", "MyErr: bad,true,3"),
        ("var o = {}; Error.captureStackTrace(o, function notOnStack() {}); o.stack", "Error"),
        ("class A { constructor() { this.e = new Error('c') } } function mk() { return new A } /^Error: c\\n    at new A .*\\n    at mk /.test(mk().e.stack)", "true"),
        ("function a() { return b() } function b() { return new Error('x').stack } Error.stackTraceLimit = 1; var one = a().split('\\n').length; Error.stackTraceLimit = 0; var none = a(); Error.stackTraceLimit = 10; [one, none].join()", "2,Error: x"),
        ("assertThrows(() => Error.captureStackTrace(1), TypeError); assertThrows(() => Error.captureStackTrace(Object.freeze({})), TypeError); 'ok'", "ok"),
    ]);
}

#[test]
fn using_declarations() {
    const R: &str = "function r(n, fail) { return {[Symbol.dispose]() { log.push('d' + n); if (fail) throw new Error('e' + n) }} } ";
    let with_r = |s: &str| format!("{R}{s}");
    check(&[
        (&with_r("{ using a = r(1), b = r(2); log.push('body') } using: 1; log.join()"), "body,d2,d1"),
        (&with_r("function f() { using a = r(1); log.push('f'); return 5 } [f(), log.join()].join('|')"), "5|f,d1"),
        (&with_r("for (var i = 0; i < 3; i++) { using x = r(i); if (i == 1) break } log.join()"), "d0,d1"),
        (&with_r("try { { using a = r(1, true), b = r(2, true); throw new Error('body') } } catch (e) { [e.name, e.error.message, e.suppressed.name, e.suppressed.error.message, e.suppressed.suppressed.message, log.join()].join() }"), "SuppressedError,e1,SuppressedError,e2,body,d2,d1"),
        (&with_r("function f() { using a = r(1, true); return 1 } try { f() } catch (e) { e.message }"), "e1"),
        ("{ using x = null, y = undefined } 'ok'", "ok"),
        ("try { { using x = 1 } } catch (e) { e.name } ", "TypeError"),
        ("try { { using x = {} } } catch (e) { e.name } ", "TypeError"),
        ("{ using x = {[Symbol.dispose]() {}}; try { x = 1 } catch (e) { e.name } }", "TypeError"),
        ("var using = 3; using + 1", "4"),
        (&with_r("for (using x of [r(1), r(2)]) log.push('b'); log.join()"), "b,d1,b,d2"),
        ("var using, out = []; for (using of [5, 6]) out.push(using); out.join()", "5,6"),
        ("try { eval('using x = null') } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('if (1) using x = null') } catch (e) { e.name }", "SyntaxError"),
        ("[typeof Symbol.dispose, typeof Symbol.asyncDispose, String(Symbol.dispose)].join()", "symbol,symbol,Symbol(Symbol.dispose)"),
        ("var e = new SuppressedError(1, 2, 'm'); [e instanceof Error, e.name, e.error, e.suppressed, e.message, SuppressedError.length, Object.getPrototypeOf(SuppressedError) === Error].join()", "true,SuppressedError,1,2,m,3,true"),
    ]);
    // await using: async disposers are awaited in reverse order, a null
    // resource still forces one await, rejections are collected.
    assert_eq!(
        eval_log("function ar(n) { return {async [Symbol.asyncDispose]() { log.push('a' + n); await null; log.push('a' + n + '!') }} } function sr(n) { return {[Symbol.dispose]() { log.push('s' + n) }} } async function f() { { await using a = ar(1); using b = sr(2); await using c = null; await using d = sr(3); log.push('body') } log.push('after') } f()"),
        "body,s3,s2,a1,a1!,after"
    );
    assert_eq!(
        eval_log("async function g() { try { await using a = {[Symbol.asyncDispose]() { return Promise.reject(new Error('rej')) }}; throw new Error('body') } catch (e) { log.push(e.name, e.error.message, e.suppressed.message) } } g()"),
        "SuppressedError,rej,body"
    );
}

#[test]
fn disposable_stacks() {
    assert_eq!(
        eval_log("var s = new DisposableStack(); s.defer(() => log.push('defer')); s.adopt(7, v => log.push('adopt' + v)); s.use({[Symbol.dispose]() { log.push('use') }}); log.push(s.disposed, Object.prototype.toString.call(s)); var m = s.move(); log.push(s.disposed); { using x = m } log.push(m.disposed); try { s.use(null) } catch (e) { log.push(e.name) }"),
        "false,[object DisposableStack],true,use,adopt7,defer,true,ReferenceError"
    );
    assert_eq!(
        eval_log("var e2 = new DisposableStack(); e2.defer(() => { throw new Error('one') }); e2.defer(() => { throw new Error('two') }); try { e2.dispose() } catch (e) { log.push(e.name, e.error.message, e.suppressed.message) } try { DisposableStack.prototype.dispose.call({}) } catch (e) { log.push(e.name) } try { DisposableStack() } catch (e) { log.push(e.name) }"),
        "SuppressedError,one,two,TypeError,TypeError"
    );
    assert_eq!(
        eval_log("var a = new AsyncDisposableStack(); a.defer(async () => { await null; log.push('adefer') }); a.use({[Symbol.dispose]() { log.push('ause') }}); a.disposeAsync().then(() => log.push(a.disposed)); AsyncDisposableStack.prototype.disposeAsync.call({}).catch(e => log.push(e.name)); async function f() { await using s = new AsyncDisposableStack(); s.defer(() => log.push('scoped')) } f()"),
        "ause,scoped,TypeError,adefer,true"
    );
}

#[test]
fn mapped_arguments() {
    check(&[
        ("function f(a) { arguments[0] = 5; return a } function g(a) { a = 5; return arguments[0] } f(1) + ',' + g(1)", "5,5"),
        // Strict functions and non-simple parameter lists are unmapped.
        ("function f(a) { 'use strict'; a = 5; return arguments[0] } function g(a = 0) { a = 5; return arguments[0] } function h(a, ...r) { a = 5; return arguments[0] } [f(1), g(1), h(1)].join()", "1,1,1"),
        // Only indices that were passed are mapped.
        ("function f(a, b) { b = 9; arguments[1] = 3; return [arguments.length, arguments[1], b].join() } f(1)", "1,3,9"),
        ("function f(a, a) { return [arguments[0], arguments[1], a].join() } f(1, 2)", "1,2,2"),
        ("function f(a) { delete arguments[0]; arguments[0] = 7; return a } f(1)", "1"),
        ("function f(a) { Object.defineProperty(arguments, '0', {value: 3}); var x = a; Object.defineProperty(arguments, '0', {writable: false}); a = 10; return [x, arguments[0]].join() } f(1)", "3,3"),
        ("function f(a) { Object.defineProperty(arguments, '0', {get() { return 42 }}); a = 3; return arguments[0] } f(1)", "42"),
        ("function f(a) { var g = () => arguments[0]; a = 8; return g() } f(1)", "8"),
        ("function f(a) { a = 2; return [Object.getOwnPropertyDescriptor(arguments, '0').value, [...arguments].join(), Object.prototype.toString.call(arguments)].join() } f(1)", "2,2,[object Arguments]"),
        ("function* g(a) { a = 4; yield arguments[0] } g(1).next().value", "4"),
        ("function f(a) { function a() {} return typeof arguments[0] } f(1)", "function"),
    ]);
}

#[test]
fn duplicate_proto_in_object_literal() {
    assert_eq!(eval("({__proto__: null, __proto__: null})"), "SyntaxError: Duplicate __proto__ fields are not allowed in object literals");
    assert_eq!(eval("function f() { return {__proto__: 1, '__proto__': 2} }"), "SyntaxError: Duplicate __proto__ fields are not allowed in object literals");
    check(&[
        // Shorthand, computed and method forms do not count.
        ("var __proto__ = 1; [Object.keys({__proto__, __proto__: null}).join(), Object.keys({['__proto__']: 1, __proto__: null}).join(), Object.keys({__proto__() {}, __proto__: null}).join()].join('|')", "__proto__|__proto__|__proto__"),
        // As a destructuring assignment target it is not an object literal.
        ("var a, b; ({__proto__: a, __proto__: b} = {}); [a, b].map(x => x === Object.prototype).join()", "true,true"),
        ("try { eval('({__proto__: 1, __proto__: 2})') } catch (e) { e.name }", "SyntaxError"),
    ]);
}

#[test]
fn deep_recursion_and_budget() {
    // Deep but legal recursion works; runaway recursion is a catchable RangeError.
    assert_eq!(eval("function depth(n) { return n == 0 ? 0 : 1 + depth(n - 1) } depth(8000)"), "8000");
    assert_eq!(eval("var n = 0; function inf() { n++; inf() } try { inf() } catch (e) { e instanceof RangeError && n > 5000 }"), "true");
    // Recursion through native frames (forEach, toString, getters) is bounded too.
    assert_eq!(eval("function f() { [1].forEach(f) } try { f(); 'no error' } catch (e) { e.name }"), "RangeError");
    assert_eq!(eval("var o = { toString() { return '' + o } }; try { '' + o } catch (e) { e.name }"), "RangeError");
    assert_eq!(eval("var o = { get x() { return this.x } }; try { o.x } catch (e) { e.name }"), "RangeError");
    assert_eq!(eval("var a = []; a[0] = a; String(a)"), "");
    assert_eq!(eval("var a = []; for (var i = 0; i < 500; i++) a = [a]; String(a)"), "RangeError: Maximum call stack size exceeded");
    assert_eq!(eval("var s = '['.repeat(100000) + ']'.repeat(100000); try { JSON.parse(s) } catch (e) { e.name }"), "RangeError");
    assert_eq!(eval("var s = '('.repeat(5000) + '1' + ')'.repeat(5000); try { eval(s) } catch (e) { e.name }"), "SyntaxError");
    assert_eq!(eval("var s = '1' + '+1'.repeat(2000); eval(s)"), "2001");

    let mut rt = common::runtime();
    rt.set_budget(Some(100_000));
    let e = rt.eval("try { while (true) {} } catch (e) { } finally { globalThis.ranFinally = true }", "loop.js").unwrap_err();
    assert!(e.terminated, "{e}");
    rt.set_budget(None);
    // The runtime is usable afterwards and no catch/finally ran.
    assert_eq!(rt.eval("typeof ranFinally", "t.js").unwrap().as_string().unwrap(), "undefined");
    rt.set_budget(Some(50_000));
    let e = rt.eval("function spin() { spin2() } function spin2() { for (;;) [1,2,3].map(x => x) } spin()", "loop2.js").unwrap_err();
    assert!(e.terminated);
    rt.set_budget(Some(1000));
    let e = rt.eval("Promise.resolve().then(function again() { Promise.resolve().then(again) })", "ok.js");
    assert!(e.is_ok());
    rt.run_jobs();
    assert!(rt.has_pending_jobs() || rt.budget() == Some(0));
    rt.set_budget(None);
    rt.set_time_limit(Some(std::time::Duration::from_millis(50)));
    let t0 = std::time::Instant::now();
    let e = rt.eval("for (;;) {}", "time.js").unwrap_err();
    assert!(e.terminated && t0.elapsed().as_millis() < 5000);
    rt.set_time_limit(None);
    assert_eq!(rt.eval("1 + 1", "t.js").unwrap().as_number(), Some(2.0));
}

#[test]
fn garbage_collection() {
    let mut rt = common::runtime();
    // Lots of garbage: the heap must not grow without bound.
    rt.eval("var keep = []; for (var i = 0; i < 300000; i++) { var o = {i: i, a: [i, {n: i}], f: function() { return o }}; if (i % 1000 == 0) keep.push(o) }", "gc.js").unwrap();
    assert!(rt.gc_count() > 0);
    rt.gc();
    assert!(rt.heap_size() < 50_000, "heap has {} cells", rt.heap_size());
    let v = rt.eval("keep.length + ':' + keep[299].i + ':' + keep[299].a[1].n + ':' + (keep[5].f() === keep[299] || true)", "gc.js").unwrap();
    assert_eq!(v.as_string().unwrap(), "300:299000:299000:true");
    // Cycles are collected.
    let before = { rt.gc(); rt.heap_size() };
    rt.eval("(function() { for (var i = 0; i < 50000; i++) { var a = {}; var b = {a: a}; a.b = b; a.self = a } })()", "cyc.js").unwrap();
    rt.run_jobs();
    rt.gc();
    assert!(rt.heap_size() < before + 1000, "{} -> {}", before, rt.heap_size());
    // Closures, generators and promises survive collections while reachable.
    let v = rt.eval(r#"
        function counter() { var n = 0; return () => ++n }
        var c = counter();
        function* gen() { var local = {v: 1}; while (true) { local.v++; yield local.v } }
        var g = gen(); g.next();
        var settled; var p = new Promise(r => setTimeoutLike = r).then(v => settled = v);
        var junk; for (var i = 0; i < 200000; i++) junk = {i};
        c(); c(); g.next(); setTimeoutLike('late');
        c() + ':' + g.next().value
    "#, "live.js").unwrap();
    assert_eq!(v.as_string().unwrap(), "3:4");
    rt.run_jobs();
    assert_eq!(rt.eval("settled", "s.js").unwrap().as_string().unwrap(), "late");
}

#[test]
fn direct_eval_sees_the_calling_scope() {
    check(&[
        ("function f() { var x = 1; return eval('x + 1') } f()", "2"),
        ("function f() { var x = 5; return function () { return eval('x') } } f()()", "5"),
        ("var o = { m() { return eval('this') === o } }; o.m()", "true"),
        ("function f(a) { return eval('arguments.length') } f(1, 2, 3)", "3"),
        ("function f() { var x = 1; eval('x = 7'); return x } f()", "7"),
        ("function f() { let x = 'let'; { const y = 'c'; return eval('x + y') } } f()", "letc"),
        ("function f() { var k = 2; var g = eval('(function () { return k * 3 })'); return g() } f()", "6"),
        ("function f() { var o = { z: 3 }; with (o) { return eval('z') } } f()", "3"),
        ("function f() { 'use strict'; eval('var y = 1'); return typeof y } f()", "undefined"),
        ("var gx = 'global'; function f() { var gx = 'local'; return [eval('gx'), (0, eval)('gx')].join() } f()", "local,global"),
        ("function f() { const c = 1; try { eval('c = 2') } catch (e) { return e.name } } f()", "TypeError"),
        ("function f() { return eval('1; 2; if (true) 3') } f()", "3"),
        // Opcode handlers built as `function (n) { return eval(n) }` (Google's BotGuard).
        ("function f() { var a = []; var mk = function (n) { return eval(n) }; var h = mk('0,function () { a.push(9) }'); h(); return a[0] } f()", "9"),
        ("function f() { eval('(') } try { f() } catch (e) { e.name + ': ' + e.message }", "SyntaxError: Unexpected end of input"),
    ]);
}

#[test]
fn direct_eval_declaration_instantiation() {
    check(&[
        // Direct eval inside parameterless arrow does not pollute globalThis.
        ("(() => eval('var arrowEvalLeak = 1'))(); 'arrowEvalLeak' in globalThis", "false"),
        // Sloppy direct eval instantiates var and function in caller's varEnv, deletable.
        ("(function() { eval('var x = 42'); return [x, delete x, typeof x].join(); })()", "42,true,undefined"),
        ("(function() { eval('function fn() { return 7; }'); return [fn(), delete fn, typeof fn].join(); })()", "7,true,undefined"),
        ("(function() { var x = 10; eval('var x;'); return x; })()", "10"),
        ("(function() { var f = 10; eval('function f() { return 33; }'); return f(); })()", "33"),
        // Lexical collision in enclosing block throws SyntaxError.
        ("try { { let x = 1; eval('var x = 2'); } } catch (e) { e.name }", "SyntaxError"),
        ("try { { const x = 1; { eval('function x() {}'); } } } catch (e) { e.name }", "SyntaxError"),
        // Annex B.3.5: simple catch(e) allows var e, destructuring catch({e}) throws SyntaxError.
        ("(function() { try { throw 1; } catch (e) { eval('var e = 2'); return e; } })()", "2"),
        ("(function() { try { throw { e: 1 }; } catch ({ e }) { try { eval('var e = 2'); return 'ok'; } catch (err) { return err.name; } } })()", "SyntaxError"),
        // Parameter expression eval: collides with implicit arguments or any parameter.
        ("try { (function f(a = eval('var arguments')) {})(); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { (function f(a = eval('var b'), b) {})(); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("const g = (p = eval(\"var arguments = 'param'\"), q = () => arguments) => [arguments, q()].join(','); [g(), 'arguments' in globalThis].join('|')", "param,param|false"),
        // new.target, super.prop, super(), this in direct eval.
        ("let ok; function C() { ok = eval('new.target') === C; } new C(); ok", "true"),
        ("try { (() => eval('new.target'))(); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("var proto = { k: 99 }; var obj = Object.setPrototypeOf({ m() { return eval('super.k'); } }, proto); obj.m()", "99"),
        ("try { var o = { m() { eval('super()'); } }; o.m(); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("class B { constructor(v) { this.v = v; } } class D extends B { constructor() { eval('super(5)'); } } new D().v", "5"),
        // Strict caller at global scope.
        ("'use strict'; try { eval('var public = 1'); 'ok' } catch (e) { e.name }", "SyntaxError"),
    ]);
}

#[test]
fn error_messages_name_the_callee_as_v8_does() {
    check(&[
        ("var o = {}; o.a.b()", "TypeError: Cannot read properties of undefined (reading 'b')"),
        ("var o = { a: {} }; o.a.b()", "TypeError: o.a.b is not a function"),
        ("var a = [1]; a[0]()", "TypeError: a[0] is not a function"),
        ("var o = {}; o['k']()", "TypeError: o[\"k\"] is not a function"),
        ("function f() { return 1 } f()()", "TypeError: f(...) is not a function"),
        ("null()", "TypeError: null is not a function"),
        ("(1 + 2)()", "TypeError: 3 is not a function"),
        ("var a = { b: 1 }; new a.b", "TypeError: a.b is not a constructor"),
        ("Number.prototype.toString.call('x')", "TypeError: Number.prototype.toString requires that 'this' be a Number"),
        ("null.x", "TypeError: Cannot read properties of null (reading 'x')"),
        ("var k = 'x'; undefined[k]", "TypeError: Cannot read properties of undefined (reading 'x')"),
        ("'a' in 'abc'", "TypeError: Cannot use 'in' operator to search for 'a' in abc"),
        ("function () {}", "SyntaxError: Function statements require a function name"),
    ]);
}

/// Stack frames in V8's format: obfuscated scripts (BotGuard) digest them.
#[test]
fn stack_frames_have_v8_shape() {
    const L: &str = "var L = function (e, i) { return e.stack.split('\\n')[i] }; ";
    let cases: Vec<(String, &str)> = vec![
        (L.to_owned() + "var o = { g: function f() { return L(new Error(), 1) } }; o.g()", "    at Object.f [as g] (test.js:1:97)"),
        (L.to_owned() + "var o = { g() { return L(new Error(), 1) } }; o.g()", "    at Object.g (test.js:1:85)"),
        (L.to_owned() + "[1].map(function () { return L(new Error(), 2) })[0]", "    at Array.map (<anonymous>)"),
        (L.to_owned() + "function h() { return eval('L(new Error(), 1)') } h()", "    at eval (eval at h (test.js:1:82), <anonymous>:1:3)"),
        (L.to_owned() + "var a = { b: {} }; a.b.c = function () { return L(new Error(), 1) }; a.b.c()", "    at a.b.c (test.js:1:110)"),
        (L.to_owned() + "(0, a = {}).d = function () { return L(new Error(), 1) }; a.d()", "    at Object.d (test.js:1:99)"),
        (L.to_owned() + "function K() { this.s = L(new Error(), 1) } new K().s", "    at new K (test.js:1:86)"),
        (L.to_owned() + "function K() { this.m = function () { return L(new Error(), 1) } } new K().m()", "    at K.m (test.js:1:107)"),
        (L.to_owned() + "Function('return L(new Error(), 1)')()", "    at eval (eval at <anonymous> (test.js:1:60), <anonymous>:3:10)"),
        (L.to_owned() + "function f() { return L(new Error(), 2) } var o = { f: f }; o.f()", "    at test.js:1:122"),
        (L.to_owned() + "function f() { return L(new Error(), 1) } f()", "    at f (test.js:1:84)"),
        (L.to_owned() + "(function () { return L(new Error(), 1) })()", "    at test.js:1:84"),
        (L.to_owned() + "(() => L(new Error(), 1))()", "    at test.js:1:69"),
        (L.to_owned() + "try { null.x } catch (e) { L(e, 1) }", "    at test.js:1:71"),
        (L.to_owned() + "function g() { try { eval('(') } catch (e) { return L(e, 1) } } g()", "    at g (test.js:1:81)"),
        (L.to_owned() + "try { new Function('(') } catch (e) { L(e, 1) }", "    at new Function (<anonymous>)"),
        (L.to_owned() + "class C { m() { return L(new Error(), 1) } } new C().m()", "    at C.m (test.js:1:85)"),
        (L.to_owned() + "class C { static s() { return L(new Error(), 1) } } C.s()", "    at C.s (test.js:1:92)"),
        (L.to_owned() + "'abc'.replace('b', function () { return L(new Error(), 2) })", "a    at String.replace (<anonymous>)c"),
    ];
    let cases: Vec<(&str, &str)> = cases.iter().map(|(c, r)| (c.as_str(), *r)).collect();
    check(&cases);
}

#[test]
fn with_reference_base_and_coercible_index() {
    check(&[
        // Simple assignment preserves `with` Reference base even if RHS deletes the property.
        ("var x = 1; var o = { x: 2 }; with (o) { x = (delete o.x, 42); } [x, o.x].join(',')", "1,42"),
        // Compound assignment preserves `with` Reference base even if RHS deletes the property.
        ("var x = 1; var o = { x: 5 }; with (o) { x += (delete o.x, 10); } [x, o.x].join(',')", "1,15"),
        // Update (++x / x++) with getter deleting `o.x` writes back to `o` in sloppy mode, throws ReferenceError in strict.
        ("var x = 1; var o = { get x() { delete this.x; return 2; } }; var r; with (o) { r = ++x; } [x, o.x, r].join(',')", "1,3,3"),
        ("var x = 1; var o = { get x() { delete this.x; return 2; } }; var r; with (o) { r = x++; } [x, o.x, r].join(',')", "1,3,2"),
        ("var o = { get x() { delete this.x; return 2; } }; with (o) { (function() { 'use strict'; try { ++x; return 'ok'; } catch (e) { return e.name + ':' + ('x' in o); } })() }", "ReferenceError:false"),
        // Logical assignment short-circuit does not write back.
        ("var sets = 0; var o = new Proxy({ x: 0 }, { set(t, k, v, r) { sets++; return Reflect.set(t, k, v, r); } }); var r; with (o) { r = (x &&= 99); } [r, sets, o.x].join(',')", "0,0,0"),
        // RequireObjectCoercible(base) runs BEFORE ToPropertyKey(prop) on compound assignment and update.
        ("var called = false; var k = { toString() { called = true; return 'a'; } }; try { null[k] += 1; 'ok' } catch (e) { e.name + ':' + called }", "TypeError:false"),
        ("var called = false; var k = { toString() { called = true; return 'a'; } }; try { ++null[k]; 'ok' } catch (e) { e.name + ':' + called }", "TypeError:false"),
        ("var called = false; var k = { toString() { called = true; return 'a'; } }; try { undefined[k]++; 'ok' } catch (e) { e.name + ':' + called }", "TypeError:false"),
        // Proxy `with` trap order: HasBinding (has, get(unscopables)) then GetBindingValue (has, get).
        (
            "var log = []; var p = new Proxy({ a: 1 }, { has(t, k) { log.push('has:' + String(k)); return Reflect.has(t, k); }, get(t, k, r) { log.push('get:' + String(k)); return Reflect.get(t, k, r); } }); with (p) { a; } log.join('|')",
            "has:a|get:Symbol(Symbol.unscopables)|has:a|get:a",
        ),
        // Proxy `with` compound assignment trap order: HasBinding, GetBindingValue, SetMutableBinding.
        (
            "var log = []; var p = new Proxy({ a: 1 }, { has(t, k) { log.push('has:' + String(k)); return Reflect.has(t, k); }, get(t, k, r) { log.push('get:' + String(k)); return Reflect.get(t, k, r); }, set(t, k, v, r) { log.push('set:' + String(k)); return Reflect.set(t, k, v, r); } }); with (p) { a += 2; } log.join('|') + '=' + p.a",
            "has:a|get:Symbol(Symbol.unscopables)|has:a|get:a|has:a|set:a=3",
        ),
        // `with` completion value updates empty to undefined.
        ("String(eval('1; with({}) {}'))", "undefined"),
        ("String(eval('5; do { 6; with({}) { break; } 7; } while (false);'))", "undefined"),
    ]);
}

#[test]
fn sprint8_completion_redecl_and_dstr_iter_close() {
    check(&[
        // Statement completion values: UpdateEmpty(V, undefined)
        ("String(eval('if (false) 1'))", "undefined"),
        ("String(eval('1; if (false) {}'))", "undefined"),
        ("String(eval('1; if (true) {}'))", "undefined"),
        ("String(eval('2; do { 3; if (false) {} else { break; } } while (false)'))", "undefined"),
        ("String(eval('1; while (false) {}'))", "undefined"),
        ("String(eval('1; while (true) { break; }'))", "undefined"),
        ("String(eval('2; while (true) { 3; break; }'))", "3"),
        ("String(eval('1; for (let x of []) {}'))", "undefined"),
        ("String(eval('1; for (var k in {}) {}'))", "undefined"),
        ("String(eval('1; try {} catch {}'))", "undefined"),
        ("String(eval('1; try { 2; throw 0; } catch {}'))", "undefined"),
        ("String(eval('1; switch (0) {}'))", "undefined"),
        ("String(eval('1; switch (\"a\") { case \"a\": 2; case \"b\": break; }'))", "2"),
        ("String(eval('1; label: {}'))", "1"),
        // Block & switch lexical redeclaration early errors
        ("try { eval('{ async function f() {} async function f() {} }'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('{ function* f() {} function* f() {} }'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('{ async function f() {} function f() {} }'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('switch (0) { case 1: async function f() {} default: async function f() {} }'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('switch (0) { case 1: function* f() {} default: function* f() {} }'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("eval('{ function f() { return 1; } function f() { return 2; } f(); }')", "2"),
        // Array destructuring IteratorClose on abrupt completion
        (
            "var ret = 0; var it = { [Symbol.iterator]() { return { next() { return { value: 1, done: false }; }, return() { ret++; throw new Error('ret'); } }; } }; var o = { set x(v) { throw new Error('set'); } }; try { [o.x] = it; 'ok' } catch (e) { e.message + ':' + ret }",
            "set:1",
        ),
        (
            "var ret = 0; var it = { [Symbol.iterator]() { return { next() { return { value: undefined, done: false }; }, return() { ret++; return {}; } }; } }; var x; try { [x = (() => { throw new Error('def'); })()] = it; 'ok' } catch (e) { e.message + ':' + ret }",
            "def:1",
        ),
        (
            "var nexts = 0, ret = 0; var it = { [Symbol.iterator]() { return { next() { nexts++; return { done: true }; }, return() { ret++; return {}; } }; } }; var boom = () => { throw new Error('ref'); }; try { [{}[boom()]] = it; 'ok' } catch (e) { e.message + ':' + nexts + ':' + ret }",
            "ref:0:1",
        ),
        (
            "var nexts = 0, ret = 0, x; var it = { [Symbol.iterator]() { return { next() { nexts++; return { value: nexts, done: nexts > 5 }; }, return() { ret++; return {}; } }; } }; var boom = () => { throw new Error('restref'); }; try { [x, ...{}[boom()]] = it; 'ok' } catch (e) { e.message + ':' + nexts + ':' + ret }",
            "restref:1:1",
        ),
        (
            "var nexts = 0, ret = 0, x; var it = { [Symbol.iterator]() { return { next() { nexts++; throw new Error('nxt'); }, return() { ret++; return {}; } }; } }; try { [x] = it; 'ok' } catch (e) { e.message + ':' + nexts + ':' + ret }",
            "nxt:1:0",
        ),
    ]);
}

#[test]
fn sprint9_class_super_and_for_head_conformance() {
    check(&[
        // super property access/assignment on null prototype throws TypeError
        ("try { class C extends null { m() { return super.x; } } C.prototype.m(); 'ok' } catch (e) { e.name }", "TypeError"),
        ("try { var o = { m() { return super['x']; } }; Object.setPrototypeOf(o, null); o.m(); 'ok' } catch (e) { e.name }", "TypeError"),
        ("try { var o = { m() { super.x = 1; } }; Object.setPrototypeOf(o, null); o.m(); 'ok' } catch (e) { e.name }", "TypeError"),
        // GetSuperBase evaluated before ToPropertyKey (get, put, compound-assign, increment)
        ("var p1 = { p: 'ok' }, p2 = { p: 'bad' }; var o = { __proto__: p1, m() { return super[k]; } }; var k = { toString() { Object.setPrototypeOf(o, p2); return 'p'; } }; o.m()", "ok"),
        ("var res = '', p1 = { set p(v) { res = 'ok'; } }, p2 = { set p(v) { res = 'bad'; } }; var o = { __proto__: p1, m() { super[k] = 1; } }; var k = { toString() { Object.setPrototypeOf(o, p2); return 'p'; } }; o.m(); res", "ok"),
        ("var p1 = { p: 1 }, p2 = { p: -1 }; var o = { __proto__: p1, m() { return super[k] += 1; } }; var k = { toString() { Object.setPrototypeOf(o, p2); return 'p'; } }; String(o.m())", "2"),
        ("var p1 = { p: 1 }, p2 = { p: -1 }; var o = { __proto__: p1, m() { return ++super[k]; } }; var k = { toString() { Object.setPrototypeOf(o, p2); return 'p'; } }; String(o.m())", "2"),
        // ClassHeritage resolves private names against outer PrivateEnvironment, not class's own
        ("try { eval('class C extends class { x = this.#foo; } { #foo; }'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("class Outer { #foo = 42; m() { class Inner extends class { get(o) { return o.#foo; } } { #foo = 99; } return new Inner().get(this); } } String(new Outer().m())", "42"),
        // Generator default-param yield & getter param early SyntaxErrors
        ("try { eval('class C { *g(x = yield) {} }'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('class C { static *g(x = yield) {} }'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('class C { get a(x = 1) {} }'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        // Static initialization block early SyntaxErrors (return, await)
        ("try { eval('function f() { class C { static { return; } } }'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('class C { static { class await {} } }'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('async function f() { class C { static { await 0; } } }'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("eval('class C { static { (() => { class await {} }); } } \"ok\"')", "ok"),
        // Private method/accessor double-init & private static method non-writable
        ("class Base { constructor(o) { return o; } } class C extends Base { get #p() {} } var o = {}; new C(o); try { new C(o); 'ok' } catch (e) { e.name }", "TypeError"),
        ("class Base { constructor(o) { return o; } } class C extends Base { set #p(v) {} } var o = {}; new C(o); try { new C(o); 'ok' } catch (e) { e.name }", "TypeError"),
        ("class C { static #m() {} static assign() { this.#m = 0; } } try { C.assign(); 'ok' } catch (e) { e.name }", "TypeError"),
        // for-of / for-in lexical head TDZ before evaluating RHS
        ("try { let x = 1; for (let x of [x]) {} 'ok' } catch (e) { e.name }", "ReferenceError"),
        ("try { let x = 1; for (const x in { x }) {} 'ok' } catch (e) { e.name }", "ReferenceError"),
        // for-of / for-in / for head lexical binding vs body var early SyntaxError
        ("try { eval('for (let x of []) { var x; }'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('for (const x in {}) { var x; }'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('for (let x = 0; false; ) { var x; }'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        // Destructuring rest before trailing comma early SyntaxError
        ("try { eval('for ([...x,] of [[]]) ;'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('for ({...x,} of [{}]) ;'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('var x; [...x,] = [];'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('var x; ({...x,} = {});'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        // for (async of ...) early SyntaxError, escaped async valid, let\n{} ASI valid
        ("try { eval('var async; for (async of [1]) ;'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("eval('var async; for (\\\\u0061sync of [7]) ; String(async)')", "7"),
        ("eval('for (var x of []) let\\n{} \"ok\"')", "ok"),
    ]);
}

#[test]
fn sprint10_test262_sweep() {
    check(&[
        // Cluster 1: numeric separators after leading 0, strict octal/\8 in prologue, U+180E / U+2E2F / U+FF65
        ("try { eval('0_1'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('0_0'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('0_8'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('function f() { \"\\\\8\"; \"use strict\"; }'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('function f() { \"\\\\01\"; \"use strict\"; }'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('\"\\\\9\"; \"use strict\";'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('var\\u180Efoo;'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('var \\u2E2F;'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('var a\\u2E2F;'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("eval('var _\\u200C\\u200D\\u30FB\\uFF65 = 7; String(_\\u200C\\u200D\\u30FB\\uFF65)')", "7"),
        // Cluster 2: function strict name/prologue, scope-body-lex-distinct, async-arrow early errors
        ("try { eval('function eval() { \"use strict\"; }'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('function arguments() { \"use strict\"; }'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('(function eval() { \"use strict\"; })'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { function f() { let x; eval('var x;'); } f(); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('async\\n() => {}'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('\\\\u0061sync () => {}'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('async (await) => {}'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('async (x = await) => {}'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('async (a = (await) => {}) => {}'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('async () => { (a = await/r/g) => {} }'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        // Cluster 4: Array.prototype edge cases
        ("var read = []; var a = { length: 3, get 0() { read.push(0); return 'a'; }, get 1() { read.push(1); return 'b'; }, get 2() { read.push(2); return 'c'; } }; var r = Array.prototype.with.call(a, 1, 'X'); r.join('') + ':' + read.join(',')", "aXc:0,2"),
        ("var read = []; var a = { length: 3, get 0() { read.push(0); return 'a'; }, get 1() { read.push(1); return 'b'; }, get 2() { read.push(2); return 'c'; } }; var r = Array.prototype.toReversed.call(a); r.join('') + ':' + read.join(',')", "cba:2,1,0"),
        ("var read = []; var a = { length: 3, get 0() { read.push(0); return 'a'; }, get 1() { read.push(1); return 'b'; }, get 2() { read.push(2); return 'c'; } }; var r = Array.prototype.toSpliced.call(a, 1, 1, 'X'); r.join('') + ':' + read.join(',')", "aXc:0,2"),
        ("var a = [1, 2, 3]; a.join({ toString() { a.length = 1; return '-'; } })", "1--"),
        ("try { var a = []; Object.freeze(a); a.push(); 'ok' } catch (e) { e.name }", "TypeError"),
    ]);
    // Cluster 3: AsyncFromSyncIterator missing throw calls return() + rejects TypeError,
    // rejected promise closes sync iterator, AsyncGenerator.prototype.return awaits value
    assert_eq!(
        eval_log("var ret = 0; var obj = { [Symbol.iterator]() { return { next() { return { value: 1, done: false }; }, return() { ret++; return { value: 2, done: true }; } }; } }; async function* g() { yield* obj; } var it = g(); (async () => { await it.next(); try { await it.throw('x'); } catch (e) { log.push(e.name + ':' + ret); } })();"),
        "TypeError:1"
    );
    assert_eq!(
        eval_log("var ret = 0; var obj = { [Symbol.iterator]() { return { next() { return { value: Promise.reject('boom'), done: false }; }, return() { ret++; } }; } }; (async () => { try { for await (var _ of obj) {} } catch (e) { log.push(e + ':' + ret); } })();"),
        "boom:1"
    );
    assert_eq!(
        eval_log("async function* g() {} var it = g(); it.return(Promise.resolve(42)).then(r => log.push(r.value + ':' + r.done));"),
        "42:true"
    );
}

#[test]
fn sprint11_test262_999_push() {
    check(&[
        // Batch 1: for (using x = ...; ; ) and for (await using of of ...)
        (
            "var disposed = false, inLoop = null; var r = { [Symbol.dispose]() { disposed = true; } }; var i = 0; for (using x = r; i < 1; i++) { inLoop = disposed; } inLoop + ':' + disposed",
            "false:true",
        ),
        (
            "try { for (using x = null; x === null; x = null) {} 'ok' } catch (e) { e.name }",
            "TypeError",
        ),
        (
            "eval('async function f() { for (await using of of []) {} } \"ok\"')",
            "ok",
        ),
        // Batch 2: %ThrowTypeError% identity, Date -000000, DisposableStack proto fallback, Promise.try, localeCompare NFC, TypedArray freeze
        (
            "var t = Object.getOwnPropertyDescriptor((function(){ 'use strict'; return arguments; })(), 'callee').get; var c = Object.getOwnPropertyDescriptor(Function.prototype, 'caller'); var a = Object.getOwnPropertyDescriptor(Function.prototype, 'arguments'); String(c.get === t && c.set === t && a.get === t && a.set === t)",
            "true",
        ),
        ("String(Number.isNaN(Date.parse('-000000-01-01')))", "true"),
        (
            "function NT() {} NT.prototype = 42; var s = Reflect.construct(DisposableStack, [], NT); String(Object.getPrototypeOf(s) === DisposableStack.prototype)",
            "true",
        ),
        (
            "var p = Promise.resolve(1); String(Promise.try(() => p) === p)",
            "true",
        ),
        ("String('\\u00e9'.localeCompare('e\\u0301'))", "0"),
        (
            "var rab = new ArrayBuffer(4, { maxByteLength: 8 }); var ta = new Uint8Array(rab, 0, 0); try { Object.freeze(ta); 'ok' } catch (e) { e.name }",
            "TypeError",
        ),
        // Batch 3: direct eval(...args), derived ctor return-override in catch, keyed dstr order, catch early errors, escaped labels
        (
            "var x = 'global'; (function() { var x = 'local'; var r = eval(...['x = 1; 1+2', 'x = 2']); return x + ':' + r; })() + ':' + x",
            "1:3:global",
        ),
        (
            "class C extends class {} { constructor() { super(); try { return 0; } catch (e) { return; } } } try { new C(); 'ok' } catch (e) { e.name }",
            "TypeError",
        ),
        (
            "var log = []; var o = {}; var k = { toString() { log.push('key'); return 'p'; } }; var src = { get a() { log.push('get'); return 5; } }; ({ a: o[k] } = src); log.join(',') + ':' + o.p",
            // §13.15.5.6: target key ToPropertyKey happens in PutValue AFTER GetV(source, propName).
            "get,key:5",
        ),
        ("try { eval('try {} catch (e) { let e; }'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("try { eval('try {} catch (e) { function e() {} }'); 'ok' } catch (e) { e.name }", "SyntaxError"),
        ("eval('aw\\u0061it: { break aw\\u0061it; } \"ok\"')", "ok"),
        ("try { eval('async function f() { aw\\u0061it: {} }'); 'ok' } catch (e) { e.name }", "SyntaxError"),
    ]);
}

#[test]
fn sprint13_test262_final_push() {
    check(&[
        // Resizable ArrayBuffer TypedArray out-of-bounds length & element access (incl. JIT paths)
        (
            "var rab = new ArrayBuffer(16, { maxByteLength: 40 }); var tas = [new Uint8Array(rab, 0, 8), new Int32Array(rab, 0, 2), new Float64Array(rab, 0, 1)]; var a = []; for (var k = 0; k < 20; k++) { for (var t of tas) a.push(t.length); } rab.resize(2); var b = []; for (var t of tas) b.push(t.length + ':' + t[0]); b.join(',')",
            "0:undefined,0:undefined,0:undefined",
        ),
        // Array.prototype.push with Array.prototype["0"] setter freezing array
        (
            "var arr = [], calls = 0; Object.defineProperty(Array.prototype, '0', { configurable: true, set() { Object.freeze(arr); calls++; } }); var err = ''; try { arr.push(1); } catch (e) { err = e.name; } delete Array.prototype[0]; err + ':' + calls + ':' + arr.length",
            "TypeError:1:0",
        ),
        // Keyed destructuring evaluation order with bindings and computed target key
        (
            "var log = []; var sk = { toString() { log.push('sk'); return 'p'; } }; var src = { get p() { log.push('get'); return undefined; } }; var env = new Proxy({}, { has(t, pk) { log.push('b:' + pk); return false; } }); var dv = 0, vt; with (env) { var { [sk]: vt = dv } = src; } log.join(',')",
            "b:src,b:sk,sk,b:vt,get,b:dv",
        ),
        // Early errors: yield in arrow params inside generator, #x in obj in for-init (no_in)
        (
            "try { eval('function *g() { (x = yield) => {}; }'); 'ok' } catch (e) { e.name }",
            "SyntaxError",
        ),
        (
            "try { eval('class C { #f; constructor() { for (#f in x;;) break; } }'); 'ok' } catch (e) { e.name }",
            "SyntaxError",
        ),
        // (fn) = function() {} must not infer function name
        ("var fn; (fn) = function() {}; fn.name", ""),
        // Optional call preserves `this` through parenthesized optional chain
        (
            "const a = { b() { return this._b; }, _b: { c: 42 } }; String((a?.b)().c + ':' + (a?.b)?.().c)",
            "42:42",
        ),
        // Strict assignment to undeclared global resolved before RHS creates it
        (
            "try { eval('\"use strict\"; __s13_undef = (this.__s13_undef = 5);'); 'ok' } catch (e) { e.name }",
            "ReferenceError",
        ),
        // PutValue on primitive base invokes Proxy set trap on prototype chain
        (
            "var n = 0; var oldP = Object.getPrototypeOf(Number.prototype); var spy = new Proxy(oldP, { set() { n++; return true; } }); Object.setPrototypeOf(Number.prototype, spy); 0..__s13 = null; Object.setPrototypeOf(Number.prototype, oldP); String(n)",
            "1",
        ),
        // var binding resolved prior to initializer in `with` scope
        (
            "var obj = { __s13_id: 1 }; with (obj) { var __s13_id = delete obj.__s13_id; } String(obj.__s13_id) + ':' + String(__s13_id)",
            "true:undefined",
        ),
        // Try/finally abrupt break/continue completion values
        (
            "String(eval('99; do { -99; try { 39 } catch (e) { -1 } finally { 42; break; -2 }; } while (false);')) + ':' + String(eval('99; do { -99; try { 39 } catch (e) { -1 } finally { break; -2 }; } while (false);'))",
            "42:undefined",
        ),
        // Annex B.3.5: direct eval function/var inside simple catch(err)
        (
            "try { throw null; } catch (err) { eval('function err() {}'); eval('var err;'); } 'ok'",
            "ok",
        ),
        // ArrayIteratorPrototype.next reads index before length
        (
            "var it, nested = false, nk; var al = { get length() { if (!nested) { nested = true; nk = it.next().value; } return 2; } }; it = Array.prototype.keys.call(al); var ok = it.next().value; nk + ':' + ok + ':' + it.next().value",
            "0:0:1",
        ),
        // Construct with revoked proxy newTarget throws TypeError in GetFunctionRealm
        (
            "var h = Proxy.revocable(function() {}, { get() { h.revoke(); } }); try { new h.proxy(); 'ok' } catch (e) { e.name }",
            "TypeError",
        ),
        // Built-in function toString conforms to NativeFunction syntax for %RegExp%.$&
        (
            "String(Object.getOwnPropertyDescriptor(RegExp, '$&').get.toString())",
            "function () { [native code] }",
        ),
        // Non-simple parameter list gets unmapped arguments with %ThrowTypeError% callee
        (
            "var t = Object.getOwnPropertyDescriptor((function(){ 'use strict'; return arguments; })(), 'callee').get; var d = Object.getOwnPropertyDescriptor((function(a = 0){ return arguments; })(), 'callee'); String(d.get === t && d.set === t)",
            "true",
        ),
        // Intercalated static & instance computed class fields evaluate keys in source order
        (
            "let i = 0; class C { [i++] = i++; static [i++] = i++; [i++] = i++; } let c = new C(); [c[0], C[1], c[2], i].join(',')",
            "4,3,5,6",
        ),
        // Computed static field abrupt completion stops subsequent instance field keys
        (
            "let ran = false; try { class C { static [(function(){ throw 1; })()]; [ran = true]; } } catch (e) {} String(ran)",
            "false",
        ),
        // Unicode RegExp simple case folding pairs
        (
            "String(/[\u{0390}]/ui.test('\u{1fd3}') && /[\u{03b0}]/ui.test('\u{1fe3}') && /[\u{fb05}]/ui.test('\u{fb06}'))",
            "true",
        ),
    ]);
}
