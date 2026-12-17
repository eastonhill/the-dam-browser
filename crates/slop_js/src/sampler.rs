//! A sampling profiler for the native (Rust) side of a thread, for finding
//! where the engine itself spends its time on real pages.
//!
//! [`Sampler::start`] starts a thread that suspends the profiled thread about
//! every `interval`, reads its registers, walks its stack with the unwind
//! tables of the loaded images, and resumes it. [`Sampler::report`] names the
//! addresses with `dbghelp.dll` (loaded only then) and lists the functions by
//! self samples (the innermost frame) and by inclusive samples (anywhere on
//! the stack). Code without unwind information (JIT code) ends the walk and is
//! counted as `[no unwind info]`.
//!
//! Windows x86-64 only; elsewhere [`Sampler::start`] returns `None`.
//! Nothing is allocated while the profiled thread is suspended, since it may
//! hold the allocator's lock.

use std::time::Duration;

/// A running sampler. Drop it, or call [`Sampler::report`], to stop.
pub struct Sampler {
    #[cfg(all(windows, target_arch = "x86_64"))]
    inner: win::Inner,
}

impl Sampler {
    /// Starts sampling the calling thread.
    pub fn start(interval: Duration) -> Option<Sampler> {
        #[cfg(all(windows, target_arch = "x86_64"))]
        {
            win::Inner::start(interval).map(|inner| Sampler { inner })
        }
        #[cfg(not(all(windows, target_arch = "x86_64")))]
        {
            let _ = interval;
            None
        }
    }

    /// Stops sampling and returns the report: `top` functions by self and by
    /// inclusive samples.
    pub fn report(self, top: usize) -> String {
        #[cfg(all(windows, target_arch = "x86_64"))]
        {
            self.inner.report(top)
        }
        #[cfg(not(all(windows, target_arch = "x86_64")))]
        {
            let _ = top;
            String::new()
        }
    }

    /// Starts sampling the calling thread if `SLOP_PROFILE_NATIVE` is set
    /// (its value, if a number, is the interval in microseconds; default 500).
    pub fn from_env() -> Option<Sampler> {
        let v = std::env::var("SLOP_PROFILE_NATIVE").ok()?;
        let us = v.parse::<u64>().unwrap_or(500).max(50);
        Sampler::start(Duration::from_micros(us))
    }
}

