//! Tiny harness: evaluate JS, render the completion value (or the uncaught
//! error) as a string, compare.
#![allow(dead_code)]

use slop_js::{Runtime, Value};

const PRELUDE: &str = r#"
var log = [];
function assert(c, msg) { if (!c) throw new Error('assertion failed' + (msg ? ': ' + msg : '')); }
function show(v) {
  if (typeof v === 'string') return JSON.stringify(v);
  if (typeof v === 'object' && v !== null) { try { return JSON.stringify(v); } catch (e) { return String(v); } }
  if (v === 0 && 1 / v < 0) return '-0';
  return String(v);
}
function assertEq(a, b, msg) {
  if (show(a) !== show(b)) throw new Error((msg ? msg + ': ' : '') + 'expected ' + show(b) + ', got ' + show(a));
}
function assertThrows(f, C, msg) {
  try { f(); } catch (e) {
    if (C && !(e instanceof C)) throw new Error((msg || '') + ' wrong error type: ' + e);
    return e;
  }
  throw new Error((msg || '') + ' did not throw');
}
"#;

pub fn runtime() -> Runtime {
    let mut rt = Runtime::new();
    rt.set_console_sink(|_, _| {});
    if std::env::var("SLOP_GC_STRESS").is_ok() {
        rt.set_gc_stress(true);
    }
    rt.eval(PRELUDE, "prelude.js").expect("prelude");
    rt
}

pub fn render(rt: &mut Runtime, v: &Value) -> String {
    match v {
        Value::Object(_) if !rt.is_function(v) && !rt.is_error(v) => match rt.json_stringify(v) {
            Ok(Some(s)) => s,
            _ => rt.to_string(v),
        },
        Value::Number(n) if *n == 0.0 && n.is_sign_negative() => "-0".into(),
        other => rt.to_string(other),
    }
}

/// Evaluates `src` in a fresh runtime; uncaught errors render as "Name: message".
pub fn eval(src: &str) -> String {
    let mut rt = runtime();
    let r = rt.eval(src, "test.js");
    rt.run_jobs();
    match r {
        Ok(v) => render(&mut rt, &v),
        Err(e) => {
            if e.message.is_empty() {
                e.name.clone()
            } else {
                format!("{}: {}", e.name, e.message)
            }
        }
    }
}

/// Runs each (source, expected) pair in its own runtime.
#[track_caller]
pub fn check(cases: &[(&str, &str)]) {
    let mut failures = Vec::new();
    for (src, want) in cases {
        let got = eval(src);
        if got != *want {
            failures.push(format!("  {src}\n    expected: {want}\n    got:      {got}"));
        }
    }
    if !failures.is_empty() {
        panic!("{} of {} cases failed:\n{}", failures.len(), cases.len(), failures.join("\n"));
    }
}

/// Runs a script full of assert()/assertEq() calls; any throw fails the test.
#[track_caller]
pub fn run(src: &str) {
    let mut rt = runtime();
    if let Err(e) = rt.eval(src, "test.js") {
        panic!("script threw: {e}\n{}", e.stack);
    }
    rt.run_jobs();
    let pending = rt.take_unhandled_rejections();
    if let Some((_, reason)) = pending.first() {
        let s = rt.inspect_value(reason);
        panic!("unhandled rejection: {s}");
    }
}

/// Evaluates, drains the job queue, then returns `log.join(',')`.
pub fn eval_log(src: &str) -> String {
    let mut rt = runtime();
    if let Err(e) = rt.eval(src, "test.js") {
        return format!("{}: {}", e.name, e.message);
    }
    rt.run_jobs();
    match rt.eval("log.join(',')", "log.js") {
        Ok(v) => rt.to_string(&v),
        Err(e) => format!("{e}"),
    }
}
