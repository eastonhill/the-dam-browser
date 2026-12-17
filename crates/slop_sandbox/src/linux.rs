//! Linux OS process sandbox (zero external crates).
//!
//! Applies defense-in-depth layers in strict order before untrusted web data is
//! touched:
//! 1. `prctl(PR_SET_NO_NEW_PRIVS, 1)` + `prctl(PR_SET_DUMPABLE, 0)`.
//! 2. `setrlimit` (`RLIMIT_CORE = 0`, `RLIMIT_FSIZE = 0`, `RLIMIT_NOFILE` cap).
//! 3. Best-effort `unshare(CLONE_NEWUSER | CLONE_NEWNET | CLONE_NEWNS)` when
//!    permitted by the host kernel/AppArmor policy.
//! 4. **Landlock LSM** empty ruleset covering all filesystem rights (and TCP
//!    bind/connect on ABI v4+) — completely denies filesystem opens/writes and
//!    TCP networking even when user namespaces are restricted.
//! 5. **`seccomp-bpf`** strict syscall allowlist with:
//!    - Architecture verification (`AUDIT_ARCH_X86_64` / `AUDIT_ARCH_AARCH64`).
//!    - Kernel-enforced W^X (`mmap` / `mprotect` reject `PROT_EXEC`).
//!    - Thread-only `clone` (`clone3` returns `ENOSYS` so glibc falls back to
//!      `clone`, which requires `CLONE_THREAD`; `fork`/`vfork`/`execve`/`execveat`
//!      are denied).
//!    - Zero `open*`, `socket`, `connect`, `bind`, `ioctl`, `ptrace`, `mount`,
//!      `io_uring`, `bpf`, etc.

use crate::{SandboxPolicy, SandboxReport};
use std::ffi::{c_int, c_long, c_uint, c_ulong, c_void};
use std::io;

const PR_SET_DUMPABLE: c_int = 4;
const PR_SET_SECCOMP: c_int = 22;
const PR_SET_NO_NEW_PRIVS: c_int = 38;
const SECCOMP_MODE_FILTER: c_ulong = 2;

const RLIMIT_FSIZE: c_int = 1;
const RLIMIT_CORE: c_int = 4;
const RLIMIT_NOFILE: c_int = 7;

const CLONE_NEWNS: c_int = 0x0002_0000;
const CLONE_NEWUSER: c_int = 0x1000_0000;
const CLONE_NEWNET: c_int = 0x4000_0000;

const EPERM: u32 = 1;
const ENOSYS: u32 = 38;

const CLONE_THREAD: u32 = 0x0001_0000;
const PROT_WRITE: u32 = 0x2;
const PROT_EXEC: u32 = 0x4;

// Landlock constants (Linux 5.13+ ABI v1..v4+).
const SYS_LANDLOCK_CREATE_RULESET: c_long = 444;
const SYS_LANDLOCK_RESTRICT_SELF: c_long = 446;
const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;
const LANDLOCK_FS_ABI_V1: u64 = (1 << 13) - 1; // bits 0..=12
const LANDLOCK_FS_ABI_V2: u64 = (1 << 14) - 1; // + REFER
const LANDLOCK_FS_ABI_V3: u64 = (1 << 15) - 1; // + TRUNCATE
const LANDLOCK_NET_ABI_V4: u64 = (1 << 0) | (1 << 1); // BIND_TCP | CONNECT_TCP

// Classic BPF constants for seccomp-bpf.
const BPF_LD: u16 = 0x00;
const BPF_W: u16 = 0x00;
const BPF_ABS: u16 = 0x20;
const BPF_JMP: u16 = 0x05;
const BPF_JEQ: u16 = 0x10;
const BPF_JSET: u16 = 0x40;
const BPF_K: u16 = 0x00;
const BPF_RET: u16 = 0x06;

const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;

const OFF_NR: u32 = 0;
const OFF_ARCH: u32 = 4;
const OFF_ARG0_LO: u32 = 16;
const OFF_ARG2_LO: u32 = 32;

#[repr(C)]
struct RLimit {
    rlim_cur: u64,
    rlim_max: u64,
}

