# Differential JIT fuzzing with Fuzzilli

[Fuzzilli](https://github.com/googleprojectzero/fuzzilli) generates
JavaScript programs aimed at JIT compilers and keeps the ones that reach new
code. `slop_fuzzilli` is its target for `slop_js`.

Every program runs twice, each time in a fresh `Runtime`:

1. with the JIT off (the bytecode interpreter only), and
2. with the JIT compiling every function on its first call.

The two runs must agree on everything the program can observe: console
output, `fuzzilli('FUZZILLI_PRINT', ...)`, the completion value or uncaught
exception, unhandled rejections, and the values left in Fuzzilli's `vN`
variables. When they do not, the target prints both transcripts and aborts,
and Fuzzilli saves the program under `crashes/`. Panics, debug assertions
(the target is built with them on) and segfaults are caught the same way.

Runs are made repeatable with a seeded `Math.random` and a fixed `Date`.
A run that hits the time limit (`SLOP_FUZZ_RUN_MS`, default 400 ms), or a
program using `WeakRef` / `FinalizationRegistry` (which can see the garbage
collector, whose timing differs between the two runs), is not compared.

## Use

Needs a Swift toolchain (6.x) and a Fuzzilli checkout next to this
repository (`../fuzzilli`, or set `FUZZILLI`).

```sh
fuzz/fuzzilli/run.sh build              # instrumented target, self-test, Fuzzilli with the slopjs profile
fuzz/fuzzilli/run.sh fuzz 8             # 8 workers, results in target/fuzzilli-storage
fuzz/fuzzilli/run.sh repro target/fuzzilli-storage/crashes/<file>.js
```

`fuzz` runs inside a systemd scope with a memory cap (`MEMORY_MAX`, default
12G). The target alone: `slop_fuzzilli file.js` replays a program and prints
both transcripts if they differ; `--no-diff` runs it once with the JIT;
`--selftest` checks that a planted divergence is caught.

In REPRL mode a divergence or a Rust panic is reported to Fuzzilli as a
SIGABRT in the status word and the process carries on; real signals kill it.
The process makes itself non-dumpable (`prctl(PR_SET_DUMPABLE, 0)`): on
Ubuntu the kernel pipes core dumps to apport, which takes 7–10 s per crash
and turns every crash into a timeout, and RLIMIT_CORE cannot stop a piped
dump.

If Fuzzilli refuses to resume with "Unexpected /old_corpus directory found",
an earlier run stopped during its corpus import: move the files from
`old_corpus/` back into `corpus/` and remove the directory.

Coverage comes from SanitizerCoverage (`-Cpasses=sancov-module`, edge guards)
and `coverage.c`, after Fuzzilli's `Targets/coverage.c`.

The JIT is switched per run with `slop_js::set_jit_config_override`, which
overrides `SLOP_NO_JIT` / `SLOP_JIT_THRESHOLD` in the process.
