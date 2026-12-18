// Fuzzilli profile for slop_js (SlopBrowse's JavaScript engine), through
// fuzz/fuzzilli in the-dam-browser. run.sh copies this file into a Fuzzilli
// checkout (Sources/Fuzzilli/Profiles/) and registers it as "slopjs".
//
// The target runs every program twice, interpreter only and JIT on first
// call, and aborts when the two disagree, so a JIT miscompilation shows up in
// Fuzzilli as a crash. A run is limited to SLOP_FUZZ_RUN_MS inside the target,
// so the whole execution (two runs) stays well under the timeout here.

let slopjsProfile = Profile(
    processArgs: { _ in
        ["--reprl"]
    },

    processArgsReference: nil,

    processEnv: ["SLOP_FUZZ_RUN_MS": "200", "RUST_BACKTRACE": "1"],

    maxExecsBeforeRespawn: 1000,

    timeout: Timeout.value(800),

    codePrefix: """
        """,

    codeSuffix: """
        """,

    ecmaVersion: ECMAScriptVersion.es6,

    startupTests: [
        // The fuzzilli builtin is there.
        ("fuzzilli('FUZZILLI_PRINT', 'test')", .shouldSucceed),

        // Crashes are detected: abort, a wild write, a Rust panic.
        ("fuzzilli('FUZZILLI_CRASH', 0)", .shouldCrash),
        ("fuzzilli('FUZZILLI_CRASH', 1)", .shouldCrash),
        ("fuzzilli('FUZZILLI_CRASH', 2)", .shouldCrash),
    ],

    additionalCodeGenerators: [],

    additionalProgramTemplates: WeightedList<ProgramTemplate>([]),

    disabledCodeGenerators: [],

    disabledMutators: [],

    additionalBuiltins: [
        "gc": .function([] => .undefined),
    ],

    additionalObjectGroups: [],

    additionalEnumerations: [],

    additionalOptionsBags: [],

    optionalPostProcessor: nil
)
