//! Shared-memory pixel buffers (`ShmRegion`) for zero-copy framebuffer
//! transfer between renderer and browser processes.
//!
//! - On **Linux**, backed by an anonymous `memfd_create` file descriptor sealed
//!   with `F_SEAL_SHRINK` so a peer cannot shrink the buffer and trigger
//!   `SIGBUS`, and transferred over Unix domain sockets via `SCM_RIGHTS`
//!   without ever touching the filesystem.
//! - On **Windows**, backed by a nameless pagefile section (`CreateFileMappingW` /
//!   `MapViewOfFile`).

use std::io;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

/// Maximum single shared-memory allocation (128 MiB — plenty for 8K RGBA).
pub const MAX_SHM_BYTES: usize = 128 * 1024 * 1024;

/// A handle that identifies a shared-memory region across process boundaries.
#[cfg(unix)]
pub type ShmHandle = OwnedFd;

#[cfg(windows)]
pub type ShmHandle = String;

/// A contiguous shared memory mapping (read/write when locally created,
/// read-only when mapped from an untrusted peer process).
pub struct ShmRegion {
    ptr: *mut u8,
    len: usize,
    readonly: bool,
    #[cfg(unix)]
    fd: OwnedFd,
    #[cfg(windows)]
    handle: *mut std::ffi::c_void,
    #[cfg(windows)]
    name: String,
}

// SAFETY: The mapped memory region is backed by OS shared memory owned by this
// `ShmRegion` until `Drop` unmaps it; Rust borrowing rules (`&self` / `&mut self`)
// mediate local access, and cross-process reads should use `read_into` / `copy_bytes`.
unsafe impl Send for ShmRegion {}
unsafe impl Sync for ShmRegion {}

