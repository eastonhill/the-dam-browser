//! Fuzzilli target for `slop_js`, with differential checking of the JIT.
//!
//! Every program runs twice in a fresh runtime each time: once with the JIT
//! off (the bytecode interpreter only) and once with the JIT compiling every
//! function on its first call. Anything the program can observe (console
//! output, `fuzzilli('FUZZILLI_PRINT', ...)`, the completion value or the
//! uncaught exception, and the values left in Fuzzilli's `vN` variables) must
//! be the same both times. If it is not, the JIT (or the interpreter) computed
//! something wrong: the target aborts, and Fuzzilli records the program as a
//! crash. Plain crashes (panics, segfaults, debug assertions) are caught too.
//!
//! ```text
//! slop_fuzzilli --reprl [--no-diff]   # driven by Fuzzilli over REPRL
//! slop_fuzzilli [--no-diff] file.js   # replay one program, show any divergence
//! slop_fuzzilli --selftest            # check that divergences are detected
//! ```
//!
//! `SLOP_FUZZ_RUN_MS` limits each run (default 400 ms); a run that hits it,
//! or a program that can observe the garbage collector (`WeakRef`,
//! `FinalizationRegistry`), is not compared.

use slop_js::{Runtime, Value};
use std::cell::RefCell;
use std::fs::File;
use std::io::{Read, Write};
use std::mem::ManuallyDrop;
use std::os::fd::FromRawFd;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const REPRL_CRFD: i32 = 100;
const REPRL_CWFD: i32 = 101;
const REPRL_DRFD: i32 = 102;
const REPRL_DWFD: i32 = 103;
const REPRL_MAX_DATA_SIZE: usize = 16 << 20;

unsafe extern "C" {
    fn __sanitizer_cov_reset_edgeguards();
    fn slop_cov_edges_hit() -> u32;
    fn slop_cov_edges_total() -> u32;
    fn mmap(addr: *mut std::ffi::c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut std::ffi::c_void;
}

/// What one run of a program showed, line by line.
struct Outcome {
    lines: Vec<String>,
    threw: bool,
    /// Stopped by the time limit: not comparable.
    terminated: bool,
    /// Hit a JS stack overflow (even if caught): interpreter and JIT overflow
    /// at different recursion depths, so outcomes are not comparable.
    stack_overflow: bool,
}

/// Kills runs that take too long, through the runtime's interrupt flag
/// (checked at the VM's and the JIT's safepoints; a deadline would switch
/// off some JIT fast paths, so it is not used).
struct Watchdog {
    armed: Mutex<Option<(Instant, Arc<AtomicBool>)>>,
}

impl Watchdog {
    fn start() -> &'static Watchdog {
        let w: &'static Watchdog = Box::leak(Box::new(Watchdog { armed: Mutex::new(None) }));
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_millis(5));
                if let Some((deadline, flag)) = &*w.armed.lock().unwrap() {
                    if Instant::now() >= *deadline {
                        flag.store(true, Ordering::Relaxed);
                    }
                }
            }
        });
        w
    }
    fn arm(&self, limit: Duration, flag: Arc<AtomicBool>) {
        *self.armed.lock().unwrap() = Some((Instant::now() + limit, flag));
    }
    fn disarm(&self) {
        *self.armed.lock().unwrap() = None;
    }
}

/// Makes the runs repeatable: a seeded `Math.random`, a fixed clock.
const PRELUDE: &str = r#"(function () {
  let s = 0x2545F491;
  Math.random = function random() { s ^= s << 13; s ^= s >>> 17; s ^= s << 5; return (s >>> 0) / 4294967296; };
  const D = Date, T = 1700000000000;
  D.now = function now() { return T; };
  const P = new Proxy(D, {
    construct(t, a, n) { return Reflect.construct(t, a.length ? a : [T], n); },
    apply() { return new D(T).toString(); },
  });
  globalThis.Date = P;
  D.prototype.constructor = P;
  if (typeof console === 'object' && console) {
    console.time = console.timeLog = console.timeEnd = function () {};
  }
})();"#;

/// Fuzzilli names its variables `v0`, `v1`, ...: the ones a program declares
/// at the top level, read back after it ran.
fn variable_names(src: &str) -> Vec<u32> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'v' && (i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_' || b[i - 1] == b'$')) {
            let mut j = i + 1;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1 && (j == b.len() || !(b[j].is_ascii_alphanumeric() || b[j] == b'_' || b[j] == b'$')) {
                if let Ok(n) = src[i + 1..j].parse::<u32>() {
                    out.push(n);
                }
            }
            i = j.max(i + 1);
        } else {
            i += 1;
        }
    }
    out.sort_unstable();
    out.dedup();
    out.truncate(256);
    out
}

