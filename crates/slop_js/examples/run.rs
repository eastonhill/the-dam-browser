//! Runs JavaScript files (or `-e code`) and prints the completion value.
//!
//! ```sh
//! cargo run -p slop_js --release --example run -- script.js
//! cargo run -p slop_js --example run -- -e "1 + 1"
//! ```

use slop_js::Runtime;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // SLOP_PROFILE_NATIVE: sample the engine's Rust functions (Windows x64).
    let profile = slop_js::sampler::Sampler::from_env();
    let mut rt = Runtime::new();
    rt.set_console_sink(|_, line| println!("{line}"));
    // `cpuTime()`: milliseconds of CPU time this thread has used, for
    // benchmarks on a busy machine (falls back to wall time).
    let start = std::time::Instant::now();
    let f = rt.new_function("cpuTime", 0, move |_, _, _| {
        let t = slop_js::sampler::thread_cpu_time().unwrap_or_else(|| start.elapsed());
        Ok(slop_js::Value::Number(t.as_secs_f64() * 1000.0))
    });
    if std::env::var_os("SLOP_PROFILE_JS").is_some() {
        rt.start_profiler();
    }
    let g = rt.global();
    let _ = rt.set(&g, "cpuTime", f);
    if std::env::var("SLOP_GC_STRESS").is_ok() {
        rt.set_gc_stress(true);
    }
    let mut i = 0;
    let mut failed = false;
    while i < args.len() {
        let (src, name) = if args[i] == "-e" {
            i += 1;
            (args.get(i).cloned().unwrap_or_default(), "<cmdline>".to_string())
        } else {
            match std::fs::read(&args[i]) {
                Ok(b) => (String::from_utf8_lossy(&b).into_owned(), args[i].clone()),
                Err(e) => {
                    eprintln!("{}: {e}", args[i]);
                    std::process::exit(2);
                }
            }
        };
        i += 1;
        match rt.eval(&src, &name) {
            Ok(v) => {
                if i == args.len() && !v.is_undefined() {
                    println!("{}", rt.inspect_value(&v));
                }
            }
            Err(e) => {
                eprintln!("Uncaught {e}");
                if !e.stack.is_empty() {
                    eprintln!("{}", e.stack);
                }
                failed = true;
            }
        }
        rt.run_jobs();
        for (_, reason) in rt.take_unhandled_rejections() {
            eprintln!("Unhandled promise rejection: {}", rt.inspect_value(&reason));
        }
    }
    if std::env::var_os("SLOP_PROFILE_JS").is_some() {
        eprintln!("{}", rt.profile_report(30));
    }
    if std::env::var_os("SLOP_DEBUG_JIT_BAILS").is_some() {
        eprintln!("{}", slop_js::jit_bail_report());
    }
    if let Some(p) = profile {
        eprintln!("{}", p.report(50));
    }
    if failed {
        std::process::exit(1);
    }
}
