// Compiles coverage.c with the system C compiler into a static library.
// RUSTFLAGS (which carry the sancov instrumentation) do not reach it, so the
// callbacks are not instrumented themselves.
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".into());
    let obj = out.join("coverage.o");
    let ok = Command::new(&cc)
        .args(["-c", "-O2", "-fPIC", "coverage.c", "-o"])
        .arg(&obj)
        .status()
        .expect("run the C compiler (set CC)")
        .success();
    assert!(ok, "compiling coverage.c failed");
    let lib = out.join("libslopcov.a");
    let _ = std::fs::remove_file(&lib);
    let ok = Command::new("ar").arg("crs").arg(&lib).arg(&obj).status().expect("run ar").success();
    assert!(ok, "ar failed");
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=slopcov");
    println!("cargo:rerun-if-changed=coverage.c");
}