/// A script that describes each `vN` without calling the program's own
/// getters on plain objects (it reads data properties through descriptors).
fn dump_script(names: &[u32]) -> String {
    let mut s = String::from(
        r#"(function () {
  const prim = (x) => {
    const t = typeof x;
    if (x === null) return 'null';
    if (t === 'number') return Object.is(x, -0) ? '-0' : String(x);
    if (t === 'string') return JSON.stringify(x.length > 100 ? x.slice(0, 100) + '...' : x);
    if (t === 'bigint') return x + 'n';
    if (t === 'symbol') return 'symbol';
    if (t === 'undefined' || t === 'boolean') return String(x);
    if (t === 'function') return 'function';
    return null;
  };
  const desc = (x) => {
    const p = prim(x);
    if (p !== null) return p;
    let s = 'object';
    try {
      if (Array.isArray(x)) {
        s = 'array' + x.length + '[';
        const n = Math.min(x.length, 32);
        for (let i = 0; i < n; i++) {
          const d = Object.getOwnPropertyDescriptor(x, i);
          s += (d ? ('value' in d ? (prim(d.value) ?? 'object') : 'accessor') : 'hole') + ',';
        }
        s += ']';
      } else if (ArrayBuffer.isView(x) && !(x instanceof DataView)) {
        s = 'typed' + x.length + '[' + Array.prototype.slice.call(x, 0, 32).map((e) => prim(e)).join(',') + ']';
      } else {
        s += '{';
        for (const k of Object.getOwnPropertyNames(x).slice(0, 32)) {
          const d = Object.getOwnPropertyDescriptor(x, k);
          s += k + ':' + (d && 'value' in d ? (prim(d.value) ?? 'object') : 'accessor') + ',';
        }
        s += '}';
      }
    } catch (e) { s += '!'; }
    return s;
  };
  // A string, not an array: the program may have put setters on Array.prototype.
  let out = '';
"#,
    );
    for n in names {
        s.push_str(&format!("  try {{ out += 'v{n}=' + desc(v{n}) + '\\n'; }} catch (e) {{ out += 'v{n}=<unset>\\n'; }}\n"));
    }
    s.push_str("  return out;\n})()");
    s
}

fn observes_gc(src: &str) -> bool {
    src.contains("WeakRef") || src.contains("FinalizationRegistry")
}

struct Harness {
    watchdog: &'static Watchdog,
    run_limit: Duration,
    /// Where `FUZZILLI_PRINT` goes besides the transcript (Fuzzilli's fd 103).
    fuzzout: Option<ManuallyDrop<File>>,
}

impl Harness {
    fn run(&mut self, src: &str, jit: bool, selftest: bool) -> Outcome {
        // Interpreter only, or the JIT compiling everything on first call.
        slop_js::set_jit_config_override(Some((jit, 1)));
        let lines = Rc::new(RefCell::new(Vec::<String>::new()));
        let mut rt = Runtime::new();
        {
            let l = lines.clone();
            rt.set_console_sink(move |level, line| l.borrow_mut().push(format!("console.{level:?}: {line}")));
        }
        let g = rt.global();
        {
            let l = lines.clone();
            let out = self.fuzzout.as_ref().map(|f| f.try_clone().ok()).flatten().filter(|_| jit);
            let out = RefCell::new(out);
            let f = rt.new_function("fuzzilli", 2, move |rt, _, args| {
                let op = args.first().map(|v| rt.to_string(v)).unwrap_or_default();
                let arg = args.get(1).map(|v| rt.to_string(v)).unwrap_or_default();
                match op.as_str() {
                    "FUZZILLI_CRASH" => match arg.as_str() {
                        "0" => std::process::abort(),
                        "1" => unsafe { std::ptr::null_mut::<u64>().write_volatile(0x41) },
                        "2" => panic!("FUZZILLI_CRASH 2 (assertion)"),
                        _ => {}
                    },
                    "FUZZILLI_PRINT" => {
                        l.borrow_mut().push(format!("print: {arg}"));
                        if let Some(f) = out.borrow_mut().as_mut() {
                            let _ = writeln!(f, "{arg}");
                            let _ = f.flush();
                        }
                    }
                    _ => {}
                }
                Ok(Value::Undefined)
            });
            let _ = rt.set(&g, "fuzzilli", f);
            let gc = rt.new_function("gc", 0, |rt, _, _| {
                rt.gc();
                Ok(Value::Undefined)
            });
            let _ = rt.set(&g, "gc", gc);
            if selftest {
                // Only in --selftest: a value that differs between the two runs.
                let d = rt.new_function("__slopDiverge", 0, move |_, _, _| Ok(Value::Number(if jit { 1.0 } else { 0.0 })));
                let _ = rt.set(&g, "__slopDiverge", d);
            }
        }
        let _ = rt.eval(PRELUDE, "prelude.js");

        let interrupt = rt.interrupt_handle();
        self.watchdog.arm(self.run_limit, interrupt.clone());
        let mut threw = false;
        let mut terminated = false;
        match rt.eval(src, "fuzzilli.js") {
            Ok(v) => {
                let s = rt.inspect_value(&v);
                lines.borrow_mut().push(format!("completion: {s}"));
            }
            Err(e) => {
                threw = true;
                terminated |= e.terminated;
                lines.borrow_mut().push(format!("uncaught: {e}"));
            }
        }
        terminated |= interrupt.load(Ordering::Relaxed);
        if !terminated {
            rt.run_jobs();
            terminated |= interrupt.load(Ordering::Relaxed);
        }
        if !terminated {
            for (_, reason) in rt.take_unhandled_rejections() {
                // Fuzzilli counts an unhandled rejection as a failed execution, like d8.
                threw = true;
                let s = rt.inspect_value(&reason);
                lines.borrow_mut().push(format!("unhandled rejection: {s}"));
            }
            let names = variable_names(src);
            if !names.is_empty() {
                match rt.eval(&dump_script(&names), "dump.js") {
                    Ok(v) => {
                        let s = rt.to_string(&v);
                        lines.borrow_mut().extend(s.lines().map(str::to_string));
                    }
                    Err(e) => {
                        terminated |= e.terminated;
                        lines.borrow_mut().push(format!("dump failed: {e}"));
                    }
                }
            }
        }
        self.watchdog.disarm();
        terminated |= interrupt.load(Ordering::Relaxed);
        let stack_overflow = rt.hit_stack_overflow();
        drop(rt);
        let lines = std::mem::take(&mut *lines.borrow_mut());
        Outcome { lines, threw, terminated, stack_overflow }
    }

