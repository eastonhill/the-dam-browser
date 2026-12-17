//! Times the front end (UTF-16 conversion, lexing + parsing, compiling) and,
//! optionally, running of script files: what loading a page's large bundles
//! costs before and after any of their code runs.
//!
//! ```sh
//! cargo run -p slop_js --release --example load_bench -- [--run [--reps N]] file.js...
//! ```
//!
//! With `--run` each file is also evaluated in a fresh runtime, `N` times
//! (default 3), and the best time is printed.

use slop_js::bytecode::Source;
use slop_js::compiler::{self, ScriptKind};
use slop_js::interner::Interner;
use slop_js::parser::{self, ParseOptions};
use slop_js::Runtime;
use std::rc::Rc;
use std::time::{Duration, Instant};

fn main() {
    let mut run = false;
    let mut reps = 3;
    let mut files = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--run" {
            run = true;
        } else if a == "--reps" {
            reps = args.next().and_then(|n| n.parse().ok()).unwrap_or(3);
        } else {
            files.push(a);
        }
    }
    // SLOP_PROFILE_NATIVE: sample the engine's Rust functions (Windows x64).
    let profile = slop_js::sampler::Sampler::from_env();
    for path in &files {
        let text = String::from_utf8_lossy(&std::fs::read(path).expect("read")).into_owned();
        let mut best = [Duration::MAX; 4];
        for _ in 0..3 {
            let t0 = Instant::now();
            let units: Vec<u16> = text.encode_utf16().collect();
            let t1 = Instant::now();
            let mut interner = Interner::new();
            let source = Rc::new(Source::new(path, units));
            let prog = match parser::parse_program(&source.text, &mut interner, &ParseOptions::default()) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("{path}: syntax error at {}: {}", e.pos, e.msg);
                    break;
                }
            };
            let t2 = Instant::now();
            let code = compiler::compile_script(&prog, source.clone(), &mut interner, ScriptKind::Script);
            let t3 = Instant::now();
            drop(code);
            drop(prog);
            let t4 = Instant::now();
            for (b, d) in best.iter_mut().zip([t1 - t0, t2 - t1, t3 - t2, t4 - t3]) {
                *b = (*b).min(d);
            }
        }
        println!(
            "{path}: {} KB  utf16 {:.1} ms  parse {:.1} ms  compile {:.1} ms  drop {:.1} ms",
            text.len() / 1024,
            best[0].as_secs_f64() * 1e3,
            best[1].as_secs_f64() * 1e3,
            best[2].as_secs_f64() * 1e3,
            best[3].as_secs_f64() * 1e3
        );
        if run {
            let mut best = Duration::MAX;
            let mut outcome = String::new();
            let mut gcs = 0;
            for _ in 0..reps {
                let mut rt = Runtime::new();
                rt.set_console_sink(|_, _| {});
                let t = Instant::now();
                let r = rt.eval(&text, path);
                rt.run_jobs();
                best = best.min(t.elapsed());
                outcome = match &r {
                    Ok(v) => rt.to_string(v),
                    Err(e) => format!("{e}"),
                };
                gcs = rt.gc_count();
            }
            println!("  eval {:.1} ms, {} collections ({})", best.as_secs_f64() * 1e3, gcs, outcome);
        }
    }
    if let Some(p) = profile {
        eprintln!("{}", p.report(50));
    }
}
