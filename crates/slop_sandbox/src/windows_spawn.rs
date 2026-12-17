//! Starting a child process inside the Windows sandbox.
//!
//! The parent does the parts a child cannot be trusted to do for itself,
//! in the way Chromium's broker does:
//!
//! 1. It builds a **restricted primary token** from its own token
//!    (`CreateRestrictedToken`): every privilege but `SeChangeNotify`
//!    removed, the user's SID and groups made deny-only, and a list of
//!    restricting SIDs that every access check must also pass. The token gets
//!    the **low integrity level**, so it cannot write to anything labelled
//!    medium (the user's files, registry and processes).
//! 2. It starts the child **suspended** with `CreateProcessAsUserW` and that
//!    token, and passes only the handles named in
//!    `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` (the IPC pipes and stderr).
//! 3. It puts the child in a **job object** it owns itself (one process at
//!    most, no clipboard, desktop or global atoms; closing the job kills the
//!    child, so renderers die with the browser).
//! 4. It gives the suspended main thread an **impersonation token** with the
//!    same access as the user (but the low integrity level), so the loader,
//!    the settings and the fonts can still be read during start-up. The child
//!    drops it with `RevertToSelf` in [`crate::lockdown`], before it reads
//!    any web content; from then on only the restricted token counts.
//!
//! Only then is the main thread resumed.

use std::ffi::{OsStr, OsString, c_void};
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{FromRawHandle, RawHandle};
use std::os::windows::process::ExitStatusExt;
use std::path::Path;
use std::process::ExitStatus;
use std::sync::Mutex;

type Handle = *mut c_void;

const TOKEN_ASSIGN_PRIMARY: u32 = 0x0001;
const TOKEN_DUPLICATE: u32 = 0x0002;
const TOKEN_IMPERSONATE: u32 = 0x0004;
const TOKEN_QUERY: u32 = 0x0008;
const TOKEN_ADJUST_DEFAULT: u32 = 0x0080;

const TOKEN_USER_CLASS: u32 = 1;
const TOKEN_GROUPS_CLASS: u32 = 2;
const TOKEN_DEFAULT_DACL_CLASS: u32 = 6;
const TOKEN_INTEGRITY_LEVEL_CLASS: u32 = 25;

const SE_GROUP_ENABLED: u32 = 0x0000_0004;
const SE_GROUP_USE_FOR_DENY_ONLY: u32 = 0x0000_0010;
const SE_GROUP_INTEGRITY: u32 = 0x0000_0020;
const SE_GROUP_LOGON_ID: u32 = 0xC000_0000;

const DISABLE_MAX_PRIVILEGE: u32 = 0x1;
const SECURITY_IMPERSONATION: u32 = 2;
const TOKEN_TYPE_IMPERSONATION: u32 = 2;

const ACL_REVISION: u32 = 2;
const GENERIC_ALL: u32 = 0x1000_0000;

const CREATE_SUSPENDED: u32 = 0x0000_0004;
const CREATE_UNICODE_ENVIRONMENT: u32 = 0x0000_0400;
const EXTENDED_STARTUPINFO_PRESENT: u32 = 0x0008_0000;
const DETACHED_PROCESS: u32 = 0x0000_0008;
const STARTF_USESTDHANDLES: u32 = 0x0000_0100;
const PROC_THREAD_ATTRIBUTE_HANDLE_LIST: usize = 0x0002_0002;
const PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY: usize = 0x0002_0007;
const HANDLE_FLAG_INHERIT: u32 = 0x1;

// Process-creation mitigation policy bits (`WinBase.h` / `PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY`).
const MITIGATION_DEP_ENABLE: u64 = 0x01;
const MITIGATION_SEHOP_ENABLE: u64 = 0x04;
const MITIGATION_HEAP_TERMINATE_ALWAYS_ON: u64 = 1u64 << 12;
const MITIGATION_BOTTOM_UP_ASLR_ALWAYS_ON: u64 = 1u64 << 16;
const MITIGATION_HIGH_ENTROPY_ASLR_ALWAYS_ON: u64 = 1u64 << 20;
const MITIGATION_STRICT_HANDLE_CHECKS_ALWAYS_ON: u64 = 1u64 << 24;
const MITIGATION_EXTENSION_POINT_DISABLE_ALWAYS_ON: u64 = 1u64 << 32;
const MITIGATION_FONT_DISABLE_ALWAYS_ON: u64 = 1u64 << 48;
const MITIGATION_IMAGE_LOAD_NO_REMOTE_ALWAYS_ON: u64 = 1u64 << 52;
const MITIGATION_IMAGE_LOAD_NO_LOW_LABEL_ALWAYS_ON: u64 = 1u64 << 56;

/// Creation-time mitigations applied at `CreateProcessAsUserW` to every
/// sandboxed child process so protections are active before startup DLLs load.
const CHILD_SPAWN_MITIGATION_POLICY: u64 = MITIGATION_DEP_ENABLE
    | MITIGATION_SEHOP_ENABLE
    | MITIGATION_HEAP_TERMINATE_ALWAYS_ON
    | MITIGATION_BOTTOM_UP_ASLR_ALWAYS_ON
    | MITIGATION_HIGH_ENTROPY_ASLR_ALWAYS_ON
    | MITIGATION_STRICT_HANDLE_CHECKS_ALWAYS_ON
    | MITIGATION_EXTENSION_POINT_DISABLE_ALWAYS_ON
    | MITIGATION_FONT_DISABLE_ALWAYS_ON
    | MITIGATION_IMAGE_LOAD_NO_REMOTE_ALWAYS_ON
    | MITIGATION_IMAGE_LOAD_NO_LOW_LABEL_ALWAYS_ON;

const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: u32 = 9;
const JOB_OBJECT_BASIC_UI_RESTRICTIONS: u32 = 4;
const JOB_OBJECT_LIMIT_ACTIVE_PROCESS: u32 = 0x0000_0008;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
const JOB_OBJECT_UILIMIT_ALL: u32 = 0x0000_00FF;

const WAIT_OBJECT_0: u32 = 0;
const WAIT_TIMEOUT: u32 = 0x102;
const INFINITE: u32 = 0xFFFF_FFFF;

/// How much the child's token is restricted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenLevel {
    /// The parent's own token: no sandbox (`SLOP_NO_SANDBOX=1`).
    Unrestricted,
    /// Restricting SIDs `Everyone`, `Users`, `RESTRICTED` and the logon
    /// session: the user's own files, registry hive and processes are out of
    /// reach; files every user may read (`C:\Windows`) are not. Chromium calls
    /// this level `USER_LIMITED`.
    Limited,
    /// The only restricting SID is the null SID, so no access check on a
    /// securable object can succeed after start-up. Chromium's
    /// `USER_LOCKDOWN`, used for its renderers.
    Lockdown,
}

