//! Windows OS process sandbox (zero external crates).
//!
//! Enforces:
//! 1. **Job Object** (`ActiveProcessLimit = 1`, `KILL_ON_JOB_CLOSE`, full UI
//!    restrictions blocking clipboard/desktop/handle/display access).
//! 2. **Process Mitigation Policies** (`SetProcessMitigationPolicy`):
//!    - `ProcessDynamicCodePolicy`: prohibit dynamic/JIT executable code (ACG).
//!    - `ProcessStrictHandleCheckPolicy`: trap invalid handle references.
//!    - `ProcessSystemCallDisablePolicy`: disable Win32k GUI syscalls.
//!    - `ProcessImageLoadPolicy`: block remote & low-integrity DLL loads.
//!    - `ProcessExtensionPointDisablePolicy`: block global DLL hook injection.
//!
//! The token itself (restricted, low integrity) is set by the parent when
//! it starts the process: see `windows_spawn.rs`. [`lockdown`] drops the
//! start-up impersonation token and reports what the token is.

use crate::{SandboxPolicy, SandboxReport};
use std::ffi::c_void;
use std::io;

const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: u32 = 9;
const JOB_OBJECT_BASIC_UI_RESTRICTIONS: u32 = 4;

const JOB_OBJECT_LIMIT_ACTIVE_PROCESS: u32 = 0x0000_0008;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

const JOB_OBJECT_UILIMIT_HANDLES: u32 = 0x0000_0001;
const JOB_OBJECT_UILIMIT_READCLIPBOARD: u32 = 0x0000_0002;
const JOB_OBJECT_UILIMIT_WRITECLIPBOARD: u32 = 0x0000_0004;
const JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS: u32 = 0x0000_0008;
const JOB_OBJECT_UILIMIT_DISPLAYSETTINGS: u32 = 0x0000_0010;
const JOB_OBJECT_UILIMIT_GLOBALATOMS: u32 = 0x0000_0020;
const JOB_OBJECT_UILIMIT_DESKTOP: u32 = 0x0000_0040;
const JOB_OBJECT_UILIMIT_EXITWINDOWS: u32 = 0x0000_0080;

const PROCESS_DYNAMIC_CODE_POLICY: u32 = 2;
const PROCESS_STRICT_HANDLE_CHECK_POLICY: u32 = 3;
const PROCESS_SYSTEM_CALL_DISABLE_POLICY: u32 = 4;
const PROCESS_EXTENSION_POINT_DISABLE_POLICY: u32 = 6;
const PROCESS_IMAGE_LOAD_POLICY: u32 = 10;

#[repr(C)]
#[derive(Default)]
struct JobObjectBasicLimitInformation {
    per_process_user_time_limit: i64,
    per_job_user_time_limit: i64,
    limit_flags: u32,
    minimum_working_set_size: usize,
    maximum_working_set_size: usize,
    active_process_limit: u32,
    affinity: usize,
    priority_class: u32,
    scheduling_class: u32,
}

#[repr(C)]
#[derive(Default)]
struct IoCounters {
    read_op_count: u64,
    write_op_count: u64,
    other_op_count: u64,
    read_transfer_count: u64,
    write_transfer_count: u64,
    other_transfer_count: u64,
}

#[repr(C)]
#[derive(Default)]
struct JobObjectExtendedLimitInformation {
    basic_limit_information: JobObjectBasicLimitInformation,
    io_info: IoCounters,
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory_used: usize,
    peak_job_memory_used: usize,
}

#[repr(C)]
struct JobObjectBasicUiRestrictions {
    ui_restrictions_class: u32,
}

const SEM_FAILCRITICALERRORS: u32 = 0x0001;
const SEM_NOGPFAULTERRORBOX: u32 = 0x0002;
const SEM_NOOPENFILEERRORBOX: u32 = 0x8000;

