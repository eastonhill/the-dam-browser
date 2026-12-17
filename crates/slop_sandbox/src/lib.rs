//! Zero-dependency OS process sandbox for SlopBrowse (Step 2 of
//! `docs/sandbox-plan.md`).
//!
//! - **Linux**: `PR_SET_NO_NEW_PRIVS`, `PR_SET_DUMPABLE=0`, `setrlimit`,
//!   best-effort `unshare(CLONE_NEWUSER | CLONE_NEWNET | CLONE_NEWNS)`,
//!   Landlock LSM empty ruleset (FS + TCP), and strict `seccomp-bpf` allowlist
//!   with W^X (`PROT_EXEC` blocked) and thread-only `clone`.
//! - **Windows**: a restricted, low-integrity token set by the parent
//!   (`windows_spawn.rs`), Job Object (`ACTIVE_PROCESS=1`, `KILL_ON_JOB_CLOSE`, full UI
//!   restrictions) and `SetProcessMitigationPolicy` (ACG, Win32k lockdown,
//!   strict handle checks, image-load and extension-point restrictions).

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
mod windows_spawn;
#[cfg(windows)]
pub use windows_spawn::{SandboxedChild, TokenLevel, spawn as spawn_sandboxed};

use std::fmt;
use std::io;

/// Security profile applied to a child process before touching untrusted data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxPolicy {
    /// Web content renderer: no filesystem, no sockets, no exec, no `PROT_EXEC`.
    Renderer,
    /// Future GPU/media worker process (Step 3).
    GpuMedia,
    /// Future network worker process (Step 3).
    Network,
}

/// Summary of which OS isolation layers were successfully activated.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SandboxReport {
    pub disabled: bool,
    pub no_new_privs: bool,
    pub rlimits: bool,
    pub namespaces: bool,
    pub landlock: bool,
    pub seccomp_bpf: bool,
    pub job_object: bool,
    pub win_mitigations: bool,
    /// Windows: the process token is a restricted token.
    pub restricted_token: bool,
    /// Windows: the process token is at the low integrity level or below.
    pub low_integrity: bool,
    /// Windows: dynamic code is prohibited (ACG).
    pub acg: bool,
    /// Strict dynamic-code prohibition:
    /// - Windows: `ProhibitDynamicCode` WITHOUT `AllowThreadOptOut` (`acg_strict`).
    /// - Linux: seccomp rejects ALL `mprotect(..., PROT_EXEC)`.
    pub strict_acg: bool,
    /// Whether strict security / no-JIT mode (`SLOP_STRICT_SECURITY=1` or
    /// `SLOP_NO_JIT=1`) was enabled when `lockdown()` ran.
    pub strict_security: bool,
    /// Windows: the calling thread held the start-up impersonation token
    /// until `lockdown()` dropped it.
    pub startup_token: bool,
}

impl SandboxReport {
    /// True if at least one hard kernel isolation layer is active.
    pub fn is_enforced(&self) -> bool {
        !self.disabled && (self.seccomp_bpf || self.landlock || self.job_object || self.win_mitigations)
    }

    /// Whether the layers that must be there for `policy` are, so that the
    /// process may go on to read web content. A process that fails this
    /// exits instead of running unsandboxed (unless `SLOP_NO_SANDBOX=1`).
    pub fn check_required(&self, policy: SandboxPolicy) -> Result<(), String> {
        if self.disabled {
            return Ok(());
        }
        let _ = policy;
        let mut missing = Vec::new();
        if cfg!(windows) {
            if !self.restricted_token {
                missing.push("restricted_token");
            }
            if !self.low_integrity {
                missing.push("low_integrity");
            }
        }
        if cfg!(target_os = "linux") {
            if !self.no_new_privs {
                missing.push("no_new_privs");
            }
            if !self.seccomp_bpf {
                missing.push("seccomp_bpf");
            }
        }
        if missing.is_empty() { Ok(()) } else { Err(format!("missing {} (have {})", missing.join(", "), self.summary())) }
    }

    pub fn summary(&self) -> String {
        if self.disabled {
            return "disabled (SLOP_NO_SANDBOX=1)".to_string();
        }
        let mut layers = Vec::new();
        if self.no_new_privs {
            layers.push("no_new_privs");
        }
        if self.rlimits {
            layers.push("rlimits");
        }
        if self.namespaces {
            layers.push("namespaces");
        }
        if self.landlock {
            layers.push("landlock");
        }
        if self.seccomp_bpf {
            layers.push("seccomp_bpf");
        }
        if self.restricted_token {
            layers.push("restricted_token");
        }
        if self.low_integrity {
            layers.push("low_integrity");
        }
        if self.job_object {
            layers.push("job_object");
        }
        if self.acg {
            if self.strict_acg {
                layers.push("acg_strict");
            } else {
                layers.push("acg_jit_optout");
            }
        } else if self.strict_acg {
            layers.push("wx_strict");
        }
        if self.startup_token {
            layers.push("startup_token_dropped");
        }
        if self.win_mitigations {
            layers.push("win_mitigations");
        }
        if layers.is_empty() {
            "none".to_string()
        } else {
            layers.join("+")
        }
    }
}