impl TokenLevel {
    /// The level asked for with `SLOP_SANDBOX_TOKEN` (`limited`, `lockdown`),
    /// or `default`.
    pub fn from_env(default: TokenLevel) -> TokenLevel {
        if crate::is_sandbox_disabled() {
            return TokenLevel::Unrestricted;
        }
        match std::env::var("SLOP_SANDBOX_TOKEN").ok().as_deref() {
            Some("limited") => TokenLevel::Limited,
            Some("lockdown") => TokenLevel::Lockdown,
            _ => default,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SidAndAttributes {
    sid: *mut c_void,
    attributes: u32,
}

#[repr(C)]
struct StartupInfoW {
    cb: u32,
    reserved: *mut u16,
    desktop: *mut u16,
    title: *mut u16,
    x: u32,
    y: u32,
    x_size: u32,
    y_size: u32,
    x_count_chars: u32,
    y_count_chars: u32,
    fill_attribute: u32,
    flags: u32,
    show_window: u16,
    cb_reserved2: u16,
    reserved2: *mut u8,
    std_input: Handle,
    std_output: Handle,
    std_error: Handle,
}

#[repr(C)]
struct StartupInfoExW {
    startup_info: StartupInfoW,
    attribute_list: *mut c_void,
}

#[repr(C)]
struct ProcessInformation {
    process: Handle,
    thread: Handle,
    process_id: u32,
    thread_id: u32,
}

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
    counts: [u64; 6],
}

#[repr(C)]
#[derive(Default)]
struct JobObjectExtendedLimitInformation {
    basic: JobObjectBasicLimitInformation,
    io: IoCounters,
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory_used: usize,
    peak_job_memory_used: usize,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> Handle;
    fn CloseHandle(handle: Handle) -> i32;
    fn LocalFree(mem: *mut c_void) -> *mut c_void;
    fn CreatePipe(read: *mut Handle, write: *mut Handle, attrs: *mut c_void, size: u32) -> i32;
    fn SetHandleInformation(handle: Handle, mask: u32, flags: u32) -> i32;
    fn InitializeProcThreadAttributeList(list: *mut c_void, count: u32, flags: u32, size: *mut usize) -> i32;
    fn UpdateProcThreadAttribute(
        list: *mut c_void,
        flags: u32,
        attribute: usize,
        value: *const c_void,
        size: usize,
        previous: *mut c_void,
        return_size: *mut usize,
    ) -> i32;
    fn DeleteProcThreadAttributeList(list: *mut c_void);
    fn CreateProcessW(
        app: *const u16,
        cmdline: *mut u16,
        process_attrs: *mut c_void,
        thread_attrs: *mut c_void,
        inherit: i32,
        flags: u32,
        env: *mut c_void,
        cwd: *const u16,
        startup: *mut StartupInfoW,
        info: *mut ProcessInformation,
    ) -> i32;
    fn ResumeThread(thread: Handle) -> u32;
    fn TerminateProcess(process: Handle, code: u32) -> i32;
    fn WaitForSingleObject(handle: Handle, millis: u32) -> u32;
    fn GetExitCodeProcess(process: Handle, code: *mut u32) -> i32;
    fn CreateJobObjectW(attrs: *mut c_void, name: *const u16) -> Handle;
    fn SetInformationJobObject(job: Handle, class: u32, info: *const c_void, len: u32) -> i32;
    fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> i32;
    fn GetTokenInformation(token: Handle, class: u32, info: *mut c_void, len: u32, ret: *mut u32) -> i32;
    fn SetTokenInformation(token: Handle, class: u32, info: *const c_void, len: u32) -> i32;
    fn CreateRestrictedToken(
        existing: Handle,
        flags: u32,
        disable_count: u32,
        disable: *const SidAndAttributes,
        delete_priv_count: u32,
        delete_privs: *const c_void,
        restrict_count: u32,
        restrict: *const SidAndAttributes,
        new_token: *mut Handle,
    ) -> i32;
    fn DuplicateTokenEx(
        existing: Handle,
        access: u32,
        attrs: *mut c_void,
        level: u32,
        token_type: u32,
        new_token: *mut Handle,
    ) -> i32;
    fn CreateProcessAsUserW(
        token: Handle,
        app: *const u16,
        cmdline: *mut u16,
        process_attrs: *mut c_void,
        thread_attrs: *mut c_void,
        inherit: i32,
        flags: u32,
        env: *mut c_void,
        cwd: *const u16,
        startup: *mut StartupInfoW,
        info: *mut ProcessInformation,
    ) -> i32;
    fn SetThreadToken(thread: *mut Handle, token: Handle) -> i32;
    fn ConvertStringSidToSidW(string: *const u16, sid: *mut *mut c_void) -> i32;
    fn EqualSid(a: *mut c_void, b: *mut c_void) -> i32;
    fn GetLengthSid(sid: *mut c_void) -> u32;
    fn InitializeAcl(acl: *mut c_void, len: u32, revision: u32) -> i32;
    fn AddAccessAllowedAce(acl: *mut c_void, revision: u32, mask: u32, sid: *mut c_void) -> i32;
}

fn last_error(what: &str) -> io::Error {
    let e = io::Error::last_os_error();
    io::Error::new(e.kind(), format!("{what}: {e}"))
}

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// A handle closed on drop.
struct Owned(Handle);

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CloseHandle(self.0) };
        }
    }
}

/// A SID allocated by `ConvertStringSidToSidW`.
struct Sid(*mut c_void);

impl Sid {
    fn parse(s: &str) -> io::Result<Sid> {
        let w = wide(OsStr::new(s));
        let mut sid = std::ptr::null_mut();
        if unsafe { ConvertStringSidToSidW(w.as_ptr(), &mut sid) } == 0 {
            return Err(last_error("ConvertStringSidToSidW"));
        }
        Ok(Sid(sid))
    }
}

impl Drop for Sid {
    fn drop(&mut self) {
        unsafe { LocalFree(self.0) };
    }
}

const SID_EVERYONE: &str = "S-1-1-0";
const SID_NULL: &str = "S-1-0-0";
const SID_USERS: &str = "S-1-5-32-545";
const SID_RESTRICTED: &str = "S-1-5-12";
const SID_INTERACTIVE: &str = "S-1-5-4";
const SID_AUTHENTICATED: &str = "S-1-5-11";
const SID_SYSTEM: &str = "S-1-5-18";
const SID_LOW_INTEGRITY: &str = "S-1-16-4096";

/// `GetTokenInformation` into an 8-byte-aligned buffer.
fn token_info(token: Handle, class: u32) -> io::Result<Vec<u64>> {
    let mut len = 0u32;
    unsafe { GetTokenInformation(token, class, std::ptr::null_mut(), 0, &mut len) };
    if len == 0 {
        return Err(last_error("GetTokenInformation(size)"));
    }
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    if unsafe { GetTokenInformation(token, class, buf.as_mut_ptr().cast(), len, &mut len) } == 0 {
        return Err(last_error("GetTokenInformation"));
    }
    Ok(buf)
}

/// The SID_AND_ATTRIBUTES entries of a `TOKEN_GROUPS` buffer.
fn groups(buf: &[u64]) -> &[SidAndAttributes] {
    // TOKEN_GROUPS: a u32 count, then the array at pointer alignment.
    let count = buf[0] as u32 as usize;
    let offset = std::mem::align_of::<SidAndAttributes>().max(4);
    let base = unsafe { buf.as_ptr().cast::<u8>().add(offset) }.cast::<SidAndAttributes>();
    unsafe { std::slice::from_raw_parts(base, count) }
}

/// The user's SID from a `TOKEN_USER` buffer.
fn user_sid(buf: &[u64]) -> *mut c_void {
    unsafe { (*buf.as_ptr().cast::<SidAndAttributes>()).sid }
}

fn set_low_integrity(token: Handle, low: &Sid) -> io::Result<()> {
    let label = SidAndAttributes { sid: low.0, attributes: SE_GROUP_INTEGRITY };
    let len = std::mem::size_of::<SidAndAttributes>() as u32 + unsafe { GetLengthSid(low.0) };
    if unsafe { SetTokenInformation(token, TOKEN_INTEGRITY_LEVEL_CLASS, (&raw const label).cast(), len) } == 0 {
        return Err(last_error("SetTokenInformation(integrity)"));
    }
    Ok(())
}

/// Give objects the child creates a DACL that its own restricted token can
/// still open (the default one names only the user, who is deny-only).
fn set_default_dacl(token: Handle, sids: &[*mut c_void]) -> io::Result<()> {
    let mut len = 8u32; // ACL header
    for &sid in sids {
        len += 8 + unsafe { GetLengthSid(sid) }; // ACCESS_ALLOWED_ACE minus SidStart, plus the SID
    }
    let mut acl = vec![0u64; (len as usize).div_ceil(8)];
    if unsafe { InitializeAcl(acl.as_mut_ptr().cast(), len, ACL_REVISION) } == 0 {
        return Err(last_error("InitializeAcl"));
    }
    for &sid in sids {
        if unsafe { AddAccessAllowedAce(acl.as_mut_ptr().cast(), ACL_REVISION, GENERIC_ALL, sid) } == 0 {
            return Err(last_error("AddAccessAllowedAce"));
        }
    }
    let dacl_ptr: *mut c_void = acl.as_mut_ptr().cast();
    if unsafe {
        SetTokenInformation(token, TOKEN_DEFAULT_DACL_CLASS, (&raw const dacl_ptr).cast(), std::mem::size_of::<*mut c_void>() as u32)
    } == 0
    {
        return Err(last_error("SetTokenInformation(default DACL)"));
    }
    Ok(())
}

