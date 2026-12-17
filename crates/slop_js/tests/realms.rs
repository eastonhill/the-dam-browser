//! More than one realm in a heap (`Runtime::new_realm`): each with its own
//! global object and intrinsics, functions keeping the realm they were made in.

mod common;

use slop_js::{Runtime, Value};

fn s(rt: &mut Runtime, src: &str) -> String {
    match rt.eval(src, "t.js") {
        Ok(v) => common::render(rt, &v),
        Err(e) => format!("{}: {}", e.name, e.message),
    }
}

fn with_realm() -> Runtime {
    let mut rt = Runtime::new();
    let w = rt.new_realm();
    let g = rt.global();
    rt.set(&g, "w", w).unwrap();
    rt
}

#[test]
fn a_new_realm_has_its_own_global_and_intrinsics() {
    let mut rt = with_realm();
    assert_eq!(s(&mut rt, "w === globalThis"), "false");
    assert_eq!(s(&mut rt, "w.globalThis === w"), "true");
    for name in ["Object", "Function", "String", "Array", "Error", "TypeError", "Promise", "Map", "Symbol", "JSON", "Math", "RegExp", "Date"] {
        assert_eq!(s(&mut rt, &format!("w.{name} !== {name} && typeof w.{name}")), if name == "JSON" || name == "Math" { "object" } else { "function" }, "{name}");
    }
    assert_eq!(s(&mut rt, "Object.getPrototypeOf(w) === w.Object.prototype"), "true");
    assert_eq!(s(&mut rt, "Object.getPrototypeOf(w.Function.prototype) === w.Object.prototype"), "true");
    // Well-known symbols are shared by every realm.
    assert_eq!(s(&mut rt, "w.Symbol.iterator === Symbol.iterator && w.Symbol.for('x') === Symbol.for('x')"), "true");
}

#[test]
fn functions_keep_their_realm() {
    let mut rt = with_realm();
    assert_eq!(s(&mut rt, "const a = new w.Array(); [a instanceof w.Array, a instanceof Array, Array.isArray(a)].join()"), "true,false,true");
    assert_eq!(s(&mut rt, "const b = w.Array.of(1, 2); [b instanceof w.Array, b.map(x => x) instanceof w.Array].join()"), "true,true");
    assert_eq!(s(&mut rt, "w.Object.create(null) instanceof w.Object"), "false");
    assert_eq!(s(&mut rt, "({}) instanceof w.Object"), "false");
    assert_eq!(s(&mut rt, "w.JSON.parse('[1]') instanceof w.Array && !(w.JSON.parse('{}') instanceof Object)"), "true");
    // Code compiled by the other realm's Function runs there.
    assert_eq!(s(&mut rt, "const f = new w.Function('return [[], {}, function(){}, /x/, globalThis]'); const r = f(); [r instanceof w.Array, r[0] instanceof w.Array, r[1] instanceof w.Object, r[2] instanceof w.Function, r[3] instanceof w.RegExp, r[4] === w, r[0] instanceof Array].join()"), "true,true,true,true,true,true,false");
    assert_eq!(s(&mut rt, "(0, w.eval)('this') === w && w.eval('[]') instanceof w.Array"), "true");
    // Sloppy `this` is the callee's global.
    assert_eq!(s(&mut rt, "w.Function('return this')() === w"), "true");
    // Back in this realm after calling into the other one.
    assert_eq!(s(&mut rt, "w.Function('return 1')(); [] instanceof Array && globalThis.w === w"), "true");
    // Errors thrown by the other realm's built-ins are its own.
    assert_eq!(s(&mut rt, "let e; try { w.Function('null.x')(); } catch (x) { e = x; } [e instanceof w.TypeError, e instanceof TypeError].join()"), "true,false");
    assert_eq!(s(&mut rt, "let e2; try { w.Function('throw new Error(\"x\")')(); } catch (x) { e2 = x; } e2 instanceof w.Error && [] instanceof Array"), "true");
    // Callbacks from the other realm run in their own.
    assert_eq!(s(&mut rt, "const back = w.Array.prototype.map.call([1], () => []); [back instanceof w.Array, back[0] instanceof Array].join()"), "true,true");
    // Global variables are per realm.
    assert_eq!(s(&mut rt, "w.eval('var inner = 5'); [typeof inner, w.inner, w.eval('inner')].join()"), "undefined,5,5");
}

