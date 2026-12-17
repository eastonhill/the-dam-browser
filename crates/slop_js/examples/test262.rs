//! Runs a slice of test262 (https://github.com/tc39/test262) and prints pass rates.
//!
//! ```sh
//! cargo run -p slop_js --release --example test262 -- /path/to/test262 \
//!     language/expressions built-ins/Array [--fail-log failures.txt] [--filter substr] [--jobs N]
//! ```
//!
//! Each test gets a fresh `Runtime`, the harness files it asks for, a step
//! budget and a time limit. Module tests load their fixtures from the test's
//! directory. Tests for features the engine deliberately lacks (tail calls, ...)
//! are counted as skipped.

use slop_js::{Runtime, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A broadcast to the agents: the buffer's block, its fixed length (None
/// for a growable one) and the number.
type Broadcast = (Arc<slop_js::slop_shmem::SharedMemory>, Option<usize>, Value2);

/// A number or BigInt that crosses threads (`Value` cannot).
#[derive(Clone)]
enum Value2 {
    Num(f64),
    Big(String),
}

/// The agents a test started ($262.agent, test262 INTERPRETING.md): their
/// inboxes, how many took the last broadcast, and their reports.
#[derive(Default)]
struct Hub {
    inboxes: Mutex<Vec<mpsc::Sender<Broadcast>>>,
    received: AtomicUsize,
    reports: Mutex<std::collections::VecDeque<String>>,
    stop: AtomicBool,
    interrupts: Mutex<Vec<Arc<AtomicBool>>>,
}

impl Hub {
    fn shut_down(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Ok(mut i) = self.inboxes.lock() {
            i.clear();
        }
        if let Ok(list) = self.interrupts.lock() {
            for f in list.iter() {
                f.store(true, Ordering::SeqCst);
            }
        }
    }
}

fn monotonic_now(rt: &mut Runtime) -> Value {
    thread_local!(static START: Instant = Instant::now());
    let _ = rt;
    Value::Number(START.with(|s| s.elapsed().as_secs_f64() * 1000.0).floor())
}

fn sleep_fn(rt: &mut Runtime, args: &[Value]) {
    let ms = args.first().map(|a| rt.to_number(a)).unwrap_or(0.0);
    if ms.is_finite() && ms > 0.0 {
        std::thread::sleep(Duration::from_secs_f64(ms.min(10_000.0) / 1000.0));
    }
}

/// The functions both the main agent's and a started agent's `$262.agent` have.
fn agent_common(rt: &mut Runtime, agent: &Value) {
    let sleep = rt.new_function("sleep", 1, |rt, _this, args| {
        sleep_fn(rt, args);
        Ok(Value::Undefined)
    });
    let _ = rt.set(agent, "sleep", sleep);
    let now = rt.new_function("monotonicNow", 0, |rt, _this, _args| Ok(monotonic_now(rt)));
    let _ = rt.set(agent, "monotonicNow", now);
}

/// The script of an agent started with `$262.agent.start`, on a thread of its own.
fn run_agent(source: String, hub: Arc<Hub>, inbox: mpsc::Receiver<Broadcast>) {
    let mut rt = Runtime::new();
    rt.set_budget(Some(30_000_000));
    rt.set_time_limit(Some(Duration::from_secs(10)));
    rt.set_console_sink(|_, _| {});
    if let Ok(mut list) = hub.interrupts.lock() {
        list.push(rt.interrupt_handle());
    }
    let global = rt.global();
    let host = rt.new_object();
    let agent = rt.new_object();
    agent_common(&mut rt, &agent);
    let callback: Rc<RefCell<Option<slop_js::RootId>>> = Rc::default();
    let cb = callback.clone();
    let receive = rt.new_function("receiveBroadcast", 1, move |rt, _this, args| {
        let f = args.first().cloned().unwrap_or(Value::Undefined);
        *cb.borrow_mut() = Some(rt.root(f));
        Ok(Value::Undefined)
    });
    let _ = rt.set(&agent, "receiveBroadcast", receive);
    let h2 = hub.clone();
    let report = rt.new_function("report", 1, move |rt, _this, args| {
        let s = args.first().map(|a| rt.to_string(a)).unwrap_or_default();
        if let Ok(mut r) = h2.reports.lock() {
            r.push_back(s);
        }
        Ok(Value::Undefined)
    });
    let _ = rt.set(&agent, "report", report);
    let leaving = rt.new_function("leaving", 0, |_rt, _this, _args| Ok(Value::Undefined));
    let _ = rt.set(&agent, "leaving", leaving);
    let _ = rt.set(&host, "agent", agent);
    let _ = rt.set(&global, "$262", host);
    if rt.eval(&source, "<agent>").is_err() {
        return;
    }
    rt.run_jobs();
    let Some(f) = callback.borrow().as_ref().map(|r| rt.rooted(*r)) else { return };
    while !hub.stop.load(Ordering::SeqCst) {
        let msg = match inbox.recv_timeout(Duration::from_millis(50)) {
            Ok(m) => m,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(_) => return,
        };
        let (mem, len, n) = msg;
        let sab = rt.new_shared_array_buffer(mem, len);
        let n = match n {
            Value2::Num(x) => Value::Number(x),
            Value2::Big(b) => rt.eval(&format!("{b}n"), "<n>").unwrap_or(Value::Undefined),
        };
        hub.received.fetch_add(1, Ordering::SeqCst);
        let _ = rt.call(&f, &Value::Undefined, &[sab, n]);
        rt.run_jobs();
        // Settle asynchronous waits (and their reactions) until none are left.
        let end = Instant::now() + Duration::from_secs(10);
        while rt.pending_async_waits() > 0 && !hub.stop.load(Ordering::SeqCst) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(1));
            rt.run_jobs();
        }
        if rt.is_terminated() {
            return;
        }
    }
}