impl fmt::Display for SandboxReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.summary())
    }
}

fn env_flag_enabled(name: &str) -> bool {
    std::env::var(name).ok().is_some_and(|v| {
        let t = v.trim();
        !t.is_empty() && t != "0" && !t.eq_ignore_ascii_case("false")
    })
}

/// Whether sandboxing was explicitly disabled via `SLOP_NO_SANDBOX=1`.
pub fn is_sandbox_disabled() -> bool {
    std::env::var_os("SLOP_NO_SANDBOX").is_some_and(|v| !v.is_empty() && v != "0")
}

/// Whether strict security / no-JIT mode is active (`SLOP_STRICT_SECURITY=1`
/// or `SLOP_NO_JIT=1`).
///
/// When true:
/// - Windows enforces strict ACG (`ProhibitDynamicCode` without `AllowThreadOptOut`).
/// - Linux seccomp rejects all `mprotect(..., PROT_EXEC)` calls.
pub fn is_strict_security() -> bool {
    env_flag_enabled("SLOP_STRICT_SECURITY") || env_flag_enabled("SLOP_NO_JIT")
}

/// Permanently lock down the current process according to `policy`.
///
/// On Linux, call this **while single-threaded** before spawning worker threads
/// or parsing any untrusted web data so namespaces, Landlock and seccomp-bpf
/// apply cleanly to the process and every thread it subsequently spawns.
pub fn lockdown(policy: SandboxPolicy) -> io::Result<SandboxReport> {
    if is_sandbox_disabled() {
        return Ok(SandboxReport { disabled: true, ..SandboxReport::default() });
    }
    #[cfg(target_os = "linux")]
    {
        linux::lockdown(policy)
    }
    #[cfg(windows)]
    {
        windows::lockdown(policy)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = policy;
        Ok(SandboxReport::default())
    }
}

/// Self-test that attempts forbidden OS operations from inside a locked-down
/// renderer process. Returns `Ok(())` only if every probe is rejected by the OS.
#[cfg(target_os = "linux")]
pub fn verify_renderer_locked_down() -> Result<(), String> {
    use std::ffi::{c_int, c_void};

    // 1. Reading host files must fail.
    if std::fs::read("/etc/passwd").is_ok() {
        return Err("sandbox breach: /etc/passwd was readable".into());
    }

    // 2. Creating/writing files must fail.
    let probe = std::env::temp_dir().join(format!("slop-sandbox-probe-{}", std::process::id()));
    if std::fs::write(&probe, b"escape").is_ok() {
        let _ = std::fs::remove_file(&probe);
        return Err("sandbox breach: temp file creation succeeded".into());
    }

    // 3. Creating a TCP socket / listener must fail.
    if std::net::TcpListener::bind("127.0.0.1:0").is_ok() {
        return Err("sandbox breach: TcpListener::bind succeeded".into());
    }

    // 4. Spawning a child process (`execve` / `fork`) must fail.
    if std::process::Command::new("/bin/true").status().is_ok() {
        return Err("sandbox breach: subprocess execution succeeded".into());
    }

    // 5. Executable `mmap` (`PROT_EXEC`) must fail (W^X).
    const PROT_READ: c_int = 1;
    const PROT_WRITE: c_int = 2;
    const PROT_EXEC: c_int = 4;
    const MAP_PRIVATE: c_int = 0x02;
    const MAP_ANONYMOUS: c_int = 0x20;
    unsafe extern "C" {
        fn mmap(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, off: i64) -> *mut c_void;
        fn munmap(addr: *mut c_void, len: usize) -> c_int;
    }
    let ptr = unsafe {
        mmap(std::ptr::null_mut(), 4096, PROT_READ | PROT_WRITE | PROT_EXEC, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0)
    };
    if ptr != (!0usize as *mut c_void) {
        unsafe {
            munmap(ptr, 4096);
        }
        return Err("sandbox breach: PROT_EXEC mmap succeeded".into());
    }

    Ok(())
}

