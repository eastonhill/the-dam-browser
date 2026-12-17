//! Strict W^X executable memory allocator for JIT-compiled machine code.
//!
//! Pages are allocated read-write (`PAGE_READWRITE` / `PROT_READ|PROT_WRITE`),
//! populated once with machine code, flushed where required, and permanently
//! sealed to read-execute (`PAGE_EXECUTE_READ` / `PROT_READ|PROT_EXEC`).
//! Executable memory is never mapped read-write-execute (RWX).

use std::ptr::NonNull;

/// An immutable, sealed read-execute buffer of native machine code.
pub struct CodeBuf {
    ptr: NonNull<u8>,
    len: usize,
    cap: usize,
}

// Machine code bytes are immutable once sealed as RX.
unsafe impl Send for CodeBuf {}
unsafe impl Sync for CodeBuf {}

impl CodeBuf {
    /// Allocates page-aligned memory, copies `bytes` into it, and seals it as
    /// read-execute (W^X). Returns `None` if the OS refuses executable memory
    /// (for example under Windows ACG or Linux seccomp `PROT_EXEC` lockdown),
    /// in which case the VM falls back to the interpreter cleanly.
    pub fn from_bytes(bytes: &[u8]) -> Option<CodeBuf> {
        if bytes.is_empty() {
            return None;
        }
        let page = page_size();
        let cap = (bytes.len() + page - 1) & !(page - 1);
        let ptr = alloc_rw(cap)?;
        // SAFETY: `ptr` is freshly allocated RW memory of `cap >= bytes.len()` bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.as_ptr(), bytes.len());
        }
        if !seal_rx(ptr, cap) {
            // SAFETY: `ptr` was allocated by `alloc_rw(cap)` and is not used again.
            unsafe { free_pages(ptr, cap) };
            return None;
        }
        Some(CodeBuf { ptr, len: bytes.len(), cap })
    }

    #[inline(always)]
    pub fn as_ptr(&self) -> *const u8 {
        self.ptr.as_ptr()
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline(always)]
    pub fn capacity(&self) -> usize {
        self.cap
    }

    /// Returns a pointer at byte `offset` inside the sealed code buffer.
    ///
    /// # Safety
    /// `offset` must point to a valid entry point within `0..self.len`.
    #[inline(always)]
    pub unsafe fn entry_at(&self, offset: usize) -> *const u8 {
        debug_assert!(offset < self.len);
        // SAFETY: caller guarantees `offset < self.len`.
        unsafe { self.ptr.as_ptr().add(offset) }
    }
}

