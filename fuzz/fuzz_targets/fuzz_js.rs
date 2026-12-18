#![no_main]
use libfuzzer_sys::fuzz_target;
use slop_js::interner::Interner;
use slop_js::parser::{parse_module, parse_program, ParseOptions};

// The JS parser on arbitrary text, as a script and as a module. It must
// return an error, never panic or hang. (Executing code is Fuzzilli's job:
// fuzz/fuzzilli.)
fuzz_target!(|data: &[u8]| {
    if let Ok(s) = std::str::from_utf8(data) {
        let units: Vec<u16> = s.encode_utf16().collect();
        let mut interner = Interner::new();
        let _ = parse_program(&units, &mut interner, &ParseOptions::default());
        let mut interner = Interner::new();
        let _ = parse_module(&units, &mut interner);
    }
});