/// The restricted primary token and the start-up impersonation token.
struct Tokens {
    primary: Owned,
    startup: Owned,
}

fn build_tokens(level: TokenLevel) -> io::Result<Tokens> {
    let mut own = std::ptr::null_mut();
    if unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT, &mut own)
    } == 0
    {
        return Err(last_error("OpenProcessToken"));
    }
    let own = Owned(own);
    let user_buf = token_info(own.0, TOKEN_USER_CLASS)?;
    let user = user_sid(&user_buf);
    let group_buf = token_info(own.0, TOKEN_GROUPS_CLASS)?;
    let groups = groups(&group_buf);

    let everyone = Sid::parse(SID_EVERYONE)?;
    let users = Sid::parse(SID_USERS)?;
    let restricted = Sid::parse(SID_RESTRICTED)?;
    let interactive = Sid::parse(SID_INTERACTIVE)?;
    let authenticated = Sid::parse(SID_AUTHENTICATED)?;
    let system = Sid::parse(SID_SYSTEM)?;
    let null = Sid::parse(SID_NULL)?;
    let low = Sid::parse(SID_LOW_INTEGRITY)?;
    let logon = groups.iter().find(|g| g.attributes & SE_GROUP_LOGON_ID == SE_GROUP_LOGON_ID).map(|g| g.sid);

    // --- The primary (lockdown) token. ---
    let keep_enabled: Vec<*mut c_void> = match level {
        TokenLevel::Limited => {
            let mut v = vec![everyone.0, users.0, interactive.0, authenticated.0];
            v.extend(logon);
            v
        }
        _ => Vec::new(),
    };
    let mut deny = vec![SidAndAttributes { sid: user, attributes: 0 }];
    for g in groups {
        if g.attributes & SE_GROUP_INTEGRITY != 0 || g.attributes & SE_GROUP_USE_FOR_DENY_ONLY != 0 {
            continue;
        }
        if keep_enabled.iter().any(|&k| unsafe { EqualSid(k, g.sid) } != 0) {
            continue;
        }
        deny.push(SidAndAttributes { sid: g.sid, attributes: 0 });
    }
    let restrict: Vec<SidAndAttributes> = match level {
        TokenLevel::Limited => {
            let mut v = vec![everyone.0, users.0, restricted.0];
            v.extend(logon);
            v.into_iter().map(|sid| SidAndAttributes { sid, attributes: 0 }).collect()
        }
        _ => vec![SidAndAttributes { sid: null.0, attributes: 0 }],
    };
    let mut primary = std::ptr::null_mut();
    if unsafe {
        CreateRestrictedToken(
            own.0,
            DISABLE_MAX_PRIVILEGE,
            deny.len() as u32,
            deny.as_ptr(),
            0,
            std::ptr::null(),
            restrict.len() as u32,
            restrict.as_ptr(),
            &mut primary,
        )
    } == 0
    {
        return Err(last_error("CreateRestrictedToken(lockdown)"));
    }
    let primary = Owned(primary);
    set_low_integrity(primary.0, &low)?;
    let mut dacl_sids = vec![system.0, user, restricted.0];
    dacl_sids.extend(logon);
    set_default_dacl(primary.0, &dacl_sids)?;

    // --- The start-up token: the same access as the user, but restricted
    // (an impersonation token must be restricted when the process token is)
    // and at the low integrity level (it may not be above the process's). ---
    let mut same: Vec<SidAndAttributes> = vec![SidAndAttributes { sid: user, attributes: 0 }];
    for g in groups {
        if g.attributes & SE_GROUP_INTEGRITY != 0 || g.attributes & SE_GROUP_ENABLED == 0 {
            continue;
        }
        same.push(SidAndAttributes { sid: g.sid, attributes: 0 });
    }
    same.push(SidAndAttributes { sid: restricted.0, attributes: 0 });
    let mut startup_primary = std::ptr::null_mut();
    if unsafe {
        CreateRestrictedToken(own.0, 0, 0, std::ptr::null(), 0, std::ptr::null(), same.len() as u32, same.as_ptr(), &mut startup_primary)
    } == 0
    {
        return Err(last_error("CreateRestrictedToken(startup)"));
    }
    let startup_primary = Owned(startup_primary);
    set_low_integrity(startup_primary.0, &low)?;
    set_default_dacl(startup_primary.0, &dacl_sids)?;
    let mut startup = std::ptr::null_mut();
    if unsafe {
        DuplicateTokenEx(
            startup_primary.0,
            TOKEN_IMPERSONATE | TOKEN_QUERY | TOKEN_ADJUST_DEFAULT,
            std::ptr::null_mut(),
            SECURITY_IMPERSONATION,
            TOKEN_TYPE_IMPERSONATION,
            &mut startup,
        )
    } == 0
    {
        return Err(last_error("DuplicateTokenEx"));
    }
    Ok(Tokens { primary, startup: Owned(startup) })
}

#[link(name = "user32")]
unsafe extern "system" {
    fn CreateWindowStationW(name: *const u16, flags: u32, access: u32, attrs: *mut SecurityAttributes) -> Handle;
    fn GetProcessWindowStation() -> Handle;
    fn SetProcessWindowStation(winsta: Handle) -> i32;
    fn CreateDesktopW(name: *const u16, device: *const u16, mode: *mut c_void, flags: u32, access: u32, attrs: *mut SecurityAttributes) -> Handle;
    fn GetUserObjectInformationW(object: Handle, index: i32, info: *mut c_void, len: u32, needed: *mut u32) -> i32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl: *const u16, revision: u32, sd: *mut *mut c_void, len: *mut u32) -> i32;
}

#[repr(C)]
struct SecurityAttributes {
    length: u32,
    descriptor: *mut c_void,
    inherit: i32,
}

/// Who may use the sandbox's window station and desktop: the children's
/// tokens (null SID for `Lockdown`, RESTRICTED and Everyone for `Limited`),
/// SYSTEM and the owner, at low integrity. Nothing else runs there.
const ALT_DESKTOP_SDDL: &str = "D:(A;;GA;;;SY)(A;;GA;;;OW)(A;;GA;;;WD)(A;;GA;;;RC)(A;;GA;;;S-1-0-0)S:(ML;;NW;;;LW)";

/// `"<window station>\\<desktop>"`, NUL-terminated: a window station and
/// desktop of the browser's own, made once, where sandboxed children run.
/// They cannot see, hook or send input to the user's windows from there, and
/// a token whose only restricting SID is the null SID can still open them
/// (it cannot open the user's desktop, so `user32` fails to start).
fn alt_desktop() -> io::Result<&'static [u16]> {
    static DESKTOP: std::sync::OnceLock<Result<Vec<u16>, String>> = std::sync::OnceLock::new();
    DESKTOP.get_or_init(|| create_alt_desktop().map_err(|e| e.to_string())).as_deref().map_err(|e| io::Error::other(e.clone()))
}