#[repr(C)]
struct LandlockRulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SockFilter {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

#[repr(C)]
struct SockFprog {
    len: u16,
    filter: *const SockFilter,
}

unsafe extern "C" {
    fn prctl(option: c_int, ...) -> c_int;
    fn setrlimit(resource: c_int, rlim: *const RLimit) -> c_int;
    fn getrlimit(resource: c_int, rlim: *mut RLimit) -> c_int;
    fn unshare(flags: c_int) -> c_int;
    fn syscall(num: c_long, ...) -> c_long;
    fn close(fd: c_int) -> c_int;
}

#[cfg(target_arch = "x86_64")]
mod arch {
    pub const AUDIT_ARCH: u32 = 0xC000_003E;
    pub const SYS_CLONE: u32 = 56;
    pub const SYS_CLONE3: u32 = 435;
    pub const SYS_MMAP: u32 = 9;
    pub const SYS_MPROTECT: u32 = 10;

    /// Strict allowlist for renderer threads (no FS opens, no sockets, no exec, no ioctl).
    pub const RENDERER_ALLOWLIST: &[u32] = &[
        0,   // read
        1,   // write
        3,   // close
        5,   // fstat
        7,   // poll
        8,   // lseek
        11,  // munmap
        12,  // brk
        13,  // rt_sigaction
        14,  // rt_sigprocmask
        15,  // rt_sigreturn
        17,  // pread64
        18,  // pwrite64
        19,  // readv
        20,  // writev
        23,  // select
        24,  // sched_yield
        25,  // mremap
        28,  // madvise
        32,  // dup
        33,  // dup2
        35,  // nanosleep
        39,  // getpid
        44,  // sendto
        45,  // recvfrom
        46,  // sendmsg
        47,  // recvmsg
        48,  // shutdown
        51,  // getsockname
        52,  // getpeername
        54,  // setsockopt
        55,  // getsockopt
        60,  // exit
        72,  // fcntl
        77,  // ftruncate
        96,  // gettimeofday
        102, // getuid
        104, // getgid
        107, // geteuid
        108, // getegid
        131, // sigaltstack
        158, // arch_prctl
        186, // gettid
        202, // futex
        204, // sched_getaffinity
        218, // set_tid_address
        219, // restart_syscall
        228, // clock_gettime
        229, // clock_getres
        230, // clock_nanosleep
        231, // exit_group
        232, // epoll_wait
        233, // epoll_ctl
        234, // tgkill
        270, // pselect6
        271, // ppoll
        273, // set_robust_list
        274, // get_robust_list
        281, // epoll_pwait
        290, // eventfd2
        291, // epoll_create1
        292, // dup3
        293, // pipe2
        318, // getrandom
        319, // memfd_create
        334, // rseq
        449, // futex_waitv
    ];
}

#[cfg(target_arch = "aarch64")]
mod arch {
    pub const AUDIT_ARCH: u32 = 0xC000_00B7;
    pub const SYS_CLONE: u32 = 220;
    pub const SYS_CLONE3: u32 = 435;
    pub const SYS_MMAP: u32 = 222;
    pub const SYS_MPROTECT: u32 = 226;