/// `$262.agent` of the test's own (main) agent.
fn main_agent(rt: &mut Runtime, agent: &Value, hub: &Arc<Hub>) {
    agent_common(rt, agent);
    let h = hub.clone();
    let start = rt.new_function("start", 1, move |rt, _this, args| {
        let source = args.first().map(|a| rt.to_string(a)).unwrap_or_default();
        let (tx, rx) = mpsc::channel();
        if let Ok(mut i) = h.inboxes.lock() {
            i.push(tx);
        }
        let h2 = h.clone();
        let _ = std::thread::Builder::new().stack_size(64 << 20).spawn(move || run_agent(source, h2, rx));
        Ok(Value::Undefined)
    });
    let _ = rt.set(agent, "start", start);
    let h = hub.clone();
    let broadcast = rt.new_function("broadcast", 2, move |rt, _this, args| {
        let buf = args.first().cloned().unwrap_or(Value::Undefined);
        let Some((mem, len)) = rt.shared_array_buffer_memory(&buf) else {
            return Err(rt.throw_type_error("broadcast: not a SharedArrayBuffer"));
        };
        let n = match args.get(1) {
            Some(v @ Value::BigInt(_)) => Value2::Big(rt.to_string(v)),
            Some(v) => Value2::Num(rt.to_number(v)),
            None => Value2::Num(0.0),
        };
        let inboxes: Vec<_> = h.inboxes.lock().map(|i| i.clone()).unwrap_or_default();
        h.received.store(0, Ordering::SeqCst);
        let mut sent = 0;
        for tx in &inboxes {
            if tx.send((mem.clone(), len, n.clone())).is_ok() {
                sent += 1;
            }
        }
        // Until every agent has the message (it may be blocked in a wait after).
        let end = Instant::now() + Duration::from_secs(10);
        while h.received.load(Ordering::SeqCst) < sent && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(Value::Undefined)
    });
    let _ = rt.set(agent, "broadcast", broadcast);
    let h = hub.clone();
    let get_report = rt.new_function("getReport", 0, move |_rt, _this, _args| {
        Ok(h.reports.lock().ok().and_then(|mut r| r.pop_front()).map_or(Value::Null, |s| Value::str(&s)))
    });
    let _ = rt.set(agent, "getReport", get_report);
}

const UNSUPPORTED: &[&str] = &[
    "tail-call-optimization",
    "Temporal",
    "decorators",
    "ShadowRealm",
    "json-modules",
    "source-phase-imports",
    "import-attributes",
    "import-defer",
    "IsHTMLDDA",
    "cross-realm",
    "json-parse-with-source",
    "upsert",
    "iterator-sequencing",
    "Intl",
    "caller",
    "symbols-as-weakmap-keys",
    "nonextensible-applies-to-private",
    "immutable-arraybuffer",
    "await-dictionary",
    "joint-iteration",
    "canonical-tz",
    "legacy-regexp",
    "regexp-unicode-property-escapes",
];

#[derive(Default, Clone)]
struct Meta {
    includes: Vec<String>,
    flags: Vec<String>,
    features: Vec<String>,
    negative_type: Option<String>,
}