fn create_alt_desktop() -> io::Result<Vec<u16>> {
    const GENERIC_ALL_ACCESS: u32 = 0x1000_0000;
    const UOI_NAME: i32 = 2;
    let sddl = wide(OsStr::new(ALT_DESKTOP_SDDL));
    let mut sd = std::ptr::null_mut();
    if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), 1, &mut sd, std::ptr::null_mut()) } == 0 {
        return Err(last_error("ConvertStringSecurityDescriptorToSecurityDescriptorW"));
    }
    let mut attrs = SecurityAttributes { length: std::mem::size_of::<SecurityAttributes>() as u32, descriptor: sd, inherit: 0 };
    // A nameless window station gets a name from the system.
    let winsta = unsafe { CreateWindowStationW(std::ptr::null(), 0, GENERIC_ALL_ACCESS, &mut attrs) };
    if winsta.is_null() {
        let e = last_error("CreateWindowStationW");
        unsafe { LocalFree(sd) };
        return Err(e);
    }
    // A desktop is made on the process's current window station, so switch
    // to the new one for that call only.
    let original = unsafe { GetProcessWindowStation() };
    if unsafe { SetProcessWindowStation(winsta) } == 0 {
        unsafe { LocalFree(sd) };
        return Err(last_error("SetProcessWindowStation"));
    }
    let desktop_name = wide(OsStr::new(&format!("slopbrowse-sandbox-{}", std::process::id())));
    let desktop = unsafe { CreateDesktopW(desktop_name.as_ptr(), std::ptr::null(), std::ptr::null_mut(), 0, GENERIC_ALL_ACCESS, &mut attrs) };
    let desktop_err = if desktop.is_null() { Some(last_error("CreateDesktopW")) } else { None };
    unsafe { SetProcessWindowStation(original) };
    unsafe { LocalFree(sd) };
    if let Some(e) = desktop_err {
        return Err(e);
    }
    let mut buf = [0u16; 256];
    let mut needed = 0u32;
    if unsafe { GetUserObjectInformationW(winsta, UOI_NAME, buf.as_mut_ptr().cast(), (buf.len() * 2) as u32, &mut needed) } == 0 {
        return Err(last_error("GetUserObjectInformationW"));
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let mut full: Vec<u16> = buf[..len].to_vec();
    full.push(b'\\' as u16);
    full.extend_from_slice(&desktop_name[..desktop_name.len() - 1]);
    full.push(0);
    // Both handles stay open for the browser's life: the objects go away
    // when the last handle closes.
    Ok(full)
}

fn create_job() -> io::Result<Owned> {
    let job = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
    if job.is_null() {
        return Err(last_error("CreateJobObjectW"));
    }
    let job = Owned(job);
    let mut ext = JobObjectExtendedLimitInformation::default();
    ext.basic.limit_flags = JOB_OBJECT_LIMIT_ACTIVE_PROCESS | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    ext.basic.active_process_limit = 1;
    if unsafe {
        SetInformationJobObject(
            job.0,
            JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
            (&raw const ext).cast(),
            std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
        )
    } == 0
    {
        return Err(last_error("SetInformationJobObject(limits)"));
    }
    let ui: u32 = JOB_OBJECT_UILIMIT_ALL;
    if unsafe { SetInformationJobObject(job.0, JOB_OBJECT_BASIC_UI_RESTRICTIONS, (&raw const ui).cast(), 4) } == 0 {
        return Err(last_error("SetInformationJobObject(UI)"));
    }
    Ok(job)
}

/// Quote one argument the way `CommandLineToArgvW` splits it.
fn push_arg(cmd: &mut Vec<u16>, arg: &OsStr) {
    let arg: Vec<u16> = arg.encode_wide().collect();
    if !cmd.is_empty() {
        cmd.push(b' ' as u16);
    }
    let needs_quotes = arg.is_empty() || arg.iter().any(|&c| c == b' ' as u16 || c == b'\t' as u16 || c == b'"' as u16);
    if !needs_quotes {
        cmd.extend_from_slice(&arg);
        return;
    }
    cmd.push(b'"' as u16);
    let mut backslashes = 0usize;
    for &c in &arg {
        if c == b'\\' as u16 {
            backslashes += 1;
        } else {
            if c == b'"' as u16 {
                cmd.extend(std::iter::repeat_n(b'\\' as u16, backslashes + 1));
            }
            backslashes = 0;
        }
        cmd.push(c);
    }
    cmd.extend(std::iter::repeat_n(b'\\' as u16, backslashes));
    cmd.push(b'"' as u16);
}

/// Handles are made inheritable only while one child is being created, so
/// two spawns at once cannot hand each other's pipes to the wrong child.
static SPAWN_LOCK: Mutex<()> = Mutex::new(());

/// A child process started by [`spawn`].
pub struct SandboxedChild {
    process: Owned,
    /// Closing the job kills the child (`KILL_ON_JOB_CLOSE`).
    _job: Owned,
    pid: u32,
    status: Option<ExitStatus>,
}

// SAFETY: process and job handles may be used from any thread.
unsafe impl Send for SandboxedChild {}
unsafe impl Sync for SandboxedChild {}

impl SandboxedChild {
    pub fn id(&self) -> u32 {
        self.pid
    }

    /// The process handle (all access), valid while this value lives: for
    /// copying handles out of the child (`DuplicateHandle`).
    pub fn raw_handle(&self) -> RawHandle {
        self.process.0.cast()
    }

    fn poll(&mut self, millis: u32) -> io::Result<Option<ExitStatus>> {
        if let Some(s) = self.status {
            return Ok(Some(s));
        }
        match unsafe { WaitForSingleObject(self.process.0, millis) } {
            WAIT_OBJECT_0 => {
                let mut code = 0u32;
                if unsafe { GetExitCodeProcess(self.process.0, &mut code) } == 0 {
                    return Err(last_error("GetExitCodeProcess"));
                }
                let s = ExitStatus::from_raw(code);
                self.status = Some(s);
                Ok(Some(s))
            }
            WAIT_TIMEOUT => Ok(None),
            _ => Err(last_error("WaitForSingleObject")),
        }
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.poll(0)
    }

    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        self.poll(INFINITE)?.ok_or_else(|| io::Error::other("wait returned without an exit status"))
    }

    pub fn kill(&mut self) -> io::Result<()> {
        if self.try_wait()?.is_some() {
            return Ok(());
        }
        if unsafe { TerminateProcess(self.process.0, 1) } == 0 {
            return Err(last_error("TerminateProcess"));
        }
        Ok(())
    }
}