impl Drop for CodeBuf {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` was allocated by `alloc_rw(self.cap)` and is owned uniquely.
        unsafe { free_pages(self.ptr, self.cap) };
    }
}

#[cfg(windows)]
mod os {
    use std::ffi::c_void;
    use std::ptr::NonNull;

    const MEM_COMMIT_RESERVE: u32 = 0x3000;
    const MEM_RELEASE: u32 = 0x8000;
    const PAGE_READWRITE: u32 = 0x04;
    const PAGE_EXECUTE_READ: u32 = 0x20;
    const THREAD_DYNAMIC_CODE_POLICY: u32 = 2;
    const THREAD_DYNAMIC_CODE_ALLOW: u32 = 1;

    unsafe extern "system" {
        fn VirtualAlloc(addr: *mut c_void, size: usize, kind: u32, protect: u32) -> *mut c_void;
        fn VirtualProtect(addr: *mut c_void, size: usize, new_protect: u32, old_protect: *mut u32) -> i32;
        fn VirtualFree(addr: *mut c_void, size: usize, kind: u32) -> i32;
        fn GetCurrentProcess() -> isize;
        fn GetCurrentThread() -> isize;
        fn SetThreadInformation(thread: isize, info_class: u32, info: *const c_void, info_size: u32) -> i32;
        fn FlushInstructionCache(proc: isize, base: *const c_void, size: usize) -> i32;
    }

    /// Scoped per-thread ACG opt-out strictly around `VirtualProtect(RW -> RX)`.
    /// Requires the process to have enabled `AllowThreadOptOut` alongside `ProhibitDynamicCode`;
    /// otherwise fails harmlessly (returns 0) and `VirtualProtect` obeys the process policy.
    struct DynamicCodeOptOut(bool);

    impl DynamicCodeOptOut {
        #[inline]
        fn enter() -> Self {
            let allow: u32 = THREAD_DYNAMIC_CODE_ALLOW;
            let ok = unsafe {
                SetThreadInformation(GetCurrentThread(), THREAD_DYNAMIC_CODE_POLICY, (&raw const allow).cast(), 4)
            };
            Self(ok != 0)
        }
    }

    impl Drop for DynamicCodeOptOut {
        #[inline]
        fn drop(&mut self) {
            if self.0 {
                let deny: u32 = 0;
                unsafe {
                    SetThreadInformation(GetCurrentThread(), THREAD_DYNAMIC_CODE_POLICY, (&raw const deny).cast(), 4);
                }
            }
        }
    }

    pub fn page_size() -> usize {
        4096
    }

    pub fn alloc_rw(size: usize) -> Option<NonNull<u8>> {
        // SAFETY: anonymous RW commit allocation of `size` bytes.
        let p = unsafe { VirtualAlloc(std::ptr::null_mut(), size, MEM_COMMIT_RESERVE, PAGE_READWRITE) };
        NonNull::new(p as *mut u8)
    }

    pub fn seal_rx(ptr: NonNull<u8>, size: usize) -> bool {
        let opt_out = DynamicCodeOptOut::enter();
        let mut old: u32 = 0;
        // SAFETY: `ptr..ptr+size` is a valid committed region from `alloc_rw`.
        let ok = unsafe { VirtualProtect(ptr.as_ptr().cast(), size, PAGE_EXECUTE_READ, &mut old) };
        drop(opt_out);
        if ok == 0 {
            return false;
        }
        // SAFETY: flushing the instruction cache for the newly sealed region.
        unsafe {
            FlushInstructionCache(GetCurrentProcess(), ptr.as_ptr().cast(), size);
        }
        true
    }

    pub unsafe fn free_pages(ptr: NonNull<u8>, _size: usize) {
        // SAFETY: `ptr` was returned by `VirtualAlloc(..., MEM_COMMIT | MEM_RESERVE, ...)`.
        unsafe {
            VirtualFree(ptr.as_ptr().cast(), 0, MEM_RELEASE);
        }
    }
}

#[cfg(unix)]
mod os {
    use std::ffi::{c_int, c_void};
    use std::ptr::NonNull;

    const PROT_READ: c_int = 1;
    const PROT_WRITE: c_int = 2;
    const PROT_EXEC: c_int = 4;
    const MAP_PRIVATE: c_int = 0x02;
    #[cfg(target_os = "macos")]
    const MAP_ANONYMOUS: c_int = 0x1000;
    #[cfg(not(target_os = "macos"))]
    const MAP_ANONYMOUS: c_int = 0x20;
    const MAP_FAILED: *mut c_void = !0usize as *mut c_void;

    unsafe extern "C" {
        fn mmap(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, off: i64) -> *mut c_void;
        fn mprotect(addr: *mut c_void, len: usize, prot: c_int) -> c_int;
        fn munmap(addr: *mut c_void, len: usize) -> c_int;
        fn sysconf(name: c_int) -> isize;
    }

    #[cfg(target_os = "linux")]
    const SC_PAGESIZE: c_int = 30;
    #[cfg(target_os = "macos")]
    const SC_PAGESIZE: c_int = 29;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    const SC_PAGESIZE: c_int = 30;

    pub fn page_size() -> usize {
        let p = unsafe { sysconf(SC_PAGESIZE) };
        if p > 0 { p as usize } else { 4096 }
    }

    pub fn alloc_rw(size: usize) -> Option<NonNull<u8>> {
        let p = unsafe { mmap(std::ptr::null_mut(), size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) };
        if p == MAP_FAILED || p.is_null() {
            return None;
        }
        NonNull::new(p as *mut u8)
    }

    pub fn seal_rx(ptr: NonNull<u8>, size: usize) -> bool {
        unsafe { mprotect(ptr.as_ptr().cast(), size, PROT_READ | PROT_EXEC) == 0 }
    }

    pub unsafe fn free_pages(ptr: NonNull<u8>, size: usize) {
        unsafe {
            munmap(ptr.as_ptr().cast(), size);
        }
    }
}

#[cfg(not(any(windows, unix)))]
mod os {
    use std::ptr::NonNull;
    pub fn page_size() -> usize {
        4096
    }
    pub fn alloc_rw(_size: usize) -> Option<NonNull<u8>> {
        None
    }
    pub fn seal_rx(_ptr: NonNull<u8>, _size: usize) -> bool {
        false
    }
    pub unsafe fn free_pages(_ptr: NonNull<u8>, _size: usize) {}
}

use os::{alloc_rw, free_pages, page_size, seal_rx};