impl ShmRegion {
    /// Allocate a new zero-initialized shared memory region of `len` bytes.
    pub fn create(len: usize) -> io::Result<Self> {
        if len == 0 || len > MAX_SHM_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid shared memory size {len} (max {MAX_SHM_BYTES})"),
            ));
        }
        #[cfg(target_os = "linux")]
        {
            linux::create(len)
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            unix_fallback::create(len)
        }
        #[cfg(windows)]
        {
            win::create(len)
        }
    }

    /// Map an existing shared memory region received from a peer process.
    ///
    /// On Linux, rejects any file descriptor that does not have `F_SEAL_SHRINK`
    /// set so a compromised peer cannot `ftruncate(fd, 0)` and crash the
    /// browser with `SIGBUS`. Maps the peer region read-only (`PROT_READ`).
    #[cfg(unix)]
    pub fn from_fd(fd: OwnedFd, expected_len: usize) -> io::Result<Self> {
        if expected_len == 0 || expected_len > MAX_SHM_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid shared memory size {expected_len}"),
            ));
        }
        unix_common::map_existing(fd, expected_len, true, true)
    }

    /// Map an existing shared memory region by name on Windows.
    ///
    /// WARNING: Must NEVER be called with an untrusted name from a renderer
    /// process; use [`Self::open_from_process`] / [`Self::open_from_process_readonly`]
    /// instead.
    #[cfg(windows)]
    pub fn open_named(name: &str, expected_len: usize) -> io::Result<Self> {
        if expected_len == 0 || expected_len > MAX_SHM_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid shared memory size {expected_len}"),
            ));
        }
        if let Some(rest) = name.strip_prefix(win::HANDLE_PREFIX) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("section handle {rest} needs open_from_process")));
        }
        win::open(name, expected_len)
    }

    /// Map a nameless section created by another process (a sandboxed
    /// renderer cannot create named objects), given its `name()` there
    /// (`handle:<value>`) and a handle to that process with
    /// `PROCESS_DUP_HANDLE`. The handle is duplicated and mapped **read-only**
    /// (`FILE_MAP_READ`).
    ///
    /// Refuses any `name` that is not a valid `handle:<nonzero-usize>` so a
    /// compromised renderer can never cause the browser to open an arbitrary
    /// named section in the user's Windows session.
    #[cfg(windows)]
    pub fn open_from_process(process: std::os::windows::io::RawHandle, name: &str, expected_len: usize) -> io::Result<Self> {
        if expected_len == 0 || expected_len > MAX_SHM_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("invalid shared memory size {expected_len}")));
        }
        let Some(value) = name
            .strip_prefix(win::HANDLE_PREFIX)
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&v| v != 0)
        else {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "refused non-handle shared memory name in open_from_process",
            ));
        };
        if process.is_null() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "null source process handle"));
        }
        win::open_duplicated_readonly(process.cast(), value, expected_len)
    }

    /// Explicit read-only alias for [`Self::open_from_process`].
    #[cfg(windows)]
    pub fn open_from_process_readonly(process: std::os::windows::io::RawHandle, name: &str, expected_len: usize) -> io::Result<Self> {
        Self::open_from_process(process, name, expected_len)
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn is_readonly(&self) -> bool {
        self.readonly
    }

    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: `ptr` is valid for `len` bytes for the lifetime of `self`.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        assert!(!self.readonly, "cannot borrow read-only ShmRegion mutably");
        // SAFETY: `ptr` is valid for `len` bytes for the lifetime of `self`,
        // mapped writable, and `&mut self` guarantees exclusive local access.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }

    /// Safely copy `dst.len()` bytes starting at `offset` out of shared memory
    /// using relaxed atomic loads instead of constructing a Rust `&[u8]` slice.
    ///
    /// This avoids Rust aliasing / data-race UB when a peer process still holds
    /// a writable mapping of the same backing section.
    ///
    /// Panics if `offset + dst.len() > self.len()`.
    pub fn read_range_into(&self, offset: usize, dst: &mut [u8]) {
        let end = offset.checked_add(dst.len()).expect("ShmRegion::read_range_into offset overflow");
        assert!(
            end <= self.len,
            "ShmRegion::read_range_into out of bounds: {offset}..{end} exceeds {}",
            self.len
        );
        if dst.is_empty() {
            return;
        }
        // SAFETY: `offset..end` is within the valid mapped range `[ptr, ptr + len)`.
        // Using `AtomicUsize` (when pointer-aligned) and `AtomicU8` with `Ordering::Relaxed`
        // performs race-free loads from memory concurrently writable by another process
        // without creating a shared `&[u8]` reference.
        unsafe {
            let mut src = self.ptr.add(offset) as *const u8;
            let mut out = dst.as_mut_ptr();
            let mut rem = dst.len();

            let word_align = std::mem::align_of::<AtomicUsize>();
            let word_size = std::mem::size_of::<AtomicUsize>();

            while rem > 0 && !(src as usize).is_multiple_of(word_align) {
                *out = (*src.cast::<AtomicU8>()).load(Ordering::Relaxed);
                src = src.add(1);
                out = out.add(1);
                rem -= 1;
            }

            while rem >= word_size {
                let word = (*src.cast::<AtomicUsize>()).load(Ordering::Relaxed);
                let bytes = word.to_ne_bytes();
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), out, word_size);
                src = src.add(word_size);
                out = out.add(word_size);
                rem -= word_size;
            }

            while rem > 0 {
                *out = (*src.cast::<AtomicU8>()).load(Ordering::Relaxed);
                src = src.add(1);
                out = out.add(1);
                rem -= 1;
            }
        }
    }

    /// Safely copy `dst.len()` bytes starting at byte 0 out of shared memory
    /// without creating a Rust `&[u8]` slice over concurrently-writable memory.
    ///
    /// Panics if `dst.len() > self.len()`.
    pub fn read_into(&self, dst: &mut [u8]) {
        self.read_range_into(0, dst);
    }

    /// Safely copy up to `len` bytes (clamped to `self.len()`) into a fresh `Vec<u8>`.
    pub fn copy_bytes(&self, len: usize) -> Vec<u8> {
        let n = len.min(self.len);
        let mut out = vec![0u8; n];
        self.read_into(&mut out);
        out
    }

    /// Safely copy the entire shared-memory region into a fresh `Vec<u8>`.
    pub fn copy_to_vec(&self) -> Vec<u8> {
        self.copy_bytes(self.len)
    }

    #[cfg(unix)]
    pub fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    #[cfg(windows)]
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl Drop for ShmRegion {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            // SAFETY: `ptr` was returned by `mmap` with length `self.len`.
            unsafe {
                unix_common::munmap(self.ptr.cast(), self.len);
            }
        }
        #[cfg(windows)]
        {
            unsafe {
                win::UnmapViewOfFile(self.ptr.cast());
                win::CloseHandle(self.handle);
            }
        }
    }
}