fn parse_list(s: &str) -> Vec<String> {
    s.trim().trim_start_matches('[').trim_end_matches(']').split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect()
}

fn parse_meta(src: &str) -> Meta {
    let mut m = Meta::default();
    let start = match src.find("/*---") {
        Some(s) => s + 5,
        None => return m,
    };
    let end = match src[start..].find("---*/") {
        Some(e) => start + e,
        None => return m,
    };
    let mut key = String::new();
    // Split on CR too: some tests use bare CR line terminators.
    for line in src[start..end].split(['\n', '\r']) {
        let t = line.trim();
        let top = !line.starts_with(' ') && !line.starts_with('\t');
        if top {
            if let Some((k, v)) = t.split_once(':') {
                key = k.trim().to_string();
                let v = v.trim();
                match key.as_str() {
                    "includes" => m.includes.extend(parse_list(v)),
                    "flags" => m.flags.extend(parse_list(v)),
                    "features" => m.features.extend(parse_list(v)),
                    _ => {}
                }
                continue;
            }
        }
        if let Some(item) = t.strip_prefix("- ") {
            match key.as_str() {
                "includes" => m.includes.push(item.trim().to_string()),
                "flags" => m.flags.push(item.trim().to_string()),
                "features" => m.features.push(item.trim().to_string()),
                _ => {}
            }
        } else if key == "negative" {
            if let Some(v) = t.strip_prefix("type:") {
                m.negative_type = Some(v.trim().to_string());
            }
        }
    }
    m
}

fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = match std::fs::read_dir(dir) {
        Ok(rd) => rd.filter_map(|e| e.ok().map(|e| e.path())).collect(),
        Err(_) => return,
    };
    entries.sort();
    for p in entries {
        if p.is_dir() {
            collect(&p, out);
        } else if p.extension().map(|e| e == "js").unwrap_or(false) && !p.to_string_lossy().contains("_FIXTURE") {
            out.push(p);
        }
    }
}

enum Outcome {
    Pass,
    Fail(String),
    Skip,
}

/// Builds the `$262` host object for `global`'s realm (test262 INTERPRETING.md).
fn make_262(rt: &mut Runtime, global: &Value, hub: Option<&Arc<Hub>>) -> Value {
    let g = global.clone();
    rt.in_realm(global, move |rt| {
        let host = rt.new_object();
        let _ = rt.set(&host, "global", g.clone());
        let g_eval = g.clone();
        let eval_script = rt.new_function("evalScript", 1, move |rt, _this, args| {
            let s = args.first().map(|a| rt.to_string(a)).unwrap_or_default();
            rt.in_realm(&g_eval, |rt| rt.eval(&s, "<evalScript>")).map_err(|e| e.value)
        });
        let _ = rt.set(&host, "evalScript", eval_script);
        let gc = rt.new_function("gc", 0, |rt, _this, _args| {
            rt.gc();
            Ok(Value::Undefined)
        });
        let _ = rt.set(&host, "gc", gc);
        let detach = rt.new_function("detachArrayBuffer", 1, |rt, _this, args| {
            let b = args.first().cloned().unwrap_or(Value::Undefined);
            if rt.detach_array_buffer(&b) { Ok(Value::Null) } else { Err(rt.throw_type_error("not an ArrayBuffer")) }
        });
        let _ = rt.set(&host, "detachArrayBuffer", detach);
        let create_realm = rt.new_function("createRealm", 0, |rt, _this, _args| {
            let new_global = rt.new_realm();
            Ok(make_262(rt, &new_global, None))
        });
        let _ = rt.set(&host, "createRealm", create_realm);
        if let Some(hub) = hub {
            let agent = rt.new_object();
            main_agent(rt, &agent, hub);
            let _ = rt.set(&host, "agent", agent);
        }
        let _ = rt.set(&g, "$262", host.clone());
        host
    })
}

