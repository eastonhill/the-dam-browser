//! Tells the binary what it was built from: the commit (its number in the
//! history and short hash, and whether the tree had uncommitted changes)
//! and when. Shown in the window title, on the new tab page and by
//! `--version`, so a development build can be told from another.

use std::process::Command;

fn run(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn main() {
    let commit = run("git", &["rev-parse", "--short", "HEAD"]).unwrap_or_default();
    let count = run("git", &["rev-list", "--count", "HEAD"]).unwrap_or_default();
    let dirty = run("git", &["status", "--porcelain", "--untracked-files=no"]).is_some_and(|s| !s.is_empty());
    // `date` is not there on Windows unless Git Bash is on the PATH.
    let time = run("date", &["+%Y-%m-%d %H:%M"])
        .or_else(|| run("powershell", &["-NoProfile", "-Command", "Get-Date -Format 'yyyy-MM-dd HH:mm'"]))
        .unwrap_or_default();
    println!("cargo:rustc-env=SLOP_BUILD_COMMIT={commit}");
    println!("cargo:rustc-env=SLOP_BUILD_COUNT={count}");
    println!("cargo:rustc-env=SLOP_BUILD_DIRTY={}", if dirty { "1" } else { "" });
    println!("cargo:rustc-env=SLOP_BUILD_TIME={time}");
    // Again whenever a crate's source or the checked-out commit changes:
    // that is when the binary does.
    println!("cargo:rerun-if-changed=..");
    println!("cargo:rerun-if-changed=../../Cargo.toml");
    for path in ["HEAD", "index"] {
        if let Some(git) = run("git", &["rev-parse", "--git-path", path]) {
            println!("cargo:rerun-if-changed={git}");
        }
    }
}
