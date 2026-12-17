# Comparing with other engines

`compare.js` times twelve kinds of work (loops, calls, property access,
allocation, arrays, strings, maps, regular expressions, closures, typed
arrays, JSON, classes) and prints one line each. It runs unchanged in
slop_js and in node:

```sh
cargo build -p slop_js --release --example run
./best.sh ../../../target/release/examples/run compare.js   # slop_js
./best.sh node --jitless compare.js                         # V8's interpreter
./best.sh node compare.js                                   # V8 with its JIT
```

`best.sh` runs a command three times and prints the fastest time per line.
`node --jitless` is the fair comparison for an interpreter.

Times on a busy machine vary by 10% or more between runs. To tell whether
a change helped, count instructions instead, which are the same every run:

```sh
perf stat -e instructions:u ../../../target/release/examples/run script.js
```

`per-iteration.sh <binary>` does that for a handful of small loop bodies
and prints machine instructions and cycles per iteration: the number to
watch when working on the interpreter loop.

and to see where the time goes (build with
`CARGO_PROFILE_RELEASE_DEBUG=line-tables-only` for source lines):

```sh
perf record ../../../target/release/examples/run script.js
perf report --no-children --sort srcline
```

`perf` needs `kernel.perf_event_paranoid` at 1 or lower.