fn run_test(path: &Path, harness: &HashMap<String, String>) -> Outcome {
    let src = match std::fs::read(path) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) => return Outcome::Fail(format!("read error: {e}")),
    };
    let meta = parse_meta(&src);
    let is_module = meta.flags.iter().any(|f| f == "module");
    if meta.features.iter().any(|f| UNSUPPORTED.contains(&f.as_str()) || f.starts_with("Intl")) {
        return Outcome::Skip;
    }
    let strict = meta.flags.iter().any(|f| f == "onlyStrict");
    let raw = meta.flags.iter().any(|f| f == "raw");
    let is_async = meta.flags.iter().any(|f| f == "async");

    let mut rt = Runtime::new();
    // The main agent can block (as a shell's does) unless the test says it cannot.
    rt.set_can_block(!meta.flags.iter().any(|f| f == "CanBlockIsFalse"));
    rt.set_module_loader(load_fixture);
    rt.set_budget(Some(30_000_000));
    if std::env::var("SLOP_GC_STRESS").is_ok() {
        rt.set_gc_stress(true);
    }
    rt.set_time_limit(Some(std::time::Duration::from_secs(10)));
    let printed: Rc<RefCell<Vec<String>>> = Rc::default();
    let p2 = printed.clone();
    rt.set_console_sink(|_, _| {});
    let print = rt.new_function("print", 1, move |rt, _this, args| {
        let s = args.first().map(|a| rt.to_string(a)).unwrap_or_default();
        p2.borrow_mut().push(s);
        Ok(Value::Undefined)
    });
    let global = rt.global();
    let _ = rt.set(&global, "print", print);
    // $262
    let hub = Arc::new(Hub::default());
    let _ = make_262(&mut rt, &global, Some(&hub));

    if !raw {
        let mut incs: Vec<&str> = vec!["assert.js", "sta.js"];
        if is_async {
            incs.push("doneprintHandle.js");
        }
        for i in &meta.includes {
            incs.push(i);
        }
        for inc in incs {
            match harness.get(inc) {
                Some(code) => {
                    if let Err(e) = rt.eval(code, inc) {
                        return Outcome::Fail(format!("harness {inc}: {e}"));
                    }
                }
                None => return Outcome::Fail(format!("missing harness file {inc}")),
            }
        }
    }
    let code = if strict && !raw { format!("\"use strict\";\n{src}") } else { src };
    // The full path: dynamic import() resolves against it.
    // Always `/`-separated: module specifiers are resolved against it as URLs
    // (on Windows a `\` path never matched its own module map key).
    let name = path.to_string_lossy().replace('\\', "/");
    // A module test is loaded by URL, so that it can import itself.
    let mut r = if is_module { rt.import_module(&name, &name).map(|_| Value::Undefined) } else { rt.eval(&code, &name) };
    rt.run_jobs();
    // Atomics.waitAsync promises settle over time: keep the event loop
    // turning while there are any (up to the time limit).
    let end = Instant::now() + Duration::from_secs(10);
    while rt.pending_async_waits() > 0 && !rt.is_terminated() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(1));
        rt.run_jobs();
    }
    hub.shut_down();
    if is_module && r.is_ok() {
        // An evaluation that failed after a top-level await.
        if let Some((_, reason)) = rt.take_unhandled_rejections().into_iter().next() {
            r = Err(rt.to_js_error(reason));
        }
    }
    match (&meta.negative_type, r) {
        (Some(want), Err(e)) => {
            if e.terminated {
                Outcome::Fail("terminated (budget)".into())
            } else if &e.name == want
                || rt
                    .get(&e.value, "constructor")
                    .ok()
                    .and_then(|c| rt.get(&c, "name").ok())
                    .and_then(|n| n.as_string())
                    .as_deref()
                    == Some(want.as_str())
            {
                Outcome::Pass
            } else {
                Outcome::Fail(format!("expected {want}, got {e}"))
            }
        }
        (Some(want), Ok(_)) => Outcome::Fail(format!("expected {want}, but no error was thrown")),
        (None, Err(e)) => Outcome::Fail(format!("{e}")),
        (None, Ok(_)) => {
            if is_async {
                let out = printed.borrow();
                if out.iter().any(|l| l == "Test262:AsyncTestComplete") {
                    Outcome::Pass
                } else {
                    let msg = out.iter().find(|l| l.starts_with("Test262:AsyncTestFailure")).cloned().unwrap_or_else(|| "async test did not complete".into());
                    Outcome::Fail(msg)
                }
            } else {
                Outcome::Pass
            }
        }
    }
}