    /// Runs `src` with and without the JIT. Returns the JIT run's outcome and,
    /// if the two disagree, a report of where.
    fn execute(&mut self, src: &str, diff: bool, selftest: bool) -> (Outcome, Option<String>) {
        if !diff {
            return (self.run(src, true, selftest), None);
        }
        let interp = self.run(src, false, selftest);
        let jit = self.run(src, true, selftest);
        if interp.terminated
            || jit.terminated
            || interp.stack_overflow
            || jit.stack_overflow
            || observes_gc(src)
            || interp.lines == jit.lines
        {
            return (jit, None);
        }
        let mut report = String::from("=== slop_fuzzilli: interpreter and JIT disagree ===\n");
        let n = interp.lines.len().max(jit.lines.len());
        for i in 0..n {
            let a = interp.lines.get(i).map_or("<missing>", String::as_str);
            let b = jit.lines.get(i).map_or("<missing>", String::as_str);
            if a != b {
                report.push_str(&format!("first difference at line {i}:\n  interpreter: {a}\n  jit:         {b}\n"));
                break;
            }
        }
        report.push_str("--- interpreter ---\n");
        for l in &interp.lines {
            report.push_str(l);
            report.push('\n');
        }
        report.push_str("--- jit ---\n");
        for l in &jit.lines {
            report.push_str(l);
            report.push('\n');
        }
        (jit, Some(report))
    }
}

const SIGABRT: i32 = 6;
unsafe extern "C" {
    fn prctl(option: i32, arg2: u64, arg3: u64, arg4: u64, arg5: u64) -> i32;
}

/// No core dumps from this process. On Ubuntu the kernel pipes them to apport, which takes
/// seconds per crash, longer than Fuzzilli's timeout, so crashes would show up as timeouts.
/// RLIMIT_CORE cannot stop a piped dump (libreprl sets it to a hard 0; only 1 would), but the
/// kernel never dumps a process that is not dumpable.
fn disable_core_dumps() {
    const PR_SET_DUMPABLE: i32 = 4;
    unsafe { prctl(PR_SET_DUMPABLE, 0, 0, 0, 0) };
}