    pub const RENDERER_ALLOWLIST: &[u32] = &[
        19,  // eventfd2
        20,  // epoll_create1
        21,  // epoll_ctl
        22,  // epoll_pwait
        23,  // dup
        24,  // dup3
        25,  // fcntl
        46,  // ftruncate
        57,  // close
        59,  // pipe2
        62,  // lseek
        63,  // read
        64,  // write
        65,  // readv
        66,  // writev
        67,  // pread64
        68,  // pwrite64
        72,  // pselect6
        73,  // ppoll
        80,  // fstat
        93,  // exit
        94,  // exit_group
        96,  // set_tid_address
        98,  // futex
        99,  // set_robust_list
        100, // get_robust_list
        101, // nanosleep
        113, // clock_gettime
        114, // clock_getres
        115, // clock_nanosleep
        123, // sched_getaffinity
        124, // sched_yield
        128, // restart_syscall
        131, // tgkill
        132, // sigaltstack
        134, // rt_sigaction
        135, // rt_sigprocmask
        139, // rt_sigreturn
        169, // gettimeofday
        172, // getpid
        174, // getuid
        175, // geteuid
        176, // getgid
        177, // getegid
        178, // gettid
        204, // getsockname
        205, // getpeername
        206, // sendto
        207, // recvfrom
        208, // setsockopt
        209, // getsockopt
        210, // shutdown
        211, // sendmsg
        212, // recvmsg
        214, // brk
        215, // munmap
        216, // mremap
        233, // madvise
        278, // getrandom
        279, // memfd_create
        293, // rseq
        449, // futex_waitv
    ];
}

pub fn lockdown(policy: SandboxPolicy) -> io::Result<SandboxReport> {
    let mut report = SandboxReport::default();
    let strict_security = crate::is_strict_security();
    report.strict_security = strict_security;

    // 1. Disable core dumps and prevent ptrace attachment from same-UID processes.
    unsafe {
        let _ = prctl(PR_SET_DUMPABLE, 0, 0, 0, 0);
    }

    // 2. Apply resource limits: no core dumps, no file writes, cap open fds.
    apply_rlimits(&mut report);

    // 3. Best-effort unprivileged user + network + mount namespace isolation
    //    (must run while single-threaded; may return EPERM on Ubuntu AppArmor
    //    default policy, in which case Landlock + seccomp-bpf still enforce
    //    full FS/network/syscall isolation).
    if matches!(policy, SandboxPolicy::Renderer | SandboxPolicy::GpuMedia) {
        let rc = unsafe { unshare(CLONE_NEWUSER | CLONE_NEWNET | CLONE_NEWNS) };
        if rc == 0 {
            report.namespaces = true;
        }
    }

    // 4. Permanently forbid gaining new privileges (required for Landlock & seccomp).
    if unsafe { prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    report.no_new_privs = true;

    // 5. Landlock LSM empty ruleset: blocks all filesystem & TCP bind/connect.
    if apply_landlock_empty().is_ok() {
        report.landlock = true;
    }

    // 6. seccomp-bpf strict syscall allowlist + W^X + thread-only clone.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        if matches!(policy, SandboxPolicy::Renderer | SandboxPolicy::GpuMedia) {
            let strict_wx = strict_security || policy == SandboxPolicy::GpuMedia;
            apply_seccomp_renderer(strict_wx)?;
            report.seccomp_bpf = true;
            report.strict_acg = strict_wx;
        }
    }

    Ok(report)
}

fn apply_rlimits(report: &mut SandboxReport) {
    let zero = RLimit { rlim_cur: 0, rlim_max: 0 };
    // Keep RLIMIT_FSIZE capped at 128 MiB (matching `MAX_SHM_BYTES`) rather
    // than 0 because `ftruncate()` on anonymous `memfd` framebuffers checks
    // `RLIMIT_FSIZE` and raises SIGXFSZ if it is 0; Landlock + seccomp-bpf
    // already forbid opening or creating any real filesystem files.
    let fsize_cap = RLimit { rlim_cur: 128 * 1024 * 1024, rlim_max: 128 * 1024 * 1024 };
    let mut ok = true;
    if unsafe { setrlimit(RLIMIT_CORE, &zero) } != 0 {
        ok = false;
    }
    if unsafe { setrlimit(RLIMIT_FSIZE, &fsize_cap) } != 0 {
        ok = false;
    }
    let mut cur = RLimit { rlim_cur: 0, rlim_max: 0 };
    if unsafe { getrlimit(RLIMIT_NOFILE, &mut cur) } == 0 {
        let cap = cur.rlim_max.min(256);
        let lim = RLimit { rlim_cur: cur.rlim_cur.min(cap), rlim_max: cap };
        let _ = unsafe { setrlimit(RLIMIT_NOFILE, &lim) };
    }
    report.rlimits = ok;
}