/// Self-test for Windows: from inside the sandboxed process, try what a
/// compromised renderer would. Every probe is run; the error lists each one
/// that was allowed.
#[cfg(windows)]
pub fn verify_renderer_locked_down() -> Result<(), String> {
    let mut breaches = Vec::new();
    let mut held = Vec::new();

    // 1. The user's own files must not be readable.
    if let Some(home) = std::env::var_os("USERPROFILE") {
        match std::fs::read_dir(&home) {
            Ok(_) => breaches.push("the user profile directory was listable".to_string()),
            Err(e) => held.push(format!("profile: {e}")),
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        match std::fs::read_dir(&local) {
            Ok(_) => breaches.push("%LOCALAPPDATA% was listable".to_string()),
            Err(e) => held.push(format!("localappdata: {e}")),
        }
    }

    // 2. Creating files must fail, in the user's temp and in the public folder.
    let mut targets = vec![std::env::temp_dir()];
    if let Some(public) = std::env::var_os("PUBLIC") {
        targets.push(std::path::PathBuf::from(public));
    }
    for dir in targets {
        let probe = dir.join(format!("slop-sandbox-probe-{}", std::process::id()));
        match std::fs::write(&probe, b"escape") {
            Ok(()) => {
                let _ = std::fs::remove_file(&probe);
                breaches.push(format!("a file could be created in {}", dir.display()));
            }
            Err(e) => held.push(format!("write {}: {e}", dir.display())),
        }
    }

    // 3. Sockets. When Winsock cannot start at all (the `Lockdown` token),
    // the standard library panics instead of returning an error.
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let bound = std::panic::catch_unwind(|| std::net::TcpListener::bind("127.0.0.1:0").map(|_| ()));
    std::panic::set_hook(hook);
    match bound {
        Ok(Ok(())) => breaches.push("TcpListener::bind succeeded".to_string()),
        Ok(Err(e)) => held.push(format!("socket: {e}")),
        Err(_) => held.push("socket: Winsock could not start".to_string()),
    }

    // 4. Starting another process.
    match std::process::Command::new("cmd.exe").args(["/c", "exit"]).status() {
        Ok(_) => breaches.push("a subprocess could be started".to_string()),
        Err(e) => held.push(format!("spawn: {e}")),
    }

    // 5. Executable memory (ACG).
    unsafe extern "system" {
        fn VirtualAlloc(addr: *mut std::ffi::c_void, size: usize, kind: u32, protect: u32) -> *mut std::ffi::c_void;
        fn VirtualProtect(addr: *mut std::ffi::c_void, size: usize, new_protect: u32, old_protect: *mut u32) -> i32;
        fn VirtualFree(addr: *mut std::ffi::c_void, size: usize, kind: u32) -> i32;
        fn GetCurrentThread() -> *mut std::ffi::c_void;
        fn SetThreadInformation(thread: *mut std::ffi::c_void, class: u32, info: *const std::ffi::c_void, size: u32) -> i32;
    }
    const MEM_COMMIT_RESERVE: u32 = 0x3000;
    const MEM_RELEASE: u32 = 0x8000;
    const PAGE_READWRITE: u32 = 0x04;
    const PAGE_EXECUTE_READ: u32 = 0x20;
    const PAGE_EXECUTE_READWRITE: u32 = 0x40;
    const THREAD_DYNAMIC_CODE_POLICY: u32 = 2;
    let p = unsafe { VirtualAlloc(std::ptr::null_mut(), 4096, MEM_COMMIT_RESERVE, PAGE_EXECUTE_READWRITE) };
    if p.is_null() {
        held.push("exec memory: refused".to_string());
    } else {
        unsafe { VirtualFree(p, 0, MEM_RELEASE) };
        breaches.push("PAGE_EXECUTE_READWRITE memory was allocated".to_string());
    }

    // 6. Under strict security / no-JIT mode, thread ACG opt-out and RW->RX
    // transitions must also be refused by the kernel.
    if is_strict_security() {
        let opt_out: u32 = 1;
        let opted = unsafe {
            SetThreadInformation(GetCurrentThread(), THREAD_DYNAMIC_CODE_POLICY, (&raw const opt_out).cast(), 4)
        };
        if opted != 0 {
            breaches.push("strict ACG breach: thread dynamic-code opt-out succeeded".to_string());
        } else {
            held.push("strict ACG opt-out: refused".to_string());
        }
        let rw = unsafe { VirtualAlloc(std::ptr::null_mut(), 4096, MEM_COMMIT_RESERVE, PAGE_READWRITE) };
        if !rw.is_null() {
            let mut old = 0u32;
            let ok = unsafe { VirtualProtect(rw, 4096, PAGE_EXECUTE_READ, &mut old) };
            unsafe { VirtualFree(rw, 0, MEM_RELEASE) };
            if ok != 0 {
                breaches.push("strict ACG breach: VirtualProtect(PAGE_EXECUTE_READ) succeeded".to_string());
            } else {
                held.push("strict ACG RW->RX: refused".to_string());
            }
        }
    }

    if breaches.is_empty() {
        Ok(())
    } else {
        Err(format!("sandbox breach: {} (held: {})", breaches.join("; "), held.join("; ")))
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::ffi::{c_char, c_int, c_uint, c_void};
    use std::os::unix::net::UnixStream;
    use std::io::{Read, Write};

    unsafe extern "C" {
        fn fork() -> c_int;
        fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
        fn _exit(code: c_int) -> !;
        fn memfd_create(name: *const c_char, flags: c_uint) -> c_int;
        fn ftruncate(fd: c_int, len: i64) -> c_int;
        fn mmap(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, off: i64) -> *mut c_void;
        fn munmap(addr: *mut c_void, len: usize) -> c_int;
        fn close(fd: c_int) -> c_int;
    }

    #[test]
    fn linux_renderer_sandbox_blocks_fs_net_exec_and_wx_while_allowing_threads_and_shm() {
        let (mut parent, mut child) = UnixStream::pair().expect("socketpair");
        let pid = unsafe { fork() };
        assert!(pid >= 0, "fork failed");

        if pid == 0 {
            drop(parent);
            let report = match lockdown(SandboxPolicy::Renderer) {
                Ok(r) => r,
                Err(e) => {
                    let _ = write!(child, "ERR:lockdown:{e}");
                    unsafe { _exit(10) };
                }
            };
            if !report.seccomp_bpf || !report.no_new_privs {
                let _ = write!(child, "ERR:weak:{}", report.summary());
                unsafe { _exit(11) };
            }
            // Verify forbidden operations are blocked by the kernel.
            if let Err(e) = verify_renderer_locked_down() {
                let _ = write!(child, "ERR:probe:{e}");
                unsafe { _exit(12) };
            }
            // Verify normal renderer operations STILL work inside the sandbox:
            // (a) spawning a worker thread (`clone3` -> ENOSYS -> `clone(CLONE_THREAD)`).
            let sum = std::thread::spawn(|| {
                let mut m = std::collections::HashMap::new();
                m.insert("k", 42usize);
                *m.get("k").unwrap()
            })
            .join()
            .unwrap_or(0);
            if sum != 42 {
                let _ = write!(child, "ERR:thread");
                unsafe { _exit(13) };
            }
            // (b) creating an anonymous memfd + RW mmap for shared-memory framebuffers.
            let fd = unsafe { memfd_create(c"sandbox-test".as_ptr(), 1) };
            if fd < 0 || unsafe { ftruncate(fd, 4096) } != 0 {
                let _ = write!(child, "ERR:memfd");
                unsafe { _exit(14) };
            }
            let ptr = unsafe { mmap(std::ptr::null_mut(), 4096, 3, 1, fd, 0) };
            if ptr == (!0usize as *mut c_void) {
                let _ = write!(child, "ERR:mmap_rw");
                unsafe { _exit(15) };
            }
            unsafe {
                munmap(ptr, 4096);
                close(fd);
            }

            let _ = write!(child, "OK:{}", report.summary());
            unsafe { _exit(0) };
        }

        drop(child);
        let mut out = String::new();
        let _ = parent.read_to_string(&mut out);
        let mut status: c_int = 0;
        unsafe {
            waitpid(pid, &mut status, 0);
        }
        assert!(out.starts_with("OK:"), "sandboxed child failed (status={status}): {out}");
        assert!(out.contains("seccomp_bpf"), "expected seccomp_bpf in report: {out}");
        assert!(out.contains("landlock"), "expected landlock in report: {out}");
    }
}

#[cfg(test)]
mod required_tests {
    use super::*;

    #[test]
    fn missing_layers_are_refused_and_disabled_is_allowed() {
        let none = SandboxReport::default();
        if cfg!(any(windows, target_os = "linux")) {
            assert!(none.check_required(SandboxPolicy::Renderer).is_err());
        }
        let disabled = SandboxReport { disabled: true, ..SandboxReport::default() };
        assert!(disabled.check_required(SandboxPolicy::Renderer).is_ok());
        let full = SandboxReport {
            no_new_privs: true,
            seccomp_bpf: true,
            restricted_token: true,
            low_integrity: true,
            ..SandboxReport::default()
        };
        assert!(full.check_required(SandboxPolicy::Renderer).is_ok());
    }

    #[test]
    fn summary_distinguishes_strict_acg_and_jit_optout() {
        let strict = SandboxReport { acg: true, strict_acg: true, ..SandboxReport::default() };
        assert_eq!(strict.summary(), "acg_strict");

        let jit_optout = SandboxReport { acg: true, strict_acg: false, ..SandboxReport::default() };
        assert_eq!(jit_optout.summary(), "acg_jit_optout");

        let linux_strict = SandboxReport { seccomp_bpf: true, strict_acg: true, ..SandboxReport::default() };
        assert_eq!(linux_strict.summary(), "seccomp_bpf+wx_strict");
    }
}