unsafe extern "system" {
    fn GetCurrentProcess() -> *mut c_void;
    fn CreateJobObjectW(attrs: *mut c_void, name: *const u16) -> *mut c_void;
    fn SetInformationJobObject(job: *mut c_void, info_class: u32, info: *const c_void, len: u32) -> i32;
    fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
    fn SetProcessMitigationPolicy(policy: u32, buffer: *const c_void, length: usize) -> i32;
    fn SetErrorMode(mode: u32) -> u32;
    fn GetCurrentThread() -> *mut c_void;
    fn CloseHandle(handle: *mut c_void) -> i32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenThreadToken(thread: *mut c_void, access: u32, open_as_self: i32, token: *mut *mut c_void) -> i32;
    fn GetTokenInformation(token: *mut c_void, class: u32, info: *mut c_void, len: u32, ret: *mut u32) -> i32;
    fn IsTokenRestricted(token: *mut c_void) -> i32;
    fn GetSidSubAuthorityCount(sid: *mut c_void) -> *mut u8;
    fn GetSidSubAuthority(sid: *mut c_void, n: u32) -> *mut u32;
    fn RevertToSelf() -> i32;
}

const TOKEN_QUERY: u32 = 0x0008;
const TOKEN_INTEGRITY_LEVEL_CLASS: u32 = 25;
/// `SECURITY_MANDATORY_LOW_RID`.
const LOW_INTEGRITY_RID: u32 = 0x1000;

/// Whether this process's primary token is restricted, and its integrity
/// level (the RID of the mandatory label).
fn process_token_state() -> io::Result<(bool, u32)> {
    // GetCurrentProcessToken(): a pseudo-handle that needs no access check,
    // which a `Lockdown` token would fail even for its own token.
    let token = -4isize as *mut c_void;
    let restricted = unsafe { IsTokenRestricted(token) } != 0;
    let mut buf = [0u64; 16];
    let mut len = 0u32;
    let ok = unsafe { GetTokenInformation(token, TOKEN_INTEGRITY_LEVEL_CLASS, buf.as_mut_ptr().cast(), 128, &mut len) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // TOKEN_MANDATORY_LABEL { SID_AND_ATTRIBUTES Label }: the SID pointer comes first.
    let sid = buf[0] as usize as *mut c_void;
    let rid = unsafe {
        let n = *GetSidSubAuthorityCount(sid);
        *GetSidSubAuthority(sid, u32::from(n).saturating_sub(1))
    };
    Ok((restricted, rid))
}

/// Whether the current thread still holds an impersonation token. Opening
/// it may be refused (the process token may not open the token object), so
/// only `ERROR_NO_TOKEN` counts as "none".
pub(crate) fn thread_is_impersonating() -> bool {
    const ERROR_NO_TOKEN: i32 = 1008;
    let mut token = std::ptr::null_mut();
    if unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token) } != 0 {
        unsafe { CloseHandle(token) };
        return true;
    }
    io::Error::last_os_error().raw_os_error() != Some(ERROR_NO_TOKEN)
}