/// CPU time (user + kernel) the calling thread has used, where the system
/// tells it (Windows); `None` elsewhere. Steadier than wall time on a busy
/// machine.
pub fn thread_cpu_time() -> Option<Duration> {
    #[cfg(windows)]
    {
        unsafe extern "system" {
            fn GetCurrentThread() -> isize;
            fn GetThreadTimes(h: isize, c: *mut u64, e: *mut u64, k: *mut u64, u: *mut u64) -> i32;
        }
        let (mut c, mut e, mut k, mut u) = (0u64, 0u64, 0u64, 0u64);
        // SAFETY: the pseudo-handle of the current thread and four out-parameters.
        if unsafe { GetThreadTimes(GetCurrentThread(), &mut c, &mut e, &mut k, &mut u) } == 0 {
            return None;
        }
        Some(Duration::from_nanos((k + u) * 100))
    }
    #[cfg(not(windows))]
    {
        None
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
mod win {
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::fmt::Write as _;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;
    use std::time::Duration;

    type Handle = *mut c_void;

    const THREAD_SUSPEND_RESUME: u32 = 0x0002;
    const THREAD_GET_CONTEXT: u32 = 0x0008;
    const THREAD_QUERY_INFORMATION: u32 = 0x0040;
    const CONTEXT_FULL: u32 = 0x0010_000B;
    const MAX_DEPTH: usize = 96;

    // x64 CONTEXT: 1232 bytes, 16-byte aligned. Offsets from winnt.h.
    const CTX_SIZE: usize = 1232;
    const OFF_FLAGS: usize = 0x30;
    const OFF_RSP: usize = 0x98;
    const OFF_RIP: usize = 0xF8;

    #[repr(C, align(16))]
    struct Context([u8; CTX_SIZE]);

    impl Context {
        fn get(&self, off: usize) -> u64 {
            u64::from_le_bytes(self.0[off..off + 8].try_into().unwrap())
        }
        fn set(&mut self, off: usize, v: u64) {
            self.0[off..off + 8].copy_from_slice(&v.to_le_bytes());
        }
    }

    unsafe extern "system" {
        fn GetCurrentThreadId() -> u32;
        fn OpenThread(access: u32, inherit: i32, id: u32) -> Handle;
        fn CloseHandle(h: Handle) -> i32;
        fn SuspendThread(h: Handle) -> u32;
        fn ResumeThread(h: Handle) -> u32;
        fn GetThreadContext(h: Handle, ctx: *mut Context) -> i32;
        fn RtlLookupFunctionEntry(pc: u64, image_base: *mut u64, history: *mut c_void) -> *mut c_void;
        fn RtlVirtualUnwind(
            kind: u32,
            image_base: u64,
            pc: u64,
            entry: *mut c_void,
            ctx: *mut Context,
            handler_data: *mut *mut c_void,
            establisher: *mut u64,
            ptrs: *mut c_void,
        ) -> *mut c_void;
        fn GetCurrentProcess() -> isize;
        fn LoadLibraryW(name: *const u16) -> Handle;
        fn GetProcAddress(m: Handle, name: *const u8) -> *mut c_void;
    }

    struct SendHandle(Handle);
    // SAFETY: a thread handle may be used from any thread.
    unsafe impl Send for SendHandle {}

    #[derive(Default)]
    struct Data {
        /// Stacks, innermost first; each ends where `lens` says.
        frames: Vec<u64>,
        lens: Vec<u32>,
        no_unwind: u64,
    }

    pub struct Inner {
        stop: Arc<AtomicBool>,
        data: Arc<Mutex<Data>>,
        thread: Option<JoinHandle<()>>,
        interval: Duration,
    }

    impl Inner {
        pub fn start(interval: Duration) -> Option<Inner> {
            // SAFETY: plain Win32 calls with valid arguments.
            let h = unsafe {
                OpenThread(THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION, 0, GetCurrentThreadId())
            };
            if h.is_null() {
                return None;
            }
            let h = SendHandle(h);
            let stop = Arc::new(AtomicBool::new(false));
            let data = Arc::new(Mutex::new(Data::default()));
            let (stop2, data2) = (stop.clone(), data.clone());
            let thread = std::thread::Builder::new()
                .name("slop-sampler".into())
                .spawn(move || {
                    let h = h;
                    let mut ctx = Box::new(Context([0; CTX_SIZE]));
                    let mut stack = [0u64; MAX_DEPTH];
                    while !stop2.load(Ordering::Relaxed) {
                        std::thread::sleep(interval);
                        let mut n = 0usize;
                        let mut stuck = false;
                        // SAFETY: the thread handle is valid until we close it
                        // below; nothing here allocates while it is suspended.
                        unsafe {
                            if SuspendThread(h.0) == u32::MAX {
                                break;
                            }
                            ctx.set(OFF_FLAGS, CONTEXT_FULL as u64);
                            if GetThreadContext(h.0, &mut *ctx) != 0 {
                                loop {
                                    let pc = ctx.get(OFF_RIP);
                                    if pc == 0 || n == MAX_DEPTH {
                                        break;
                                    }
                                    stack[n] = pc;
                                    n += 1;
                                    let mut base = 0u64;
                                    let entry = RtlLookupFunctionEntry(pc, &mut base, std::ptr::null_mut());
                                    if entry.is_null() {
                                        // A leaf without a frame, or JIT code.
                                        if n == 1 {
                                            stuck = true;
                                        }
                                        break;
                                    }
                                    let mut hd = std::ptr::null_mut();
                                    let mut est = 0u64;
                                    RtlVirtualUnwind(0, base, pc, entry, &mut *ctx, &mut hd, &mut est, std::ptr::null_mut());
                                    if ctx.get(OFF_RSP) == 0 {
                                        break;
                                    }
                                }
                            }
                            ResumeThread(h.0);
                        }
                        let mut d = data2.lock().unwrap();
                        if stuck {
                            d.no_unwind += 1;
                        }
                        d.frames.extend_from_slice(&stack[..n]);
                        d.lens.push(n as u32);
                    }
                    // SAFETY: we opened it.
                    unsafe { CloseHandle(h.0) };
                })
                .ok()?;
            Some(Inner { stop, data, thread: Some(thread), interval })
        }

        fn finish(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }

        pub fn report(mut self, top: usize) -> String {
            self.finish();
            let d = std::mem::take(&mut *self.data.lock().unwrap());
            let syms = Symbols::load();
            let mut names: HashMap<u64, (u64, String)> = HashMap::new();
            let mut name_of = |a: u64| -> (u64, String) {
                names
                    .entry(a)
                    .or_insert_with(|| syms.as_ref().and_then(|s| s.name(a)).unwrap_or((a, format!("0x{a:x}"))))
                    .clone()
            };
            // SLOP_PROFILE_LINES=<text>: self samples of functions whose name
            // contains the text, by source line (and by caller line for
            // the frames above).
            let lines_of = std::env::var("SLOP_PROFILE_LINES").ok();
            // SLOP_PROFILE_TOP=<n>: how many functions each list shows.
            let top = std::env::var("SLOP_PROFILE_TOP").ok().and_then(|v| v.parse().ok()).unwrap_or(top);
            // SLOP_PROFILE_CALLEES=<text>: inclusive samples of what the
            // outermost function whose name contains the text calls.
            let callees_of = std::env::var("SLOP_PROFILE_CALLEES").ok();
            let mut callees: HashMap<String, u64> = HashMap::new();
            let mut by_line: HashMap<String, u64> = HashMap::new();
            let mut selfc: HashMap<String, u64> = HashMap::new();
            let mut incl: HashMap<String, u64> = HashMap::new();
            let mut callers: HashMap<String, HashMap<String, u64>> = HashMap::new();
            let total = d.lens.len() as u64;
            let mut pos = 0usize;
            for &len in &d.lens {
                let st = &d.frames[pos..pos + len as usize];
                pos += len as usize;
                if st.is_empty() {
                    continue;
                }
                if let Some(want) = &callees_of {
                    let named: Vec<String> = st.iter().enumerate().map(|(i, &a)| name_of(if i == 0 { a } else { a - 1 }).1).collect();
                    if let Some(at) = named.iter().rposition(|n| n.contains(want.as_str())) {
                        let callee = if at == 0 { "(self)".to_string() } else { named[at - 1].clone() };
                        *callees.entry(callee).or_default() += 1;
                    }
                }
                let mut seen: Vec<u64> = Vec::new();
                let mut first = true;
                let mut prev: Option<String> = None;
                for (i, &a) in st.iter().enumerate() {
                    // Return addresses point after the call.
                    let (start, name) = name_of(if i == 0 { a } else { a - 1 });
                    if first {
                        *selfc.entry(name.clone()).or_default() += 1;
                        first = false;
                        if let (Some(want), Some(sy)) = (&lines_of, &syms) {
                            if name.contains(want.as_str()) {
                                let l = sy.line(a).unwrap_or_else(|| format!("0x{a:x}"));
                                *by_line.entry(l).or_default() += 1;
                            }
                        }
                    }
                    if !seen.contains(&start) {
                        seen.push(start);
                        *incl.entry(name.clone()).or_default() += 1;
                    }
                    if i == 1 {
                        if let Some(p) = &prev {
                            *callers.entry(p.clone()).or_default().entry(name.clone()).or_default() += 1;
                        }
                    }
                    prev = Some(name);
                }
            }
            let mut out = String::new();
            let _ = writeln!(
                out,
                "native profile: {total} samples every {:?} ({} in code without unwind info, e.g. JIT)",
                self.interval, d.no_unwind
            );
            let pct = |n: u64| 100.0 * n as f64 / total.max(1) as f64;
            let mut v: Vec<_> = selfc.into_iter().collect();
            v.sort_by(|a, b| b.1.cmp(&a.1));
            let _ = writeln!(out, "-- self --");
            for (name, n) in v.iter().take(top) {
                let mut line = format!("{:6.2}% {:6} {}", pct(*n), n, short(name));
                if let Some(c) = callers.get(name) {
                    let mut cv: Vec<_> = c.iter().collect();
                    cv.sort_by(|a, b| b.1.cmp(a.1));
                    let s: Vec<String> = cv.iter().take(3).map(|(k, n)| format!("{} {}", short(k), n)).collect();
                    line.push_str(&format!("   <- {}", s.join(", ")));
                }
                let _ = writeln!(out, "{line}");
            }
            let mut v: Vec<_> = incl.into_iter().collect();
            v.sort_by(|a, b| b.1.cmp(&a.1));
            let _ = writeln!(out, "-- inclusive --");
            for (name, n) in v.iter().take(top) {
                let _ = writeln!(out, "{:6.2}% {:6} {}", pct(*n), n, short(name));
            }
            if !callees.is_empty() {
                let mut v: Vec<_> = callees.into_iter().collect();
                v.sort_by(|a, b| b.1.cmp(&a.1));
                let _ = writeln!(out, "-- callees of {} --", callees_of.as_deref().unwrap_or(""));
                for (name, n) in v.iter().take(top) {
                    let _ = writeln!(out, "{:6.2}% {:6} {}", pct(*n), n, short(name));
                }
            }
            if !by_line.is_empty() {
                let mut v: Vec<_> = by_line.into_iter().collect();
                v.sort_by(|a, b| b.1.cmp(&a.1));
                let _ = writeln!(out, "-- self by line --");
                for (l, n) in v.iter().take(top) {
                    let _ = writeln!(out, "{:6.2}% {:6} {}", pct(*n), n, l);
                }
            }
            out
        }
    }

    impl Drop for Inner {
        fn drop(&mut self) {
            self.finish();
        }
    }

    /// Drops the crate paths and generic arguments from a symbol name.
    fn short(name: &str) -> String {
        let mut out = String::new();
        let mut depth = 0;
        for c in name.chars() {
            match c {
                '<' => depth += 1,
                '>' => depth -= 1,
                _ if depth == 0 => out.push(c),
                _ => {}
            }
        }
        let parts: Vec<&str> = out.split("::").filter(|p| !p.is_empty()).collect();
        let n = parts.len();
        if n >= 2 { format!("{}::{}", parts[n - 2], parts[n - 1]) } else { out }
    }

    #[repr(C)]
    struct SymbolInfoW {
        size_of_struct: u32,
        type_index: u32,
        reserved: [u64; 2],
        index: u32,
        size: u32,
        mod_base: u64,
        flags: u32,
        value: u64,
        address: u64,
        register: u32,
        scope: u32,
        tag: u32,
        name_len: u32,
        max_name_len: u32,
        name: [u16; 1],
    }

    type SymInit = unsafe extern "system" fn(Handle, *const u16, i32) -> i32;
    type SymOpts = unsafe extern "system" fn(u32) -> u32;
    type SymFrom = unsafe extern "system" fn(Handle, u64, *mut u64, *mut SymbolInfoW) -> i32;
    type SymLine = unsafe extern "system" fn(Handle, u64, *mut u32, *mut LineW64) -> i32;

    #[repr(C)]
    struct LineW64 {
        size_of_struct: u32,
        key: *mut c_void,
        line_number: u32,
        file_name: *const u16,
        address: u64,
    }

    struct Symbols {
        process: Handle,
        from_addr: SymFrom,
        line_from_addr: Option<SymLine>,
    }

    impl Symbols {
        fn load() -> Option<Symbols> {
            // SLOP_DBGHELP: a newer dbghelp.dll (the system's may not read
            // large PDBs), e.g. Visual Studio's.
            let path = std::env::var("SLOP_DBGHELP").unwrap_or_else(|_| "dbghelp.dll".into());
            let lib: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
            // SAFETY: loading a system library and looking up its exports by
            // their documented names and signatures.
            unsafe {
                let m = LoadLibraryW(lib.as_ptr());
                if m.is_null() {
                    return None;
                }
                let init = GetProcAddress(m, b"SymInitializeW\0".as_ptr());
                let opts = GetProcAddress(m, b"SymSetOptions\0".as_ptr());
                let from = GetProcAddress(m, b"SymFromAddrW\0".as_ptr());
                if init.is_null() || opts.is_null() || from.is_null() {
                    return None;
                }
                let init: SymInit = std::mem::transmute(init);
                let opts: SymOpts = std::mem::transmute(opts);
                let from_addr: SymFrom = std::mem::transmute(from);
                let line = GetProcAddress(m, b"SymGetLineFromAddrW64\0".as_ptr());
                let line_from_addr: Option<SymLine> = if line.is_null() { None } else { Some(std::mem::transmute(line)) };
                opts(0x2 | 0x4 | 0x10); // UNDNAME | DEFERRED_LOADS | LOAD_LINES
                let process = GetCurrentProcess() as Handle;
                // Look for PDBs beside the executable first.
                let dir: Option<Vec<u16>> = std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().map(|d| d.to_string_lossy().encode_utf16().chain(Some(0)).collect()));
                init(process, dir.as_ref().map_or(std::ptr::null(), |d| d.as_ptr()), 1);
                Some(Symbols { process, from_addr, line_from_addr })
            }
        }

        fn line(&self, addr: u64) -> Option<String> {
            let f = self.line_from_addr?;
            let mut l = LineW64 { size_of_struct: std::mem::size_of::<LineW64>() as u32, key: std::ptr::null_mut(), line_number: 0, file_name: std::ptr::null(), address: 0 };
            let mut disp = 0u32;
            // SAFETY: documented signature; the file name is a NUL-terminated
            // string owned by dbghelp.
            unsafe {
                if f(self.process, addr, &mut disp, &mut l) == 0 || l.file_name.is_null() {
                    return None;
                }
                let mut n = 0;
                while *l.file_name.add(n) != 0 {
                    n += 1;
                }
                let file = String::from_utf16_lossy(std::slice::from_raw_parts(l.file_name, n));
                let file = file.rsplit(['\\', '/']).next().unwrap_or("").to_string();
                Some(format!("{file}:{}", l.line_number))
            }
        }

        fn name(&self, addr: u64) -> Option<(u64, String)> {
            const MAX: usize = 1024;
            let mut buf = vec![0u64; (std::mem::size_of::<SymbolInfoW>() + MAX * 2) / 8 + 1];
            let info = buf.as_mut_ptr() as *mut SymbolInfoW;
            // SAFETY: the buffer is large enough for the struct and MAX name units.
            unsafe {
                (*info).size_of_struct = std::mem::size_of::<SymbolInfoW>() as u32;
                (*info).max_name_len = MAX as u32;
                let mut disp = 0u64;
                if (self.from_addr)(self.process, addr, &mut disp, info) == 0 {
                    return None;
                }
                let len = ((*info).name_len as usize).min(MAX);
                let name = std::slice::from_raw_parts((*info).name.as_ptr(), len);
                Some(((*info).address, String::from_utf16_lossy(name)))
            }
        }
    }
}