#[test]
fn promises_and_generators_across_realms() {
    let mut rt = with_realm();
    rt.eval("var out = []; w.Promise.resolve(1).then(v => out.push(v, [] instanceof Array)); w.eval('(async () => { await null; return []; })()').then(a => out.push(a instanceof w.Array))", "t.js").unwrap();
    rt.run_jobs();
    assert_eq!(s(&mut rt, "out.join()"), "1,true,true");
    assert_eq!(s(&mut rt, "const g = w.eval('(function* () { yield []; yield [] })')(); [g.next().value instanceof w.Array, [] instanceof Array, g.next().value instanceof w.Array].join()"), "true,true,true");
}

#[test]
fn realms_survive_collection_and_host_functions() {
    let mut rt = with_realm();
    rt.gc();
    assert_eq!(s(&mut rt, "new w.Map([[1, 2]]).get(1) + w.String(3)"), "23");
    let w = rt.eval("w", "t.js").unwrap();
    assert!(rt.is_realm_global(&w));
    let target = rt.eval("(function (a) { return [this === undefined ? 'u' : typeof this, a].join() })", "t.js").unwrap();
    let f = rt.new_function_in_realm(&w, "probe", 1, &target);
    let g = rt.global();
    rt.set(&g, "probe", f).unwrap();
    assert_eq!(s(&mut rt, "[probe instanceof w.Function, probe instanceof Function, probe.name, String(probe), probe(7)].join('|')"), "true|false|probe|function probe() { [native code] }|object,7");
    let made = rt.in_realm(&w, |rt| rt.new_array(vec![Value::Number(1.0)]));
    rt.set(&g, "made", made).unwrap();
    assert_eq!(s(&mut rt, "made instanceof w.Array"), "true");
    rt.gc();
    assert_eq!(s(&mut rt, "[made instanceof w.Array, new w.Array() instanceof w.Array, [] instanceof Array].join()"), "true,true,true");
    // A third realm is separate from both.
    let w2 = rt.new_realm();
    rt.set(&g, "w2", w2).unwrap();
    assert_eq!(s(&mut rt, "[w2.Array !== w.Array, w2.Array !== Array, new w2.Array() instanceof w2.Array].join()"), "true,true,true");
}

#[test]
fn realms_under_gc_stress() {
    let mut rt = Runtime::new();
    rt.set_gc_stress(true);
    let w = rt.new_realm();
    let g = rt.global();
    rt.set(&g, "w", w).unwrap();
    assert_eq!(s(&mut rt, "let n = 0; for (let i = 0; i < 50; i++) { const a = new w.Function('x', 'return [x, {}]')(i); n += a instanceof w.Array && !(a instanceof Array) ? 1 : 0; } n"), "50");
    assert_eq!(s(&mut rt, "w.Object.keys(w.JSON.parse('{\"a\":1}')).concat([2]).join()"), "a,2");
}

#[test]
fn a_realm_global_can_fall_back_through_a_proxy() {
    let mut rt = with_realm();
    rt.eval("var mainOnly = 41; Object.setPrototypeOf(w, new Proxy(new w.Object(), { get: (t, k, r) => k in t ? Reflect.get(t, k, r) : globalThis[k], has: (t, k) => k in t || k in globalThis }));", "t.js").unwrap();
    assert_eq!(s(&mut rt, "w.Function('return [mainOnly + 1, typeof hasOwnProperty, String === w.String, w instanceof w.Object]')().join()"), "42,function,true,true");
    assert_eq!(s(&mut rt, "w.Function('missing = 1')(); [w.missing, typeof missing].join()"), "1,undefined");
}