pub fn lockdown(policy: SandboxPolicy) -> io::Result<SandboxReport> {
    // Suppress modal Windows crash/error dialogs in sandboxed child processes
    // so an unexpected fault exits cleanly to the browser's crash handler.
    unsafe {
        let _ = SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX);
    }
    let mut report = SandboxReport::default();

    // 0. The token the parent gave this process (see `windows_spawn`). It is
    // read while the start-up impersonation token still allows that, and the
    // impersonation is then dropped for good: from here on every access
    // check uses the restricted, low-integrity process token.
    if let Ok((restricted, rid)) = process_token_state() {
        report.restricted_token = restricted;
        report.low_integrity = rid <= LOW_INTEGRITY_RID;
    }
    report.startup_token = thread_is_impersonating();
    if unsafe { RevertToSelf() } == 0 || thread_is_impersonating() {
        return Err(io::Error::other("could not drop the start-up impersonation token"));
    }

    // 1. Job object restricting subprocess creation and desktop/UI access.
    if apply_job_object().is_ok() {
        report.job_object = true;
    }

    let strict_security = crate::is_strict_security();
    report.strict_security = strict_security;

    // 2. Process mitigation policies.
    if matches!(policy, SandboxPolicy::Renderer | SandboxPolicy::GpuMedia) {
        let mut any_mit = false;

        // Prohibit dynamic/JIT executable code (W^X / ACG).
        // When `SLOP_STRICT_SECURITY=1`, `SLOP_NO_JIT=1`, or `policy == GpuMedia`,
        // enforce strict `ProhibitDynamicCode` (`0b01`, NO `AllowThreadOptOut`).
        // Otherwise in the renderer with JIT enabled, set `AllowThreadOptOut` (`0b11`)
        // so `slop_js::jit::mem` can momentarily opt out ONLY around `VirtualProtect(RW -> RX)`.
        let use_strict_acg = strict_security || policy == SandboxPolicy::GpuMedia;
        let acg: u32 = if use_strict_acg {
            0b01 // ProhibitDynamicCode (strict, no AllowThreadOptOut)
        } else {
            0b11 // ProhibitDynamicCode | AllowThreadOptOut
        };
        if unsafe { SetProcessMitigationPolicy(PROCESS_DYNAMIC_CODE_POLICY, (&raw const acg).cast(), 4) } != 0 {
            any_mit = true;
            report.acg = true;
            report.strict_acg = use_strict_acg;
        }

        // Strict handle checks.
        let strict: u32 = 0b11; // RaiseExceptionOnInvalidHandleReference | HandleExceptionsPermanentlyEnabled
        if unsafe { SetProcessMitigationPolicy(PROCESS_STRICT_HANDLE_CHECK_POLICY, (&raw const strict).cast(), 4) } != 0 {
            any_mit = true;
        }

        // Disable Win32k GUI syscalls.
        let win32k: u32 = 1; // DisallowWin32kSystemCalls
        if unsafe { SetProcessMitigationPolicy(PROCESS_SYSTEM_CALL_DISABLE_POLICY, (&raw const win32k).cast(), 4) } != 0 {
            any_mit = true;
        }

        // Disable legacy extension points / DLL hooks.
        let ext: u32 = 1;
        if unsafe { SetProcessMitigationPolicy(PROCESS_EXTENSION_POINT_DISABLE_POLICY, (&raw const ext).cast(), 4) } != 0 {
            any_mit = true;
        }

        // Block remote and low-integrity image loads.
        let img: u32 = 0b11; // NoRemoteImages | NoLowMandatoryLabelImages
        if unsafe { SetProcessMitigationPolicy(PROCESS_IMAGE_LOAD_POLICY, (&raw const img).cast(), 4) } != 0 {
            any_mit = true;
        }

        report.win_mitigations = any_mit;
    }

    Ok(report)
}

fn apply_job_object() -> io::Result<()> {
    let job = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
    if job.is_null() {
        return Err(io::Error::last_os_error());
    }
    let mut ext = JobObjectExtendedLimitInformation::default();
    ext.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_ACTIVE_PROCESS | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    ext.basic_limit_information.active_process_limit = 1;
    let ok_ext = unsafe {
        SetInformationJobObject(
            job,
            JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
            (&raw const ext).cast(),
            std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
        )
    };
    if ok_ext == 0 {
        return Err(io::Error::last_os_error());
    }
    let ui = JobObjectBasicUiRestrictions {
        ui_restrictions_class: JOB_OBJECT_UILIMIT_HANDLES
            | JOB_OBJECT_UILIMIT_READCLIPBOARD
            | JOB_OBJECT_UILIMIT_WRITECLIPBOARD
            | JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS
            | JOB_OBJECT_UILIMIT_DISPLAYSETTINGS
            | JOB_OBJECT_UILIMIT_GLOBALATOMS
            | JOB_OBJECT_UILIMIT_DESKTOP
            | JOB_OBJECT_UILIMIT_EXITWINDOWS,
    };
    let _ = unsafe {
        SetInformationJobObject(
            job,
            JOB_OBJECT_BASIC_UI_RESTRICTIONS,
            (&raw const ui).cast(),
            std::mem::size_of::<JobObjectBasicUiRestrictions>() as u32,
        )
    };
    let ok_assign = unsafe { AssignProcessToJobObject(job, GetCurrentProcess()) };
    if ok_assign == 0 {
        return Err(io::Error::last_os_error());
    }
    // Intentionally leak `job` handle for the lifetime of the renderer process
    // (`KILL_ON_JOB_CLOSE` terminates the job when the handle closes).
    Ok(())
}