/// Start `exe args…` with the token for `level`, in a job object of its own,
/// passing only `inherit` (and a new stderr pipe, whose read end is
/// returned). The handles in `inherit` must not be inheritable already; they
/// are made so only for the moment the process is created.
pub fn spawn(exe: &Path, args: &[OsString], inherit: &[RawHandle], level: TokenLevel) -> io::Result<(SandboxedChild, File)> {
    let tokens = match level {
        TokenLevel::Unrestricted => None,
        _ => Some(build_tokens(level)?),
    };
    let job = create_job()?;
    let mut desktop = match level {
        TokenLevel::Unrestricted => None,
        _ => Some(alt_desktop()?.to_vec()),
    };

    let mut err_read = std::ptr::null_mut();
    let mut err_write = std::ptr::null_mut();
    if unsafe { CreatePipe(&mut err_read, &mut err_write, std::ptr::null_mut(), 0) } == 0 {
        return Err(last_error("CreatePipe(stderr)"));
    }
    let err_read = Owned(err_read);
    let err_write = Owned(err_write);

    let mut handles: Vec<Handle> = inherit.iter().map(|&h| h.cast()).collect();
    handles.push(err_write.0);

    let mut cmdline = Vec::new();
    push_arg(&mut cmdline, exe.as_os_str());
    for a in args {
        push_arg(&mut cmdline, a);
    }
    cmdline.push(0);
    let app = wide(exe.as_os_str());

    let apply_mitigations = level != TokenLevel::Unrestricted;
    let attr_count: u32 = if apply_mitigations { 2 } else { 1 };
    let mut attr_size = 0usize;
    unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), attr_count, 0, &mut attr_size) };
    let mut attr_buf = vec![0u64; attr_size.div_ceil(8)];
    let attrs: *mut c_void = attr_buf.as_mut_ptr().cast();
    if unsafe { InitializeProcThreadAttributeList(attrs, attr_count, 0, &mut attr_size) } == 0 {
        return Err(last_error("InitializeProcThreadAttributeList"));
    }
    struct AttrList(*mut c_void);
    impl Drop for AttrList {
        fn drop(&mut self) {
            unsafe { DeleteProcThreadAttributeList(self.0) };
        }
    }
    let _attr_guard = AttrList(attrs);
    if unsafe {
        UpdateProcThreadAttribute(
            attrs,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
            handles.as_ptr().cast(),
            handles.len() * std::mem::size_of::<Handle>(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(last_error("UpdateProcThreadAttribute(handle list)"));
    }
    // Keep `mitigation_policy` on the stack through `CreateProcessAsUserW`
    // because `UpdateProcThreadAttribute` stores a pointer to it.
    let mitigation_policy: u64 = CHILD_SPAWN_MITIGATION_POLICY;
    if apply_mitigations
        && unsafe {
            UpdateProcThreadAttribute(
                attrs,
                0,
                PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY,
                (&raw const mitigation_policy).cast(),
                std::mem::size_of::<u64>(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        } == 0
    {
        return Err(last_error("UpdateProcThreadAttribute(mitigation policy)"));
    }

    let mut si = StartupInfoExW {
        startup_info: StartupInfoW {
            cb: std::mem::size_of::<StartupInfoExW>() as u32,
            reserved: std::ptr::null_mut(),
            desktop: desktop.as_mut().map_or(std::ptr::null_mut(), |d| d.as_mut_ptr()),
            title: std::ptr::null_mut(),
            x: 0,
            y: 0,
            x_size: 0,
            y_size: 0,
            x_count_chars: 0,
            y_count_chars: 0,
            fill_attribute: 0,
            flags: STARTF_USESTDHANDLES,
            show_window: 0,
            cb_reserved2: 0,
            reserved2: std::ptr::null_mut(),
            std_input: std::ptr::null_mut(),
            std_output: err_write.0,
            std_error: err_write.0,
        },
        attribute_list: attrs,
    };
    let mut pi = ProcessInformation { process: std::ptr::null_mut(), thread: std::ptr::null_mut(), process_id: 0, thread_id: 0 };
    // No console at all: attaching a (hidden) console at start-up fails
    // under the `Lockdown` token with STATUS_DLL_INIT_FAILED (0xC0000142),
    // and stderr goes through a pipe anyway.
    let flags = CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT | DETACHED_PROCESS;

    let created = {
        let _guard = SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for &h in &handles {
            unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) };
        }
        let ok = unsafe {
            match &tokens {
                Some(t) => CreateProcessAsUserW(
                    t.primary.0,
                    app.as_ptr(),
                    cmdline.as_mut_ptr(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    1,
                    flags,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    &mut si.startup_info,
                    &mut pi,
                ),
                None => CreateProcessW(
                    app.as_ptr(),
                    cmdline.as_mut_ptr(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    1,
                    flags,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    &mut si.startup_info,
                    &mut pi,
                ),
            }
        };
        let err = if ok == 0 { Some(last_error("CreateProcessAsUserW")) } else { None };
        for &h in &handles {
            unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0) };
        }
        err
    };
    if let Some(e) = created {
        return Err(e);
    }
    let process = Owned(pi.process);
    let thread = Owned(pi.thread);
    let fail = |e: io::Error| {
        unsafe { TerminateProcess(process.0, 1) };
        e
    };

    if unsafe { AssignProcessToJobObject(job.0, process.0) } == 0 {
        return Err(fail(last_error("AssignProcessToJobObject")));
    }
    if let Some(t) = &tokens {
        // Only the main thread gets the start-up impersonation token. The
        // loader's worker threads, which map a program's imports in
        // parallel, run with the process token; at `Lockdown` that cannot
        // open any file, and the child dies with STATUS_DLL_NOT_FOUND
        // (0xC0000135) before `main`. Load on the main thread only.
        // Best effort: without it, a child with few imports still starts.
        let _ = single_loader_thread(process.0);
        let mut th = thread.0;
        if unsafe { SetThreadToken(&mut th, t.startup.0) } == 0 {
            return Err(fail(last_error("SetThreadToken")));
        }
    }
    if unsafe { ResumeThread(thread.0) } == u32::MAX {
        return Err(fail(last_error("ResumeThread")));
    }
    drop(thread);
    drop(err_write);
    let stderr = unsafe { File::from_raw_handle(err_read.0.cast()) };
    std::mem::forget(err_read);
    Ok((SandboxedChild { process, _job: job, pid: pi.process_id, status: None }, stderr))
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQueryInformationProcess(process: Handle, class: u32, info: *mut c_void, len: u32, ret: *mut u32) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn ReadProcessMemory(process: Handle, addr: *const c_void, buf: *mut c_void, len: usize, read: *mut usize) -> i32;
    fn WriteProcessMemory(process: Handle, addr: *mut c_void, buf: *const c_void, len: usize, written: *mut usize) -> i32;
}

/// Set `LoaderThreads` to 1 in a suspended child's process parameters, so
/// its loader maps every import on the main thread. x86-64 layout:
/// `PEB.ProcessParameters` at 0x20; in `RTL_USER_PROCESS_PARAMETERS`,
/// `MaximumLength` at 0 and `LoaderThreads` at 0x40C.
#[cfg(target_arch = "x86_64")]
fn single_loader_thread(process: Handle) -> io::Result<()> {
    const PROCESS_BASIC_INFORMATION: u32 = 0;
    const LOADER_THREADS: usize = 0x40C;
    // PROCESS_BASIC_INFORMATION: ExitStatus, PebBaseAddress, ...
    let mut pbi = [0usize; 6];
    let mut ret = 0u32;
    let status = unsafe {
        NtQueryInformationProcess(process, PROCESS_BASIC_INFORMATION, pbi.as_mut_ptr().cast(), std::mem::size_of_val(&pbi) as u32, &mut ret)
    };
    if status < 0 {
        return Err(io::Error::other(format!("NtQueryInformationProcess: {status:#x}")));
    }
    let read = |addr: usize, buf: &mut [u8]| -> io::Result<()> {
        let mut n = 0;
        if unsafe { ReadProcessMemory(process, addr as *const c_void, buf.as_mut_ptr().cast(), buf.len(), &mut n) } == 0 || n != buf.len() {
            return Err(last_error("ReadProcessMemory"));
        }
        Ok(())
    };
    let mut ptr = [0u8; 8];
    read(pbi[1] + 0x20, &mut ptr)?;
    let params = usize::from_ne_bytes(ptr);
    let mut max_len = [0u8; 4];
    read(params, &mut max_len)?;
    if (u32::from_ne_bytes(max_len) as usize) < LOADER_THREADS + 4 {
        return Err(io::Error::other("process parameters too old for LoaderThreads"));
    }
    let one = 1u32.to_ne_bytes();
    let mut n = 0;
    if unsafe { WriteProcessMemory(process, (params + LOADER_THREADS) as *mut c_void, one.as_ptr().cast(), 4, &mut n) } == 0 || n != 4 {
        return Err(last_error("WriteProcessMemory"));
    }
    Ok(())
}

#[cfg(not(target_arch = "x86_64"))]
fn single_loader_thread(_process: Handle) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    /// Run inside the sandbox by [`spawned_child_is_locked_down`]: do what a
    /// renderer does at start-up and print the outcome.
    #[test]
    #[ignore = "started by spawned_child_is_locked_down"]
    fn sandbox_child_probe() {
        let report = crate::lockdown(crate::SandboxPolicy::Renderer).expect("lockdown");
        println!("REPORT {}", report.summary());
        println!("REQUIRED {:?}", report.check_required(crate::SandboxPolicy::Renderer));
        println!("SELFTEST {:?}", crate::verify_renderer_locked_down());
    }

    /// The test binary started by [`spawn`] at the `Limited` level gets a
    /// restricted, low-integrity token, can drop the start-up impersonation,
    /// and cannot read the user's files, write files, start a process or
    /// map executable memory.
    #[test]
    fn spawned_child_is_locked_down() {
        let exe = std::env::current_exe().expect("current_exe");
        let args: Vec<OsString> =
            ["windows_spawn::tests::sandbox_child_probe", "--exact", "--ignored", "--nocapture", "--test-threads=1"].iter().map(Into::into).collect();
        let (mut child, mut out) = spawn(&exe, &args, &[], TokenLevel::Limited).expect("spawn");
        let mut bytes = Vec::new();
        out.read_to_end(&mut bytes).expect("read output");
        let text = String::from_utf8_lossy(&bytes);
        let status = child.wait().expect("wait");
        assert!(status.success(), "probe failed: {status:?}\n{text}");
        assert!(text.contains("restricted_token") && text.contains("low_integrity"), "token not restricted:\n{text}");
        assert!(text.contains("REQUIRED Ok(())"), "required layers missing:\n{text}");
        for breach in ["profile directory was listable", "LOCALAPPDATA% was listable", "a file could be created", "subprocess could be started", "PAGE_EXECUTE_READWRITE"] {
            assert!(!text.contains(breach), "sandbox breach ({breach}):\n{text}");
        }
    }

    /// The steps of starting Media Foundation's H.264 decoder, each with
    /// its HRESULT (what `sysdec_windows.rs` does in the media process).
    fn mf_steps() -> String {
        #[repr(C)]
        struct Guid(u32, u16, u16, [u8; 8]);
        #[link(name = "ole32")]
        unsafe extern "system" {
            fn CoInitializeEx(r: *mut c_void, c: u32) -> i32;
            fn CoCreateInstance(clsid: *const Guid, outer: *mut c_void, ctx: u32, iid: *const Guid, out: *mut *mut c_void) -> i32;
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn LoadLibraryW(name: *const u16) -> *mut c_void;
            fn GetProcAddress(m: *mut c_void, name: *const u8) -> *mut c_void;
            fn GetLastError() -> u32;
        }
        let mut out = String::new();
        let hr = unsafe { CoInitializeEx(std::ptr::null_mut(), 0) };
        out.push_str(&format!("CoInitializeEx={hr:#x} "));
        let name: Vec<u16> = "mfplat.dll\0".encode_utf16().collect();
        let m = unsafe { LoadLibraryW(name.as_ptr()) };
        if m.is_null() {
            return out + &format!("LoadLibrary(mfplat) failed {}", unsafe { GetLastError() });
        }
        let f = unsafe { GetProcAddress(m, b"MFStartup\0".as_ptr()) };
        let startup: unsafe extern "system" fn(u32, u32) -> i32 = unsafe { std::mem::transmute(f) };
        let hr = unsafe { startup(0x0002_0070, 1) };
        out.push_str(&format!("MFStartup={hr:#x} "));
        let clsid = Guid(0x62CE7E72, 0x4C71, 0x4D20, [0xB1, 0x5D, 0x45, 0x28, 0x31, 0xA8, 0x7D, 0x9D]);
        let iid = Guid(0xbf94c121, 0x5b05, 0x4e6f, [0x80, 0x00, 0xba, 0x59, 0x89, 0x61, 0x41, 0x4d]);
        let mut p = std::ptr::null_mut();
        let hr = unsafe { CoCreateInstance(&clsid, std::ptr::null_mut(), 1, &iid, &mut p) };
        out.push_str(&format!("CoCreateInstance(H264)={hr:#x} "));
        if hr < 0 {
            return out;
        }
        let f = unsafe { GetProcAddress(m, b"MFCreateMediaType\0".as_ptr()) };
        let create_type: unsafe extern "system" fn(*mut *mut c_void) -> i32 = unsafe { std::mem::transmute(f) };
        let mut t = std::ptr::null_mut();
        let hr = unsafe { create_type(&mut t) };
        out.push_str(&format!("MFCreateMediaType={hr:#x} "));
        // IMFAttributes::SetGUID is vtable slot 24; IMFTransform::SetInputType is 15.
        let vt = |obj: *mut c_void, i: usize| unsafe { *(*(obj as *const *const *const c_void)).add(i) };
        let set_guid: unsafe extern "system" fn(*mut c_void, *const Guid, *const Guid) -> i32 = unsafe { std::mem::transmute(vt(t, 24)) };
        let major = Guid(0x48eba18e, 0xf8c9, 0x4687, [0xbf, 0x11, 0x0a, 0x74, 0xc9, 0xf9, 0x6a, 0x8f]);
        let video = Guid(0x73646976, 0, 0x10, [0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]);
        let subtype = Guid(0xf7e34c9a, 0x42e8, 0x4714, [0xb7, 0x4b, 0xcb, 0x29, 0xd7, 0x2c, 0x35, 0xe5]);
        let h264 = Guid(0x34363248, 0, 0x10, [0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]);
        let a = unsafe { set_guid(t, &major, &video) };
        let b = unsafe { set_guid(t, &subtype, &h264) };
        out.push_str(&format!("SetGUID={a:#x}/{b:#x} "));
        let set_input: unsafe extern "system" fn(*mut c_void, u32, *mut c_void, u32) -> i32 = unsafe { std::mem::transmute(vt(p, 15)) };
        let hr = unsafe { set_input(p, 0, t, 0) };
        out.push_str(&format!("SetInputType={hr:#x}"));
        out
    }

    #[test]
    #[ignore = "started by media_foundation_works_in_the_sandbox"]
    fn sandbox_mf_probe() {
        // libtest runs this on a thread of its own, which (unlike the main
        // thread) has no start-up impersonation token: the case the media
        // process relies on (see `media_process.rs`).
        println!("BEFORE {}", mf_steps());
        let r = crate::lockdown(crate::SandboxPolicy::GpuMedia);
        println!("LOCKDOWN {:?}", r.map(|r| r.summary()));
        println!("AFTER {}", std::thread::spawn(mf_steps).join().unwrap());
    }

    /// Media Foundation's H.264 decoder can be made and given its input
    /// type in a sandboxed child, before and after `lockdown()`.
    #[test]
    fn media_foundation_works_in_the_sandbox() {
        let exe = std::env::current_exe().expect("current_exe");
        let run = |level| {
            let args: Vec<OsString> =
                ["windows_spawn::tests::sandbox_mf_probe", "--exact", "--ignored", "--nocapture"].iter().map(Into::into).collect();
            let (mut child, mut out) = spawn(&exe, &args, &[], level).expect("spawn");
            let mut bytes = Vec::new();
            out.read_to_end(&mut bytes).expect("read");
            let _ = child.wait();
            String::from_utf8_lossy(&bytes).into_owned()
        };
        let plain = run(TokenLevel::Unrestricted);
        if !plain.contains("BEFORE") || !plain.lines().any(|l| l.starts_with("BEFORE") && l.ends_with("SetInputType=0x0")) {
            eprintln!("no usable Media Foundation H.264 decoder on this machine; skipped:\n{plain}");
            return;
        }
        let text = run(TokenLevel::Limited);
        for step in ["BEFORE", "AFTER"] {
            assert!(
                text.lines().any(|l| l.starts_with(step) && l.ends_with("SetInputType=0x0")),
                "Media Foundation failed {step} lockdown in the sandbox:\n{text}"
            );
        }
    }

    /// At the `Lockdown` level (on the sandbox's own desktop) the child
    /// starts, and every probe is refused, sockets too.
    #[test]
    fn lockdown_level_starts_and_blocks_sockets() {
        let exe = std::env::current_exe().expect("current_exe");
        let args: Vec<OsString> =
            ["windows_spawn::tests::sandbox_child_probe", "--exact", "--ignored", "--nocapture", "--test-threads=1"].iter().map(Into::into).collect();
        let (mut child, mut out) = spawn(&exe, &args, &[], TokenLevel::Lockdown).expect("spawn");
        let mut bytes = Vec::new();
        out.read_to_end(&mut bytes).expect("read output");
        let text = String::from_utf8_lossy(&bytes);
        let status = child.wait().expect("wait");
        assert!(status.success(), "probe failed: {status:?}\n{text}");
        assert!(text.contains("REQUIRED Ok(())"), "required layers missing:\n{text}");
        assert!(text.contains("SELFTEST Ok(())"), "self-test found a hole:\n{text}");
    }

    /// Any program starts at the `Lockdown` level. Attaching a console
    /// made every one fail with STATUS_DLL_INIT_FAILED (0xC0000142) before
    /// the children were started with `DETACHED_PROCESS`.
    #[test]
    fn a_system_program_starts_at_the_lockdown_level() {
        let cmd = std::path::PathBuf::from(std::env::var_os("SystemRoot").expect("SystemRoot")).join("System32").join("cmd.exe");
        let args: Vec<OsString> = ["/c", "exit", "7"].iter().map(Into::into).collect();
        let (mut child, mut out) = spawn(&cmd, &args, &[], TokenLevel::Lockdown).expect("spawn");
        let mut bytes = Vec::new();
        let _ = out.read_to_end(&mut bytes);
        let status = child.wait().expect("wait");
        assert_eq!(status.code(), Some(7), "cmd.exe at Lockdown: {status:?} {}", String::from_utf8_lossy(&bytes));
    }

    #[test]
    fn arguments_are_quoted_for_command_line_to_argv() {
        let mut cmd = Vec::new();
        for a in ["C:\\Program Files\\x.exe", "plain", "", "a \"q\"", "end\\"] {
            push_arg(&mut cmd, OsStr::new(a));
        }
        assert_eq!(String::from_utf16(&cmd).unwrap(), r#""C:\Program Files\x.exe" plain "" "a \"q\"" end\"#);
    }

    #[test]
    #[ignore = "started by spawn_mitigations_are_active_before_lockdown"]
    fn sandbox_spawn_mitigations_probe() {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetProcessMitigationPolicy(process: Handle, policy: u32, buf: *mut c_void, len: usize) -> i32;
        }
        const PROCESS_ASLR_POLICY: u32 = 1;
        const PROCESS_STRICT_HANDLE_CHECK_POLICY: u32 = 3;
        const PROCESS_EXTENSION_POINT_DISABLE_POLICY: u32 = 6;
        const PROCESS_FONT_DISABLE_POLICY: u32 = 9;
        const PROCESS_IMAGE_LOAD_POLICY: u32 = 10;

        let query = |policy: u32| -> u32 {
            let mut val = 0u32;
            let ok = unsafe { GetProcessMitigationPolicy(GetCurrentProcess(), policy, (&raw mut val).cast(), 4) };
            if ok != 0 { val } else { 0 }
        };
        println!(
            "PRE_LOCKDOWN aslr={:#x} strict_handle={:#x} ext_point={:#x} font={:#x} image_load={:#x}",
            query(PROCESS_ASLR_POLICY),
            query(PROCESS_STRICT_HANDLE_CHECK_POLICY),
            query(PROCESS_EXTENSION_POINT_DISABLE_POLICY),
            query(PROCESS_FONT_DISABLE_POLICY),
            query(PROCESS_IMAGE_LOAD_POLICY),
        );
    }

    /// Creation-time process mitigations (`PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY`)
    /// must already be enforced BEFORE `lockdown()` is called in the child.
    #[test]
    fn spawn_mitigations_are_active_before_lockdown() {
        let exe = std::env::current_exe().expect("current_exe");
        let args: Vec<OsString> =
            ["windows_spawn::tests::sandbox_spawn_mitigations_probe", "--exact", "--ignored", "--nocapture", "--test-threads=1"]
                .iter()
                .map(Into::into)
                .collect();
        let (mut child, mut out) = spawn(&exe, &args, &[], TokenLevel::Lockdown).expect("spawn");
        let mut bytes = Vec::new();
        out.read_to_end(&mut bytes).expect("read output");
        let text = String::from_utf8_lossy(&bytes);
        let status = child.wait().expect("wait");
        assert!(status.success(), "spawn mitigations probe failed: {status:?}\n{text}");
        let line = text.lines().find(|l| l.contains("PRE_LOCKDOWN ")).unwrap_or_else(|| panic!("missing PRE_LOCKDOWN line:\n{text}"));
        assert!(line.contains("aslr=0x5"), "ASLR mitigations not active at spawn: {line}");
        assert!(line.contains("strict_handle=0x3"), "strict handle checks not active at spawn: {line}");
        assert!(line.contains("ext_point=0x1"), "extension point disable not active at spawn: {line}");
        assert!(line.contains("font=0x1"), "font disable not active at spawn: {line}");
        assert!(line.contains("image_load=0x3"), "image load restrictions not active at spawn: {line}");
    }

    /// Under `SLOP_STRICT_SECURITY=1` or `SLOP_NO_JIT=1`, the renderer enforces
    /// strict ACG (`acg_strict`, no `AllowThreadOptOut`) and refuses thread
    /// dynamic-code opt-out + `VirtualProtect(PAGE_EXECUTE_READ)`.
    #[test]
    fn strict_security_enforces_strict_acg_without_optout() {
        let exe = std::env::current_exe().expect("current_exe");
        let args: Vec<OsString> =
            ["windows_spawn::tests::sandbox_child_probe", "--exact", "--ignored", "--nocapture", "--test-threads=1"]
                .iter()
                .map(Into::into)
                .collect();
        static ENV_LOCK: Mutex<()> = Mutex::new(());
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_strict = std::env::var_os("SLOP_STRICT_SECURITY");
        let prev_nojit = std::env::var_os("SLOP_NO_JIT");
        for env_key in ["SLOP_STRICT_SECURITY", "SLOP_NO_JIT"] {
            // SAFETY: serialized by `ENV_LOCK` for this test.
            unsafe {
                std::env::remove_var("SLOP_STRICT_SECURITY");
                std::env::remove_var("SLOP_NO_JIT");
                std::env::set_var(env_key, "1");
            }
            let spawned = spawn(&exe, &args, &[], TokenLevel::Lockdown);
            unsafe {
                match &prev_strict {
                    Some(v) => std::env::set_var("SLOP_STRICT_SECURITY", v),
                    None => std::env::remove_var("SLOP_STRICT_SECURITY"),
                }
                match &prev_nojit {
                    Some(v) => std::env::set_var("SLOP_NO_JIT", v),
                    None => std::env::remove_var("SLOP_NO_JIT"),
                }
            }
            let (mut child, mut out) = spawned.expect("spawn");
            let mut bytes = Vec::new();
            out.read_to_end(&mut bytes).expect("read output");
            let text = String::from_utf8_lossy(&bytes);
            let status = child.wait().expect("wait");
            assert!(status.success(), "strict ACG probe ({env_key}=1) failed: {status:?}\n{text}");
            assert!(text.contains("acg_strict"), "expected acg_strict in report for {env_key}=1:\n{text}");
            assert!(!text.contains("acg_jit_optout"), "must not allow JIT opt-out for {env_key}=1:\n{text}");
            assert!(text.contains("SELFTEST Ok(())"), "strict ACG self-test found a breach for {env_key}=1:\n{text}");
        }
    }

    #[test]
    #[ignore = "started by media_foundation_lockdown_direct_class_factory_verification"]
    fn sandbox_mf_lockdown_probe() {
        #[repr(C)]
        struct Guid(u32, u16, u16, [u8; 8]);
        #[link(name = "ole32")]
        unsafe extern "system" {
            fn CoInitializeEx(r: *mut c_void, c: u32) -> i32;
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn LoadLibraryW(name: *const u16) -> *mut c_void;
            fn GetProcAddress(m: *mut c_void, name: *const u8) -> *mut c_void;
            fn GetLastError() -> u32;
        }
        // 1. Cold check on worker thread (Lockdown primary token, no impersonation):
        println!("COLD_WORKER {}", std::thread::spawn(mf_steps).join().unwrap());

        // Attach the startup impersonation token to this test thread (simulating
        // `slopbrowse --media-process` running on the real OS main thread before
        // `lockdown()` calls `RevertToSelf()`).
        if let Ok(tok_str) = std::env::var("SLOP_TEST_STARTUP_TOKEN")
            && let Ok(raw) = tok_str.parse::<usize>()
        {
            let h = raw as Handle;
            let ok = unsafe { SetThreadToken(std::ptr::null_mut(), h) };
            unsafe { CloseHandle(h) };
            println!("ATTACH_STARTUP ok={ok} impersonating={}", crate::windows::thread_is_impersonating());
        }

        // 2. Main-thread COM warmup (holding startup impersonation token) BEFORE RevertToSelf:
        println!("WARM_COM_MAIN {}", mf_steps());

        // 3. Direct DllGetClassObject warmup on impersonating thread BEFORE RevertToSelf,
        //    then RevertToSelf via lockdown(GpuMedia), then SetInputType + 2nd CreateInstance AFTER:
        let _ = unsafe { CoInitializeEx(std::ptr::null_mut(), 0) };
        let mfplat_name: Vec<u16> = "C:\\Windows\\System32\\mfplat.dll\0".encode_utf16().collect();
        let mfplat = unsafe { LoadLibraryW(mfplat_name.as_ptr()) };
        let mfplat_err = if mfplat.is_null() { unsafe { GetLastError() } } else { 0 };
        let dec_name: Vec<u16> = "C:\\Windows\\System32\\msmpeg2vdec.dll\0".encode_utf16().collect();
        let dec_dll = unsafe { LoadLibraryW(dec_name.as_ptr()) };
        let dec_err = if dec_dll.is_null() { unsafe { GetLastError() } } else { 0 };
        if mfplat.is_null() || dec_dll.is_null() {
            println!("WARM_DIRECT mfplat_err={mfplat_err} dec_err={dec_err}");
            return;
        }
        let startup: unsafe extern "system" fn(u32, u32) -> i32 =
            unsafe { std::mem::transmute(GetProcAddress(mfplat, b"MFStartup\0".as_ptr())) };
        let hr_start = unsafe { startup(0x0002_0070, 1) };
        let get_cls: unsafe extern "system" fn(*const Guid, *const Guid, *mut *mut c_void) -> i32 =
            unsafe { std::mem::transmute(GetProcAddress(dec_dll, b"DllGetClassObject\0".as_ptr())) };
        let clsid = Guid(0x62CE7E72, 0x4C71, 0x4D20, [0xB1, 0x5D, 0x45, 0x28, 0x31, 0xA8, 0x7D, 0x9D]);
        let iid_cf = Guid(0x00000001, 0x0000, 0x0000, [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46]);
        let iid_mft = Guid(0xbf94c121, 0x5b05, 0x4e6f, [0x80, 0x00, 0xba, 0x59, 0x89, 0x61, 0x41, 0x4d]);
        let mut cf = std::ptr::null_mut();
        let hr_cf = unsafe { get_cls(&clsid, &iid_cf, &mut cf) };
        let mut mft = std::ptr::null_mut();
        let hr_inst = if hr_cf >= 0 && !cf.is_null() {
            let vt = |obj: *mut c_void, i: usize| unsafe { *(*(obj as *const *const *const c_void)).add(i) };
            let create: unsafe extern "system" fn(*mut c_void, *mut c_void, *const Guid, *mut *mut c_void) -> i32 =
                unsafe { std::mem::transmute(vt(cf, 3)) };
            unsafe { create(cf, std::ptr::null_mut(), &iid_mft, &mut mft) }
        } else {
            hr_cf
        };
        let lock = crate::lockdown(crate::SandboxPolicy::GpuMedia);
        println!(
            "WARM_DIRECT_PRE MFStartup={hr_start:#x} DllGetClassObject={hr_cf:#x} CreateInstance={hr_inst:#x} lockdown={:?}",
            lock.map(|r| r.summary())
        );
        if hr_inst >= 0 && !mft.is_null() {
            let create_type: unsafe extern "system" fn(*mut *mut c_void) -> i32 =
                unsafe { std::mem::transmute(GetProcAddress(mfplat, b"MFCreateMediaType\0".as_ptr())) };
            let mut t = std::ptr::null_mut();
            let hr_mt = unsafe { create_type(&mut t) };
            let vt = |obj: *mut c_void, i: usize| unsafe { *(*(obj as *const *const *const c_void)).add(i) };
            let set_guid: unsafe extern "system" fn(*mut c_void, *const Guid, *const Guid) -> i32 =
                unsafe { std::mem::transmute(vt(t, 24)) };
            let major = Guid(0x48eba18e, 0xf8c9, 0x4687, [0xbf, 0x11, 0x0a, 0x74, 0xc9, 0xf9, 0x6a, 0x8f]);
            let video = Guid(0x73646976, 0, 0x10, [0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]);
            let subtype = Guid(0xf7e34c9a, 0x42e8, 0x4714, [0xb7, 0x4b, 0xcb, 0x29, 0xd7, 0x2c, 0x35, 0xe5]);
            let h264 = Guid(0x34363248, 0, 0x10, [0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]);
            let a = unsafe { set_guid(t, &major, &video) };
            let b = unsafe { set_guid(t, &subtype, &h264) };
            let set_input: unsafe extern "system" fn(*mut c_void, u32, *mut c_void, u32) -> i32 =
                unsafe { std::mem::transmute(vt(mft, 15)) };
            let hr_in = unsafe { set_input(mft, 0, t, 0) };
            // Also try creating a SECOND MFT instance AFTER RevertToSelf via the cached IClassFactory!
            let create: unsafe extern "system" fn(*mut c_void, *mut c_void, *const Guid, *mut *mut c_void) -> i32 =
                unsafe { std::mem::transmute(vt(cf, 3)) };
            let mut mft2 = std::ptr::null_mut();
            let hr_inst2 = unsafe { create(cf, std::ptr::null_mut(), &iid_mft, &mut mft2) };
            let hr_in2 = if hr_inst2 >= 0 && !mft2.is_null() {
                let set_in2: unsafe extern "system" fn(*mut c_void, u32, *mut c_void, u32) -> i32 =
                    unsafe { std::mem::transmute(vt(mft2, 15)) };
                unsafe { set_in2(mft2, 0, t, 0) }
            } else {
                hr_inst2
            };
            println!(
                "WARM_DIRECT_POST MFCreateMediaType={hr_mt:#x} SetGUID={a:#x}/{b:#x} SetInputType={hr_in:#x} SecondCreate={hr_inst2:#x} SecondSetInput={hr_in2:#x}"
            );
        }
    }

    /// Empirical verification of Media Foundation H.264 decoder behavior under
    /// `TokenLevel::Lockdown`:
    /// - Cold `LoadLibraryW("mfplat.dll")` under the `Lockdown` null-SID token
    ///   fails with `ERROR_MOD_NOT_FOUND` (126) / `ERROR_ACCESS_DENIED` (5).
    /// - `CoCreateInstance` while holding the start-up impersonation token
    ///   fails with `E_ACCESSDENIED` (`0x80070005`), which is why `sysdec_windows.rs`
    ///   currently uses `TokenLevel::Limited`.
    /// - Bypassing COM activation by warming up `mfplat.dll` + `msmpeg2vdec.dll`
    ///   via `LoadLibraryW` + `DllGetClassObject` BEFORE `RevertToSelf()` works
    ///   completely under `TokenLevel::Lockdown` + `acg_strict`, including
    ///   `SetInputType` AND creating additional decoder instances from the
    ///   cached `IClassFactory` AFTER `RevertToSelf()`.
    #[test]
    fn media_foundation_lockdown_direct_class_factory_verification() {
        let exe = std::env::current_exe().expect("current_exe");
        let args: Vec<OsString> =
            ["windows_spawn::tests::sandbox_mf_lockdown_probe", "--exact", "--ignored", "--nocapture", "--test-threads=1"]
                .iter()
                .map(Into::into)
                .collect();
        let tokens = build_tokens(TokenLevel::Lockdown).expect("build_tokens");
        let inherit = [tokens.startup.0.cast()];
        static ENV_LOCK: Mutex<()> = Mutex::new(());
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: serialized by `ENV_LOCK` for this test.
        unsafe { std::env::set_var("SLOP_TEST_STARTUP_TOKEN", (tokens.startup.0 as usize).to_string()) };
        let spawned = spawn(&exe, &args, &inherit, TokenLevel::Lockdown);
        unsafe { std::env::remove_var("SLOP_TEST_STARTUP_TOKEN") };
        let (mut child, mut out) = spawned.expect("spawn");
        drop(tokens);
        let mut bytes = Vec::new();
        out.read_to_end(&mut bytes).expect("read");
        let status = child.wait().expect("wait");
        let text = String::from_utf8_lossy(&bytes);
        assert!(status.success(), "mf lockdown probe crashed: {status:?}\n{text}");
        // Only assert MF HRESULTs if `msmpeg2vdec.dll` is installed on this host.
        if text.contains("WARM_DIRECT_PRE ") {
            assert!(text.contains("CoCreateInstance(H264)=0x80070005"), "expected E_ACCESSDENIED from COM while impersonating:\n{text}");
            assert!(text.contains("acg_strict"), "expected GpuMedia to enforce acg_strict:\n{text}");
            assert!(text.contains("startup_token_dropped"), "expected RevertToSelf to drop startup token:\n{text}");
            assert!(
                text.contains("SetInputType=0x0 SecondCreate=0x0 SecondSetInput=0x0"),
                "expected direct DllGetClassObject MFT to work post-RevertToSelf at Lockdown:\n{text}"
            );
        }
    }
}