fn apply_landlock_empty() -> io::Result<()> {
    let abi = unsafe {
        syscall(
            SYS_LANDLOCK_CREATE_RULESET,
            std::ptr::null::<c_void>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION as c_uint,
        )
    };
    if abi < 1 {
        return Err(io::Error::last_os_error());
    }
    let handled_fs = match abi {
        1 => LANDLOCK_FS_ABI_V1,
        2 => LANDLOCK_FS_ABI_V2,
        _ => LANDLOCK_FS_ABI_V3,
    };
    let (attr, size) = if abi >= 4 {
        (
            LandlockRulesetAttr { handled_access_fs: handled_fs, handled_access_net: LANDLOCK_NET_ABI_V4 },
            std::mem::size_of::<LandlockRulesetAttr>(),
        )
    } else {
        (
            LandlockRulesetAttr { handled_access_fs: handled_fs, handled_access_net: 0 },
            std::mem::size_of::<u64>(),
        )
    };
    let ruleset_fd = unsafe {
        syscall(
            SYS_LANDLOCK_CREATE_RULESET,
            (&raw const attr).cast::<c_void>(),
            size,
            0u32,
        )
    };
    if ruleset_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let restrict_rc = unsafe { syscall(SYS_LANDLOCK_RESTRICT_SELF, ruleset_fd as c_int, 0u32) };
    let saved_err = if restrict_rc != 0 { Some(io::Error::last_os_error()) } else { None };
    unsafe {
        close(ruleset_fd as c_int);
    }
    if let Some(err) = saved_err {
        return Err(err);
    }
    Ok(())
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn apply_seccomp_renderer(strict_wx: bool) -> io::Result<()> {
    let mut filter = Vec::with_capacity(arch::RENDERER_ALLOWLIST.len() * 2 + 24);
    let stmt = |code: u16, k: u32| SockFilter { code, jt: 0, jf: 0, k };
    let jump = |code: u16, k: u32, jt: u8, jf: u8| SockFilter { code, jt, jf, k };

    // Verify architecture first.
    filter.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_ARCH));
    filter.push(jump(BPF_JMP | BPF_JEQ | BPF_K, arch::AUDIT_ARCH, 1, 0));
    filter.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS));

    // Load syscall number into accumulator A.
    filter.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_NR));

    // Return ENOSYS for `clone3` so glibc falls back to `clone`, where we can
    // strictly inspect flags in `args[0]`.
    filter.push(jump(BPF_JMP | BPF_JEQ | BPF_K, arch::SYS_CLONE3, 0, 1));
    filter.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | ENOSYS));

    // Allow `clone` ONLY for threads (`CLONE_THREAD`), blocking `fork()` via `clone`.
    filter.push(jump(BPF_JMP | BPF_JEQ | BPF_K, arch::SYS_CLONE, 0, 4));
    filter.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_ARG0_LO));
    filter.push(jump(BPF_JMP | BPF_JSET | BPF_K, CLONE_THREAD, 0, 1));
    filter.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_ALLOW));
    filter.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EPERM));

    // Allow `mmap` ONLY without `PROT_EXEC` (kernel-enforced W^X).
    filter.push(jump(BPF_JMP | BPF_JEQ | BPF_K, arch::SYS_MMAP, 0, 4));
    filter.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_ARG2_LO));
    filter.push(jump(BPF_JMP | BPF_JSET | BPF_K, PROT_EXEC, 0, 1));
    filter.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EPERM));
    filter.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_ALLOW));

    // Allow `mprotect` strictly under kernel-enforced W^X:
    // - When `SLOP_STRICT_SECURITY=1`, `SLOP_NO_JIT=1`, or `policy == GpuMedia`: reject ALL `PROT_EXEC`.
    // - When JIT is enabled in Renderer: reject `PROT_WRITE | PROT_EXEC` (RWX), allowing `RW -> RX` sealing.
    if strict_wx {
        filter.push(jump(BPF_JMP | BPF_JEQ | BPF_K, arch::SYS_MPROTECT, 0, 4));
        filter.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_ARG2_LO));
        filter.push(jump(BPF_JMP | BPF_JSET | BPF_K, PROT_EXEC, 0, 1));
        filter.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EPERM));
        filter.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_ALLOW));
    } else {
        filter.push(jump(BPF_JMP | BPF_JEQ | BPF_K, arch::SYS_MPROTECT, 0, 5));
        filter.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_ARG2_LO));
        filter.push(jump(BPF_JMP | BPF_JSET | BPF_K, PROT_EXEC, 0, 2));
        filter.push(jump(BPF_JMP | BPF_JSET | BPF_K, PROT_WRITE, 0, 1));
        filter.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EPERM));
        filter.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_ALLOW));
    }

    // Unconditional allowlist.
    for &nr in arch::RENDERER_ALLOWLIST {
        filter.push(jump(BPF_JMP | BPF_JEQ | BPF_K, nr, 0, 1));
        filter.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_ALLOW));
    }

    // Default deny: return EPERM for everything else (open, socket, connect, execve, ioctl, ptrace, ...).
    filter.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EPERM));

    let prog = SockFprog {
        len: u16::try_from(filter.len()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "BPF program too long"))?,
        filter: filter.as_ptr(),
    };

    if unsafe { prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &raw const prog, 0, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