/// Module loader: specifiers relative to the importing file's directory.
fn load_fixture(spec: &str, referrer: &str) -> Result<(String, String), String> {
    let dir = Path::new(referrer).parent().ok_or("no directory")?;
    // A test module imports itself by its full name (`C:/…` on Windows).
    if Path::new(spec).is_absolute() && !spec.starts_with('/') {
        let text = std::fs::read_to_string(spec).map_err(|e| format!("{spec}: {e}"))?;
        return Ok((spec.to_string(), text));
    }
    let mut path = if spec.starts_with('/') { PathBuf::from("/") } else { dir.to_path_buf() };
    for part in spec.split('/') {
        match part {
            "." | "" => {}
            ".." => {
                path.pop();
            }
            p => path.push(p),
        }
    }
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok((path.to_string_lossy().replace('\\', "/"), text))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("usage: test262 <test262-root> <dir-under-test/>... [--fail-log file] [--filter substr] [--jobs N]");
        std::process::exit(2);
    }
    // Absolute, so that test names (and module specifiers) do not depend on
    // the working directory.
    let root = std::path::absolute(&args[0]).unwrap_or_else(|_| PathBuf::from(&args[0]));
    let mut dirs = Vec::new();
    let mut fail_log: Option<String> = None;
    let mut filter: Option<String> = None;
    let mut jobs = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--fail-log" => {
                i += 1;
                fail_log = args.get(i).cloned();
            }
            "--filter" => {
                i += 1;
                filter = args.get(i).cloned();
            }
            "--jobs" => {
                i += 1;
                jobs = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(jobs);
            }
            d => dirs.push(d.to_string()),
        }
        i += 1;
    }
    let mut harness = HashMap::new();
    if let Ok(rd) = std::fs::read_dir(root.join("harness")) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().map(|x| x == "js").unwrap_or(false) {
                if let (Some(n), Ok(b)) = (p.file_name(), std::fs::read(&p)) {
                    harness.insert(n.to_string_lossy().into_owned(), String::from_utf8_lossy(&b).into_owned());
                }
            }
        }
    }
    let harness = Arc::new(harness);
    let mut failures: Vec<String> = Vec::new();
    let (mut tp, mut tf, mut ts) = (0usize, 0usize, 0usize);
    for d in &dirs {
        let mut files = Vec::new();
        collect(&root.join("test").join(d), &mut files);
        if let Some(f) = &filter {
            files.retain(|p| p.to_string_lossy().contains(f.as_str()));
        }
        let queue = Arc::new(Mutex::new(files.into_iter().rev().collect::<Vec<_>>()));
        let results: Arc<Mutex<Vec<(PathBuf, Outcome)>>> = Arc::default();
        let mut handles = Vec::new();
        for _ in 0..jobs {
            let queue = queue.clone();
            let results = results.clone();
            let harness = harness.clone();
            let h = std::thread::Builder::new().stack_size(64 << 20).spawn(move || {
                loop {
                    let next = queue.lock().ok().and_then(|mut q| q.pop());
                    let path = match next {
                        Some(p) => p,
                        None => break,
                    };
                    if std::env::var("T262_TRACE").is_ok() {
                        eprintln!("START {}", path.display());
                    }
                    let p2 = path.clone();
                    let h2 = harness.clone();
                    let r = std::panic::catch_unwind(move || run_test(&p2, &h2));
                    let outcome = match r {
                        Ok(o) => o,
                        Err(_) => Outcome::Fail("PANIC".into()),
                    };
                    if let Ok(mut res) = results.lock() {
                        res.push((path, outcome));
                    }
                }
            });
            if let Ok(h) = h {
                handles.push(h);
            }
        }
        for h in handles {
            let _ = h.join();
        }
        let (mut p, mut f, mut s) = (0, 0, 0);
        let mut res = match results.lock() {
            Ok(mut r) => std::mem::take(&mut *r),
            Err(_) => Vec::new(),
        };
        res.sort_by(|a, b| a.0.cmp(&b.0));
        for (path, o) in res {
            match o {
                Outcome::Pass => p += 1,
                Outcome::Skip => s += 1,
                Outcome::Fail(msg) => {
                    f += 1;
                    let rel = path.strip_prefix(&root).unwrap_or(&path).display().to_string();
                    failures.push(format!("{rel}\t{}", msg.replace('\n', " ")));
                }
            }
        }
        let total = p + f;
        println!("{:<34} pass {:>6} / {:<6} ({:>5.1}%)  skipped {}", d, p, total, if total > 0 { 100.0 * p as f64 / total as f64 } else { 0.0 }, s);
        tp += p;
        tf += f;
        ts += s;
    }
    let total = tp + tf;
    println!("{:<34} pass {:>6} / {:<6} ({:>5.1}%)  skipped {}", "TOTAL", tp, total, if total > 0 { 100.0 * tp as f64 / total as f64 } else { 0.0 }, ts);
    if let Some(path) = fail_log {
        let _ = std::fs::write(path, failures.join("\n"));
    }
}