fn reprl(h: &mut Harness, diff: bool) {
    disable_core_dumps();
    let mut ctrl_in = ManuallyDrop::new(unsafe { File::from_raw_fd(REPRL_CRFD) });
    let mut ctrl_out = ManuallyDrop::new(unsafe { File::from_raw_fd(REPRL_CWFD) });
    h.fuzzout = Some(ManuallyDrop::new(unsafe { File::from_raw_fd(REPRL_DWFD) }));
    ctrl_out.write_all(b"HELO").expect("REPRL: write HELO");
    let mut buf = [0u8; 4];
    ctrl_in.read_exact(&mut buf).expect("REPRL: read HELO");
    assert_eq!(&buf, b"HELO", "REPRL: bad handshake");
    // The data channel is a memfd the parent rewrites at offset 0 each time.
    let data = unsafe { mmap(std::ptr::null_mut(), REPRL_MAX_DATA_SIZE, 1 /* PROT_READ */, 1 /* MAP_SHARED */, REPRL_DRFD, 0) };
    assert!(!data.is_null() && data as isize != -1, "REPRL: mmap of the data channel failed");
    loop {
        if ctrl_in.read_exact(&mut buf).is_err() {
            return;
        }
        // The C targets compare with the multi-character constant 'cexe', which is
        // "exec" in memory on little-endian machines: the bytes on the wire are "exec".
        assert_eq!(&buf, b"exec", "REPRL: unknown action");
        let mut size = [0u8; 8];
        ctrl_in.read_exact(&mut size).expect("REPRL: read size");
        let size = (u64::from_le_bytes(size) as usize).min(REPRL_MAX_DATA_SIZE);
        let bytes = unsafe { std::slice::from_raw_parts(data as *const u8, size) };
        let src = String::from_utf8_lossy(bytes).into_owned();

        // A divergence or a Rust panic is reported to Fuzzilli as a crash by SIGABRT in the
        // status word (REPRL's lower 8 bits), and the process carries on: every run has its own
        // Runtime. A real signal kills the process as usual (without a core dump).
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| h.execute(&src, diff, false)));
        let status: u32 = match result {
            Ok((outcome, None)) => {
                if outcome.threw {
                    1 << 8
                } else {
                    0
                }
            }
            Ok((_, Some(report))) => {
                eprint!("{report}");
                SIGABRT as u32
            }
            Err(_) => {
                h.watchdog.disarm();
                SIGABRT as u32
            }
        };
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        ctrl_out.write_all(&status.to_le_bytes()).expect("REPRL: write status");
        unsafe { __sanitizer_cov_reset_edgeguards() };
    }
}

fn selftest(h: &mut Harness) -> bool {
    let cases: &[(&str, bool)] = &[
        ("const v0 = 1 + 1; v0", false),
        // Hot enough for the JIT's loop tier as well.
        ("function f(a) { let s = 0; for (let i = 0; i < 2000; i++) s = (s + a * i) | 0; return s; }\nconst v1 = f(3); const v2 = [f(1), f(2.5)]; v2", false),
        ("const v3 = { a: 1, b: 'x' }; const v4 = new Float64Array([1, -0, NaN]); [v3, v4]", false),
        ("const v5 = __slopDiverge();", true),
        ("fuzzilli('FUZZILLI_PRINT', __slopDiverge())", true),
        // Caught stack overflow: depth differs between interpreter and JIT, must not diverge.
        ("let v6 = 0; function rec() { v6++; try { rec(); } catch (e) {} } rec(); v6", false),
        // Infinite microtask loop interrupted during run_jobs(): must be treated as terminated.
        ("let v7 = 0; async function loop() { v7++; await 0; loop(); } loop();", false),
        // Date.prototype.constructor must not bypass the fixed-clock Date proxy.
        ("const v8 = new Date(); const v9 = v8.constructor(); v9 === new Date(1700000000000).toString()", false),
    ];
    let mut ok = true;
    for (src, expect) in cases {
        let (_, d) = h.execute(src, true, true);
        let got = d.is_some();
        println!("{} expected {} : {}", if got == *expect { "ok  " } else { "FAIL" }, if *expect { "divergence" } else { "agreement" }, src.lines().next().unwrap_or(""));
        if got != *expect {
            ok = false;
            if let Some(d) = d {
                print!("{d}");
            }
        }
    }
    ok
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let diff = !args.iter().any(|a| a == "--no-diff");
    let run_ms = std::env::var("SLOP_FUZZ_RUN_MS").ok().and_then(|s| s.parse().ok()).unwrap_or(400);
    let mut h = Harness { watchdog: Watchdog::start(), run_limit: Duration::from_millis(run_ms), fuzzout: None };

    if args.iter().any(|a| a == "--reprl") {
        reprl(&mut h, diff);
        return;
    }
    if args.iter().any(|a| a == "--selftest") {
        let ok = selftest(&mut h);
        std::process::exit(if ok { 0 } else { 1 });
    }
    let Some(path) = args.iter().find(|a| !a.starts_with("--")) else {
        eprintln!("usage: slop_fuzzilli --reprl [--no-diff] | [--no-diff] file.js | --selftest");
        std::process::exit(2);
    };
    let src = std::fs::read_to_string(path).unwrap_or_else(|e| {
        eprintln!("{path}: {e}");
        std::process::exit(2);
    });
    let (outcome, divergence) = h.execute(&src, diff, false);
    for l in &outcome.lines {
        println!("{l}");
    }
    let total = unsafe { slop_cov_edges_total() };
    if total > 0 {
        eprintln!("[COV] {} of {total} edges hit", unsafe { slop_cov_edges_hit() });
    }
    if let Some(report) = divergence {
        eprint!("{report}");
        std::process::abort();
    }
    std::process::exit(if outcome.threw { 1 } else { 0 });
}