#[cfg(unix)]
mod unix_common {
    use super::*;
    use std::ffi::{c_int, c_void};

    pub const PROT_READ: c_int = 1;
    pub const PROT_WRITE: c_int = 2;
    pub const MAP_SHARED: c_int = 1;
    pub const SEEK_END: c_int = 2;

    unsafe extern "C" {
        pub fn ftruncate(fd: c_int, length: i64) -> c_int;
        pub fn lseek(fd: c_int, offset: i64, whence: c_int) -> i64;
        pub fn mmap(addr: *mut c_void, length: usize, prot: c_int, flags: c_int, fd: c_int, offset: i64) -> *mut c_void;
        pub fn munmap(addr: *mut c_void, length: usize) -> c_int;
        #[cfg(target_os = "linux")]
        fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    }

    pub fn map_existing(fd: OwnedFd, expected_len: usize, require_sealed: bool, readonly: bool) -> io::Result<ShmRegion> {
        let raw = fd.as_raw_fd();
        // Check F_SEAL_SHRINK BEFORE checking length so an untrusted peer cannot
        // shrink the fd between our length check and mmap (no TOCTOU / SIGBUS).
        #[cfg(target_os = "linux")]
        if require_sealed {
            const F_GET_SEALS: c_int = 1034;
            const F_SEAL_SHRINK: c_int = 0x0002;
            let seals = unsafe { fcntl(raw, F_GET_SEALS) };
            if seals < 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("shared memory fd rejected: F_GET_SEALS failed ({})", io::Error::last_os_error()),
                ));
            }
            if (seals & F_SEAL_SHRINK) == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("shared memory fd rejected: missing F_SEAL_SHRINK seal (seals={seals:#x})"),
                ));
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = require_sealed;

        // Verify the backing object is at least `expected_len` bytes before
        // mapping so an untrusted peer cannot cause SIGBUS via a tiny fd.
        let actual_len = unsafe { lseek(raw, 0, SEEK_END) };
        if actual_len < 0 {
            return Err(io::Error::last_os_error());
        }
        if (actual_len as u64) < (expected_len as u64) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("shared memory fd too small: {actual_len} < {expected_len}"),
            ));
        }
        let prot = if readonly { PROT_READ } else { PROT_READ | PROT_WRITE };
        let ptr = unsafe { mmap(std::ptr::null_mut(), expected_len, prot, MAP_SHARED, raw, 0) };
        if ptr == (!0usize as *mut c_void) {
            return Err(io::Error::last_os_error());
        }
        Ok(ShmRegion { ptr: ptr.cast(), len: expected_len, readonly, fd })
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::ffi::{c_char, c_int, c_uint};

    const MFD_CLOEXEC: c_uint = 0x0001;
    const MFD_ALLOW_SEALING: c_uint = 0x0002;
    const F_ADD_SEALS: c_int = 1033;
    const F_SEAL_SHRINK: c_int = 0x0002;
    const F_SEAL_GROW: c_int = 0x0004;

    unsafe extern "C" {
        fn memfd_create(name: *const c_char, flags: c_uint) -> c_int;
        fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    }

    pub fn create(len: usize) -> io::Result<ShmRegion> {
        let name = c"slop-fb";
        let raw = unsafe { memfd_create(name.as_ptr(), MFD_CLOEXEC | MFD_ALLOW_SEALING) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a fresh owned file descriptor returned by `memfd_create`.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        if unsafe { unix_common::ftruncate(fd.as_raw_fd(), len as i64) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // Best-effort seal against shrink/grow so peers cannot resize the mapping.
        unsafe {
            let _ = fcntl(fd.as_raw_fd(), F_ADD_SEALS, F_SEAL_SHRINK | F_SEAL_GROW);
        }
        unix_common::map_existing(fd, len, false, false)
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
mod unix_fallback {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    pub fn create(len: usize) -> io::Result<ShmRegion> {
        use std::os::unix::fs::OpenOptionsExt;
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("slop-shm-{}-{id}", std::process::id()));
        let file = std::fs::OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(&path)?;
        let _ = std::fs::remove_file(&path);
        let fd: OwnedFd = file.into();
        if unsafe { unix_common::ftruncate(fd.as_raw_fd(), len as i64) } != 0 {
            return Err(io::Error::last_os_error());
        }
        unix_common::map_existing(fd, len, false, false)
    }
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::ffi::c_void;
    const INVALID_HANDLE_VALUE: *mut c_void = -1isize as *mut c_void;
    const PAGE_READWRITE: u32 = 0x04;
    const FILE_MAP_READ: u32 = 0x0004;
    const FILE_MAP_ALL_ACCESS: u32 = 0x000F_001F;

    unsafe extern "system" {
        fn CreateFileMappingW(
            hfile: *mut c_void,
            attrs: *mut c_void,
            protect: u32,
            max_high: u32,
            max_low: u32,
            name: *const u16,
        ) -> *mut c_void;
        fn OpenFileMappingW(access: u32, inherit: i32, name: *const u16) -> *mut c_void;
        fn MapViewOfFile(handle: *mut c_void, access: u32, off_high: u32, off_low: u32, bytes: usize) -> *mut c_void;
        pub fn UnmapViewOfFile(base: *const c_void) -> i32;
        pub fn CloseHandle(handle: *mut c_void) -> i32;
        fn DuplicateHandle(
            source_process: *mut c_void,
            source: *mut c_void,
            target_process: *mut c_void,
            target: *mut *mut c_void,
            access: u32,
            inherit: i32,
            options: u32,
        ) -> i32;
        pub fn GetCurrentProcess() -> *mut c_void;
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// How a nameless section is named in `ShmRegion::name`.
    pub const HANDLE_PREFIX: &str = "handle:";

    /// A nameless pagefile section: no object namespace is needed, so a
    /// renderer with the `Lockdown` token can create it. The browser copies
    /// the handle out of the renderer (`ShmRegion::open_from_process`).
    pub fn create(len: usize) -> io::Result<ShmRegion> {
        let max_high = ((len as u64) >> 32) as u32;
        let max_low = (len as u64) as u32;
        let handle = unsafe { CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null_mut(), PAGE_READWRITE, max_high, max_low, std::ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let ptr = unsafe { MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, len) };
        if ptr.is_null() {
            let err = io::Error::last_os_error();
            unsafe { CloseHandle(handle) };
            return Err(err);
        }
        Ok(ShmRegion { ptr: ptr.cast(), len, readonly: false, handle, name: format!("{HANDLE_PREFIX}{}", handle as usize) })
    }

    /// Copy section handle `value` out of `process` with read-only access
    /// (`FILE_MAP_READ`) and map `len` bytes read-only. Mapping fails if the
    /// handle is not a section or is too small.
    pub fn open_duplicated_readonly(process: *mut c_void, value: usize, len: usize) -> io::Result<ShmRegion> {
        let mut handle = std::ptr::null_mut();
        if unsafe { DuplicateHandle(process, value as *mut c_void, GetCurrentProcess(), &mut handle, FILE_MAP_READ, 0, 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let ptr = unsafe { MapViewOfFile(handle, FILE_MAP_READ, 0, 0, len) };
        if ptr.is_null() {
            let err = io::Error::last_os_error();
            unsafe { CloseHandle(handle) };
            return Err(err);
        }
        Ok(ShmRegion { ptr: ptr.cast(), len, readonly: true, handle, name: format!("{HANDLE_PREFIX}{value}") })
    }

    pub fn open(name: &str, len: usize) -> io::Result<ShmRegion> {
        let wide = to_wide(name);
        let handle = unsafe { OpenFileMappingW(FILE_MAP_ALL_ACCESS, 0, wide.as_ptr()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let ptr = unsafe { MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, len) };
        if ptr.is_null() {
            let err = io::Error::last_os_error();
            unsafe { CloseHandle(handle) };
            return Err(err);
        }
        Ok(ShmRegion { ptr: ptr.cast(), len, readonly: false, handle, name: name.to_string() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_write_and_read_back() {
        let mut shm = ShmRegion::create(4096).expect("create shm");
        assert!(!shm.is_readonly());
        shm.as_mut_slice()[..4].copy_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
        assert_eq!(&shm.as_slice()[..4], &[0xde, 0xad, 0xbe, 0xef]);
    }

    #[test]
    fn rejects_zero_and_oversized_regions() {
        assert!(ShmRegion::create(0).is_err());
        assert!(ShmRegion::create(MAX_SHM_BYTES + 1).is_err());
    }

    #[test]
    fn copy_bytes_and_read_into_roundtrip() {
        let mut shm = ShmRegion::create(4096).expect("create shm");
        let pattern: Vec<u8> = (0..4096).map(|i| ((i * 37 + 11) & 0xff) as u8).collect();
        shm.as_mut_slice().copy_from_slice(&pattern);

        // Full copy via copy_to_vec and clamped copy_bytes.
        assert_eq!(shm.copy_to_vec(), pattern);
        assert_eq!(shm.copy_bytes(99999), pattern);
        assert_eq!(shm.copy_bytes(0), Vec::<u8>::new());

        // Unaligned lengths and offsets (exercises head, aligned words, and tail loops).
        for &(off, len) in &[(0, 1), (0, 7), (0, 8), (0, 13), (1, 1), (1, 15), (3, 29), (7, 65), (4090, 6)] {
            let mut dst = vec![0u8; len];
            shm.read_range_into(off, &mut dst);
            assert_eq!(dst, pattern[off..off + len], "mismatch for range {off}..{}", off + len);
        }

        let mut head = vec![0u8; 31];
        shm.read_into(&mut head);
        assert_eq!(head, pattern[..31]);
    }

    #[cfg(windows)]
    #[test]
    fn open_from_process_rejects_named_and_invalid_sections() {
        let current = unsafe { win::GetCurrentProcess() } as std::os::windows::io::RawHandle;
        for bad in ["Global\\foo", "Local\\bar", "slop-shm-1", "", "handle:", "handle:abc", "handle:-1", "handle:0", "handle:123 extra"] {
            let err = match ShmRegion::open_from_process(current, bad, 4096) {
                Ok(_) => panic!("open_from_process must reject {bad:?}"),
                Err(e) => e,
            };
            assert_eq!(
                err.kind(),
                io::ErrorKind::PermissionDenied,
                "expected PermissionDenied for {bad:?}, got {err:?}"
            );
        }

        // Even if a real named section exists in the session, open_from_process must refuse it.
        let named = format!("Local\\slop-shm-forbid-test-{}", std::process::id());
        let wide: Vec<u16> = named.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe extern "system" {
            fn CreateFileMappingW(
                hfile: *mut std::ffi::c_void,
                attrs: *mut std::ffi::c_void,
                protect: u32,
                max_high: u32,
                max_low: u32,
                name: *const u16,
            ) -> *mut std::ffi::c_void;
        }
        let h = unsafe { CreateFileMappingW(-1isize as *mut _, std::ptr::null_mut(), 0x04, 0, 4096, wide.as_ptr()) };
        assert!(!h.is_null(), "CreateFileMappingW for test fixture failed");
        let err = match ShmRegion::open_from_process(current, &named, 4096) {
            Ok(_) => panic!("open_from_process must never open existing named section"),
            Err(e) => e,
        };
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        unsafe { win::CloseHandle(h) };
    }

    #[cfg(windows)]
    #[test]
    fn open_from_process_maps_readonly_and_reads_peer_writes() {
        #[repr(C)]
        struct MemoryBasicInformation {
            base_address: *mut std::ffi::c_void,
            allocation_base: *mut std::ffi::c_void,
            allocation_protect: u32,
            partition_id: u16,
            _pad: u16,
            region_size: usize,
            state: u32,
            protect: u32,
            kind: u32,
            _pad2: u32,
        }
        unsafe extern "system" {
            fn VirtualQuery(addr: *const std::ffi::c_void, buf: *mut MemoryBasicInformation, len: usize) -> usize;
        }
        const PAGE_READONLY: u32 = 0x02;

        let mut writer = ShmRegion::create(4096).expect("create shm");
        writer.as_mut_slice()[..12].copy_from_slice(b"HELLO_SHM_RO");

        let current = unsafe { win::GetCurrentProcess() } as std::os::windows::io::RawHandle;
        let reader = ShmRegion::open_from_process_readonly(current, writer.name(), 4096).expect("open_from_process_readonly");
        assert!(reader.is_readonly());
        assert_eq!(reader.copy_bytes(12), b"HELLO_SHM_RO");

        // Verify the OS actually mapped the view PAGE_READONLY (not PAGE_READWRITE).
        let mut mbi = std::mem::MaybeUninit::<MemoryBasicInformation>::zeroed();
        let got = unsafe { VirtualQuery(reader.ptr.cast(), mbi.as_mut_ptr(), std::mem::size_of::<MemoryBasicInformation>()) };
        assert!(got > 0, "VirtualQuery failed");
        let mbi = unsafe { mbi.assume_init() };
        assert_eq!(mbi.protect, PAGE_READONLY, "expected PAGE_READONLY (0x02), got {:#x}", mbi.protect);

        // Writes from writer are visible through safe copy_bytes / read_into.
        writer.as_mut_slice()[12..16].copy_from_slice(&[1, 2, 3, 4]);
        let mut tail = [0u8; 4];
        reader.read_range_into(12, &mut tail);
        assert_eq!(tail, [1, 2, 3, 4]);
    }

    #[cfg(windows)]
    #[test]
    #[should_panic(expected = "cannot borrow read-only ShmRegion mutably")]
    fn readonly_shm_refuses_mut_borrow() {
        let writer = ShmRegion::create(4096).expect("create shm");
        let current = unsafe { win::GetCurrentProcess() } as std::os::windows::io::RawHandle;
        let mut reader = ShmRegion::open_from_process(current, writer.name(), 4096).expect("open_from_process");
        let _ = reader.as_mut_slice();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn from_fd_rejects_unsealed_memfd_and_accepts_sealed() {
        use std::ffi::{c_char, c_int, c_uint};
        const MFD_CLOEXEC: c_uint = 0x0001;
        const MFD_ALLOW_SEALING: c_uint = 0x0002;
        const F_ADD_SEALS: c_int = 1033;
        const F_SEAL_SHRINK: c_int = 0x0002;
        unsafe extern "C" {
            fn memfd_create(name: *const c_char, flags: c_uint) -> c_int;
            fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
            fn dup(fd: c_int) -> c_int;
        }
        let raw = unsafe { memfd_create(c"unsealed-test".as_ptr(), MFD_CLOEXEC | MFD_ALLOW_SEALING) };
        assert!(raw >= 0);
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        assert_eq!(unsafe { unix_common::ftruncate(fd.as_raw_fd(), 4096) }, 0);

        // Unsealed fd must be rejected to prevent SIGBUS attacks.
        let dup1 = unsafe { OwnedFd::from_raw_fd(dup(fd.as_raw_fd())) };
        let err = match ShmRegion::from_fd(dup1, 4096) {
            Ok(_) => panic!("unsealed memfd must be rejected"),
            Err(e) => e,
        };
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        // Once F_SEAL_SHRINK is applied, from_fd must accept it as read-only.
        assert_eq!(unsafe { fcntl(fd.as_raw_fd(), F_ADD_SEALS, F_SEAL_SHRINK) }, 0);
        let mapped = ShmRegion::from_fd(fd, 4096).expect("sealed memfd should map");
        assert!(mapped.is_readonly());
    }
}
