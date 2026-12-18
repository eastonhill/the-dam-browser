//! Tells the binary what it was built from: the release or package version,
//! the commit (its number in the history and short hash, and whether the tree
//! had uncommitted changes) and when. Shown in the window title, on the new
//! tab page and by `--version`, so a release or development build can be told
//! from another.

use std::process::Command;

fn run(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn normalize_release_version(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_prefix(['v', 'V']).unwrap_or(trimmed).trim();
    (!stripped.is_empty()).then(|| stripped.to_string())
}

fn main() {
    let release_version = std::env::var("SLOP_RELEASE_VERSION")
        .ok()
        .and_then(|v| normalize_release_version(&v))
        .or_else(|| std::env::var("SLOP_RELEASE_TAG").ok().and_then(|v| normalize_release_version(&v)));
    let pkg_version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    let version = release_version.as_deref().unwrap_or(pkg_version.as_str());
    let commit = run("git", &["rev-parse", "--short", "HEAD"]).unwrap_or_default();
    let count = run("git", &["rev-list", "--count", "HEAD"]).unwrap_or_default();
    let dirty = run("git", &["status", "--porcelain", "--untracked-files=no"]).is_some_and(|s| !s.is_empty());
    // `date` is not there on Windows unless Git Bash is on the PATH.
    let time = run("date", &["+%Y-%m-%d %H:%M"])
        .or_else(|| run("powershell", &["-NoProfile", "-Command", "Get-Date -Format 'yyyy-MM-dd HH:mm'"]))
        .unwrap_or_default();
    println!("cargo:rustc-env=SLOP_BUILD_VERSION={version}");
    println!("cargo:rustc-env=SLOP_BUILD_COMMIT={commit}");
    println!("cargo:rustc-env=SLOP_BUILD_COUNT={count}");
    println!("cargo:rustc-env=SLOP_BUILD_DIRTY={}", if dirty { "1" } else { "" });
    println!("cargo:rustc-env=SLOP_BUILD_TIME={time}");
    println!("cargo:rerun-if-env-changed=SLOP_RELEASE_VERSION");
    println!("cargo:rerun-if-env-changed=SLOP_RELEASE_TAG");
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
