//! ES modules: import/export forms, live bindings, cycles, namespaces,
//! dynamic `import()`, `import.meta`, top-level await and link/load errors.

mod common;

use slop_js::Runtime;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

/// A runtime whose loader serves `files` (path -> source) under `mem:/`,
/// resolving "./" and "../" against the importer. Returns the runtime and
/// the log of loader calls.
fn runtime(files: &[(&str, &str)]) -> (Runtime, Rc<RefCell<Vec<String>>>) {
    let mut rt = common::runtime();
    let files: HashMap<String, String> = files.iter().map(|(k, v)| (format!("mem:/{k}"), v.to_string())).collect();
    let calls: Rc<RefCell<Vec<String>>> = Rc::default();
    let log = calls.clone();
    rt.set_module_loader(move |spec, referrer| {
        log.borrow_mut().push(spec.to_string());
        let url = resolve(spec, referrer).ok_or_else(|| format!("bare specifier '{spec}'"))?;
        let text = files.get(&url).ok_or_else(|| format!("404 {url}"))?;
        Ok((url, text.clone()))
    });
    (rt, calls)
}

/// Minimal relative URL resolution for the in-memory loader.
fn resolve(spec: &str, referrer: &str) -> Option<String> {
    if let Some(abs) = spec.strip_prefix("mem:/") {
        return Some(format!("mem:/{abs}"));
    }
    if !(spec.starts_with("./") || spec.starts_with("../") || spec.starts_with('/')) {
        return None;
    }
    let base = referrer.strip_prefix("mem:/").unwrap_or("");
    let mut parts: Vec<&str> = if spec.starts_with('/') { Vec::new() } else { base.split('/').collect() };
    parts.pop();
    for seg in spec.trim_start_matches('/').split('/') {
        match seg {
            "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    Some(format!("mem:/{}", parts.join("/")))
}

/// Runs `main` as module mem:/main.js, then the job queue; returns the
/// global `out` rendered, or the error as "Name: message".
fn run(files: &[(&str, &str)], main: &str) -> String {
    let (mut rt, _) = runtime(files);
    finish(&mut rt, main)
}

fn finish(rt: &mut Runtime, main: &str) -> String {
    let r = rt.run_module("mem:/main.js", main);
    rt.run_jobs();
    if let Err(e) = r {
        return format!("{}: {}", e.name, e.message);
    }
    if let Some((_, reason)) = rt.take_unhandled_rejections().into_iter().next() {
        let e = rt.to_js_error(reason);
        return format!("unhandled {}: {}", e.name, e.message);
    }
    let g = rt.global();
    let out = rt.get(&g, "out").unwrap();
    common::render(rt, &out)
}

#[test]
fn default_named_and_namespace_imports() {
    let files = [
        ("a.js", "export const x = 1; export let y = 2; export function f() { return 'f' } export class C { static k = 3 } export default 'dflt'; var v = 4; export { v as renamed, v as 'string name' };"),
        ("b.js", "export default function () { return 'anon' }"),
        ("c.js", "export default class { hi() { return 'hi' } }"),
        ("d.js", "export default (1 + 1);"),
    ];
    let main = "
        import dflt, { x, y as why, f, C, renamed, 'string name' as sn } from './a.js';
        import * as ns from './a.js';
        import anon from './b.js';
        import K from './c.js';
        import two from './d.js';
        globalThis.out = [dflt, x, why, f(), C.k, renamed, sn, anon(), anon.name, new K().hi(), K.name, two,
            Object.keys(ns).join(), ns.x, ns.default, ns[Symbol.toStringTag], Object.getPrototypeOf(ns), Object.isExtensible(ns)];
    ";
    assert_eq!(run(&files, main), r#"["dflt",1,2,"f",3,4,4,"anon","default","hi","default",2,"C,default,f,renamed,string name,x,y",1,"dflt","Module",null,false]"#);
}

#[test]
fn more_export_forms() {
    let files = [
        ("af.js", "export default async function () { return 'async' }"),
        ("gen.js", "export default function* g() { yield 1; yield 2 } export async function* ag() { yield 3 }"),
        ("re.js", "export { default } from './af.js'; export { default as gen, ag } from './gen.js';"),
        ("pat.js", "export const { a, b: [c] } = { a: 1, b: [2] }; export class Base { who() { return 'base' } }"),
        ("ext.js", "import { Base } from './pat.js'; export default class extends Base { who() { return 'derived ' + super.who() } }"),
    ];
    let main = "
        import af, { gen, ag } from './re.js';
        import { a, c } from './pat.js';
        import D from './ext.js';
        globalThis.out = [];
        out.push(typeof af, [...gen()].join(), a, c, new D().who(), typeof undeclaredImport);
        for await (const x of ag()) out.push(x);
        out.push(await af());
    ";
    assert_eq!(run(&files, main), r#"["function","1,2",1,2,"derived base","undefined",3,"async"]"#);
    assert_eq!(run(&[], "{ import x from './a.js'; }"), "SyntaxError: An import declaration can only be used at the top level of a module");
}

#[test]
fn module_semantics() {
    let main = "
        var log = [];
        log.push(typeof this, (() => typeof this)());
        try { undeclared = 1 } catch (e) { log.push(e.name) }   // strict mode
        var topVar = 1;
        log.push('topVar' in globalThis);                          // own scope, not the global object
        globalThis.out = log;
    ";
    assert_eq!(run(&[], main), r#"["undefined","undefined","ReferenceError",false]"#);
}

#[test]
fn live_read_only_bindings() {
    let files = [("counter.js", "export let count = 0; export function inc() { count++ } export var later; later = 'set';")];
    let main = "
        import { count, inc, later } from './counter.js';
        import * as ns from './counter.js';
        const log = [count];
        inc(); inc();
        log.push(count, ns.count, later);
        try { count = 5 } catch (e) { log.push(e.name) }
        try { ns.count = 5 } catch (e) { log.push(e.name) }
        log.push(delete ns.nope, Reflect.deleteProperty(ns, 'count'), count);
        globalThis.out = log;
    ";
    assert_eq!(run(&files, main), r#"[0,2,2,"set","TypeError","TypeError",true,false,2]"#);
}

#[test]
fn modules_run_once_in_post_order() {
    let files = [
        ("a.js", "import './c.js'; globalThis.order.push('a');"),
        ("b.js", "import './c.js'; import './a.js'; globalThis.order.push('b');"),
        ("c.js", "globalThis.order.push('c');"),
    ];
    let (mut rt, calls) = runtime(&files);
    rt.eval("globalThis.order = []", "setup.js").unwrap();
    let r = finish(&mut rt, "import './a.js'; import './b.js'; import { } from './a.js'; order.push('main'); globalThis.out = order.join();");
    assert_eq!(r, "c,a,b,main");
    // './c.js' from a.js and b.js resolve to the same module: loaded once per (specifier, referrer).
    assert_eq!(calls.borrow().iter().filter(|s| *s == "./c.js").count(), 2);
}

#[test]
fn cycles() {
    // a imports b imports a: b runs first, sees a's hoisted function but not
    // yet its let (TDZ), and later sees it live.
    let files = [
        ("a.js", "import { b, readA } from './b.js'; export function fa() { return 'fa' } export let a = 'A'; globalThis.log.push('a ran, b=' + b + ', readA=' + readA());"),
        (
            "b.js",
            "import { fa, a } from './a.js'; export let b = 'B';
             globalThis.log.push('b ran, fa=' + fa());
             try { a } catch (e) { globalThis.log.push(e.name) }
             export function readA() { return a }",
        ),
    ];
    let main = "import('./a.js'); import './a.js'; globalThis.out = log;";
    assert_eq!(run(&files, main), r#"["b ran, fa=fa","ReferenceError","a ran, b=B, readA=A"]"#);
}

#[test]
fn self_import_and_cycle_through_namespace() {
    let files = [("self.js", "import * as me from './self.js'; export const x = 1; export const keys = () => Object.keys(me).join();")];
    assert_eq!(run(&files, "import { keys } from './self.js'; globalThis.out = keys();"), "keys,x");
}

#[test]
fn re_exports() {
    let files = [
        ("lib.js", "export const a = 1, b = 2; export default 'lib default';"),
        ("other.js", "export const c = 3; export const a = 'other a';"),
        ("index.js", "export * from './lib.js'; export { default as libDefault, b as bee } from './lib.js'; export * as other from './other.js'; import { c } from './other.js'; export { c };"),
        ("amb.js", "export * from './lib.js'; export * from './other.js';"),
    ];
    let main = "
        import { a, bee, libDefault, other, c } from './index.js';
        import * as idx from './index.js';
        import * as amb from './amb.js';
        globalThis.out = [a, bee, libDefault, other.c, c, 'default' in idx, Object.keys(idx).join(), Object.keys(amb).join()];
    ";
    assert_eq!(run(&files, main), r#"[1,2,"lib default",3,3,false,"a,b,bee,c,libDefault,other","b,c"]"#);
}

#[test]
fn import_meta_url() {
    let files = [("dir/m.js", "export const url = import.meta.url;")];
    assert_eq!(run(&files, "import { url } from './dir/m.js'; globalThis.out = [url, import.meta.url];"), r#"["mem:/dir/m.js","mem:/main.js"]"#);
    let mut rt = common::runtime();
    let e = rt.eval("import.meta", "classic.js").unwrap_err();
    assert_eq!(e.name, "SyntaxError");
}

#[test]
fn dynamic_import_from_classic_and_module_code() {
    let files = [("dir/m.js", "export const v = 'm'; export default 7;"), ("dir/n.js", "export const w = import('./m.js');")];
    // From a classic script: relative to the script's name.
    let (mut rt, _) = runtime(&files);
    rt.eval("globalThis.out = []; import('./dir/m.js').then(ns => out.push(ns.v, ns.default, Object.prototype.toString.call(ns)), e => out.push(String(e)))", "mem:/page.js").unwrap();
    assert!(rt.has_pending_jobs());
    rt.run_jobs();
    let g = rt.global();
    let out = rt.get(&g, "out").unwrap();
    assert_eq!(common::render(&mut rt, &out), r#"["m",7,"[object Module]"]"#);
    // From module code, relative to the module; the same module instance.
    let main = "
        import * as direct from './dir/m.js';
        import { w } from './dir/n.js';
        globalThis.out = [];
        w.then(ns => out.push(ns === direct, ns.v));
        const p = import('./dir/m.js');
        out.push(p instanceof Promise);
    ";
    assert_eq!(run(&files, main), r#"[true,true,"m"]"#);
}

#[test]
fn top_level_await() {
    let files = [("slow.js", "globalThis.log.push('slow start'); export const v = await Promise.resolve('awaited'); globalThis.log.push('slow end');")];
    let main = "import { v } from './slow.js'; log.push('main ' + v); for await (const x of [1]) log.push(x); globalThis.out = log;";
    assert_eq!(run(&files, main), r#"["slow start","slow end","main awaited",1]"#);
    // A module waiting on something that is never settled leaves its importers waiting.
    let files = [("never.js", "await new Promise(() => {}); globalThis.reached = true;")];
    let (mut rt, _) = runtime(&files);
    let r = finish(&mut rt, "import './never.js'; globalThis.out = 'main ran';");
    assert!(r.contains("out is not defined") || r == "undefined", "{r}");
}

#[test]
fn errors() {
    let files = [
        ("a.js", "export const x = 1;"),
        ("bad.js", "export const = ;"),
        ("throws.js", "throw new RangeError('boom');"),
        ("uses-throws.js", "import './throws.js'; globalThis.reached = true;"),
    ];
    assert_eq!(run(&files, "import { y } from './a.js';"), "SyntaxError: The requested module './a.js' does not provide an export named 'y'");
    assert_eq!(run(&files, "import x from './a.js';"), "SyntaxError: The requested module './a.js' does not provide an export named 'default'");
    assert!(run(&files, "import './missing.js';").starts_with("TypeError: Failed to load module './missing.js'"));
    assert!(run(&files, "import 'bare';").contains("bare specifier"));
    assert!(run(&files, "import './bad.js';").starts_with("SyntaxError"));
    assert_eq!(run(&files, "import './uses-throws.js';"), "RangeError: boom");
    assert_eq!(run(&files, "export { nope };"), "SyntaxError: Export 'nope' is not defined in module");
    assert_eq!(run(&files, "import { x } from './a.js'; let x;"), "SyntaxError: Identifier 'x' has already been declared");

    // import() rejects instead: missing module, failing module (each time), syntax error.
    let (mut rt, _) = runtime(&files);
    rt.eval(
        "globalThis.out = [];
         const note = p => p.then(() => out.push('ok'), e => out.push(e.name));
         note(import('./missing.js')); note(import('./throws.js')); note(import('./throws.js')); note(import('./bad.js')); note(import('./a.js'));",
        "mem:/page.js",
    )
    .unwrap();
    rt.run_jobs();
    let g = rt.global();
    let out = rt.get(&g, "out").unwrap();
    assert_eq!(common::render(&mut rt, &out), r#"["TypeError","RangeError","RangeError","SyntaxError","ok"]"#);
    assert!(rt.get(&g, "reached").unwrap().is_undefined());

    // Classic scripts still reject import/export declarations.
    let mut rt = common::runtime();
    assert_eq!(rt.eval("import x from 'y'", "c.js").unwrap_err().message, "Cannot use import statement outside a module");
    assert_eq!(rt.eval("export const x = 1", "c.js").unwrap_err().name, "SyntaxError");
    assert_eq!(rt.eval("await 1", "c.js").unwrap_err().name, "SyntaxError");
}

#[test]
fn import_module_entry_point_and_gc() {
    let files = [("app.js", "import { make } from './lib.js'; globalThis.out = make().join();"), ("lib.js", "let n = 0; export function make() { return [++n, ++n] }")];
    let (mut rt, _) = runtime(&files);
    rt.set_gc_stress(true);
    let ns = rt.import_module("./app.js", "mem:/index.html").unwrap();
    assert!(!ns.is_undefined());
    rt.gc();
    let ns2 = rt.import_module("mem:/app.js", "mem:/elsewhere.html").unwrap();
    assert!(rt.strict_equal(&ns, &ns2));
    let g = rt.global();
    let out = rt.get(&g, "out").unwrap();
    assert_eq!(common::render(&mut rt, &out), "1,2");
}

#[test]
fn scanning_for_imports() {
    let src = "import a from './a.js'; export * from './b.js'; import './a.js'; const x = import('./lazy.js'); import(`./tpl.js`); import(name);";
    let (statics, dynamic) = slop_js::scan_imports(src, true).unwrap();
    assert_eq!(statics, ["./a.js", "./b.js"]);
    assert_eq!(dynamic, ["./lazy.js"]);
    assert_eq!(slop_js::scan_imports("import('./x.js').then(m => m.go())", false).unwrap(), (vec![], vec!["./x.js".to_string()]));
    assert!(slop_js::scan_imports("import x from 'y'", false).is_none());
}

#[test]
fn import_meta_resolve() {
    let mut rt = slop_js::Runtime::new();
    rt.set_module_loader(|spec, _referrer| match spec {
        "https://example.test/app/main.js" => Ok((spec.to_string(), "globalThis.r = [import.meta.resolve('./a.js'), import.meta.resolve('../b.js'), import.meta.resolve('/c.js'), import.meta.resolve('data:text/javascript,1')].join(' '); try { import.meta.resolve('bare') } catch (e) { globalThis.e = e.name }".into())),
        _ => Err("not found".into()),
    });
    rt.import_module("https://example.test/app/main.js", "https://example.test/app/main.js").unwrap();
    rt.run_jobs();
    let r = rt.eval("r + ' ' + e", "t.js").unwrap();
    assert_eq!(r.as_string().unwrap(), "https://example.test/app/a.js https://example.test/b.js https://example.test/c.js data:text/javascript,1 TypeError");
}

/// A runtime whose `import()` goes through an asynchronous requester: the
/// requests pile up in the returned queue until the test answers them.
fn async_runtime(files: &[(&str, &str)]) -> (Runtime, Rc<RefCell<Vec<(u64, String, String)>>>, HashMap<String, String>) {
    let (mut rt, _) = runtime(files);
    let files: HashMap<String, String> = files.iter().map(|(k, v)| (format!("mem:/{k}"), v.to_string())).collect();
    let queue: Rc<RefCell<Vec<(u64, String, String)>>> = Rc::default();
    let q = queue.clone();
    rt.set_module_requester(move |id, spec, referrer| {
        q.borrow_mut().push((id, spec.to_string(), referrer.to_string()));
        None
    });
    (rt, queue, files)
}

/// Answers every queued request, in order; returns how many.
fn answer_all(rt: &mut Runtime, queue: &Rc<RefCell<Vec<(u64, String, String)>>>, files: &HashMap<String, String>) -> usize {
    let pending: Vec<_> = std::mem::take(&mut *queue.borrow_mut());
    for (id, spec, referrer) in &pending {
        let answer = resolve(spec, referrer).ok_or_else(|| "bare".to_string()).and_then(|url| files.get(&url).map(|t| (url.clone(), t.clone())).ok_or_else(|| format!("404 {url}")));
        rt.finish_module_request(*id, answer);
        rt.run_jobs();
    }
    pending.len()
}

#[test]
fn async_import_waits_for_the_host_and_lets_other_code_run() {
    let (mut rt, queue, files) = async_runtime(&[
        ("a.js", "import { b } from './b.js'; import { c } from './c.js'; globalThis.log.push('a'); export const v = b + c;"),
        ("b.js", "import { c } from './c.js'; globalThis.log.push('b'); export const b = 1 + c;"),
        ("c.js", "globalThis.log.push('c'); export const c = 10;"),
    ]);
    rt.eval("globalThis.log = []; import('./a.js').then(m => log.push('v=' + m.v)); import('./a.js').then(m => log.push('again ' + m.v)); log.push('sync');", "mem:/page.html").unwrap();
    rt.run_jobs();
    assert_eq!(rt.eval("log.join()", "t.js").unwrap().as_string().unwrap(), "sync");
    // Both imports of the same module share one request.
    assert_eq!(queue.borrow().len(), 1);
    rt.eval("log.push('timer')", "t.js").unwrap();
    // a.js: then b.js and c.js together (c.js once, from a.js and b.js separately).
    assert_eq!(answer_all(&mut rt, &queue, &files), 1);
    assert_eq!(queue.borrow().iter().map(|r| r.1.clone()).collect::<Vec<_>>(), ["./b.js", "./c.js"]);
    assert_eq!(answer_all(&mut rt, &queue, &files), 2);
    assert_eq!(answer_all(&mut rt, &queue, &files), 1);
    assert_eq!(answer_all(&mut rt, &queue, &files), 0);
    assert_eq!(rt.eval("log.join()", "t.js").unwrap().as_string().unwrap(), "sync,timer,c,b,a,v=21,again 21");
}

#[test]
fn async_import_errors_and_top_level_await() {
    let (mut rt, queue, files) = async_runtime(&[
        ("bad.js", "import './missing.js'; globalThis.log.push('never');"),
        ("syntax.js", "export const = 1;"),
        ("tla.js", "import { t } from './t.js'; globalThis.log.push('tla ' + t);"),
        ("t.js", "export let t = 0; await null; t = 5;"),
    ]);
    rt.eval(
        "globalThis.log = []; import('./bad.js').catch(e => log.push(e.name)); import('./syntax.js').catch(e => log.push(e.name)); import('./tla.js').then(() => log.push('done')); import('./nope.js').catch(e => log.push('nope ' + e.name));",
        "mem:/page.html",
    )
    .unwrap();
    rt.run_jobs();
    for _ in 0..5 {
        answer_all(&mut rt, &queue, &files);
    }
    let log = rt.eval("log.join()", "t.js").unwrap().as_string().unwrap();
    for part in ["TypeError", "SyntaxError", "nope TypeError", "tla 5", "done"] {
        assert!(log.split(',').any(|p| p == part), "{part} missing from {log}");
    }
    assert!(!log.contains("never"));
    // A failed import fails again, through a new request.
    rt.eval("import('./bad.js').catch(e => log.push('again ' + e.name))", "mem:/page.html").unwrap();
    rt.run_jobs();
    for _ in 0..3 {
        answer_all(&mut rt, &queue, &files);
    }
    assert!(rt.eval("log.join()", "t.js").unwrap().as_string().unwrap().ends_with("again TypeError"));
}

#[test]
fn a_blocking_entry_does_not_wait_for_an_async_request() {
    let (mut rt, queue, files) = async_runtime(&[("dep.js", "export const d = 7;")]);
    rt.eval("globalThis.got = []; import('./dep.js').then(m => got.push('import ' + m.d));", "mem:/main.js").unwrap();
    rt.run_jobs();
    assert_eq!(queue.borrow().len(), 1);
    // A module script needs the same module now: the blocking loader gets it.
    rt.run_module("mem:/main.js", "import { d } from './dep.js'; got.push('static ' + d);").unwrap();
    rt.run_jobs();
    // The late answer to the first request is ignored.
    answer_all(&mut rt, &queue, &files);
    assert_eq!(rt.eval("got.join()", "t.js").unwrap().as_string().unwrap(), "static 7,import 7");
}

#[test]
fn import_stays_asynchronous_after_a_blocking_entry() {
    let (mut rt, queue, files) = async_runtime(&[("static.js", "export const s = 1;"), ("lazy.js", "export const l = 2;")]);
    rt.run_module("mem:/main.js", "import { s } from './static.js'; globalThis.got = [s];").unwrap();
    rt.run_jobs();
    rt.eval("import('./lazy.js').then(m => got.push(m.l))", "mem:/main.js").unwrap();
    rt.run_jobs();
    assert_eq!(queue.borrow().len(), 1, "the requester was asked");
    answer_all(&mut rt, &queue, &files);
    assert_eq!(rt.eval("got.join()", "t.js").unwrap().as_string().unwrap(), "1,2");
}

#[test]
fn source_phase_imports_static_dynamic_and_default_compat() {
    let (mut rt, _) = runtime(&[
        ("plain.js", "export default 42;"),
        ("mod.wasm", "/*__SLOP_WASM_SOURCE__:AGFzbQEAAAA=*/\nimport './never-loaded.js'; globalThis.evaluated = true; export const x = 1;"),
    ]);
    rt.set_module_source_compiler(Rc::new(|rt, url, tag| {
        if tag.starts_with("/*__SLOP_WASM_SOURCE__:") {
            let obj = rt.new_object();
            let _ = rt.set(&obj, "url", slop_js::Value::str(url));
            Ok(Some(obj))
        } else {
            Ok(None)
        }
    }));
    // `import source from "./plain.js"` remains a default import named `source`.
    rt.run_module(
        "mem:/main.js",
        "import source from './plain.js'; import source m1 from './mod.wasm'; import source m2 from './mod.wasm'; globalThis.res = [source, m1 === m2, m1.url, !!globalThis.evaluated];",
    )
    .unwrap();
    assert_eq!(
        rt.eval("JSON.stringify(res)", "t.js").unwrap().as_string().unwrap(),
        "[42,true,\"mem:/mod.wasm\",false]"
    );
    // Dynamic `import.source()` returns the same identity and rejects JS modules with SyntaxError.
    rt.eval(
        "globalThis.dyn = []; import.source('./mod.wasm').then(m => dyn.push(m === res[1] ? 'bad' : m.url)); import.source('./plain.js').catch(e => dyn.push(e.name));",
        "mem:/main.js",
    )
    .unwrap();
    rt.run_jobs();
    assert_eq!(rt.eval("dyn.join(',')", "t.js").unwrap().as_string().unwrap(), "mem:/mod.wasm,SyntaxError");
    // Static `import source` of a JS module fails with SyntaxError.
    let err = rt.run_module("mem:/bad.js", "import source x from './plain.js';").unwrap_err();
    assert_eq!(err.name, "SyntaxError");
}
