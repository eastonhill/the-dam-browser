//! `slop_shmem`: Shared Data Blocks (ECMA-262 §6.2.9) for SlopBrowse.
//!
//! A [`SharedMemory`] is the memory behind a `SharedArrayBuffer` and a
//! shared `WebAssembly.Memory`. Agents on other threads (the page, its
//! workers) hold it through an `Arc` and read and write it at the same
//! time, so it is never behind a `RefCell` or a lock: every access the
//! script engine makes goes through atomic instructions. Plain reads and
//! writes are relaxed atomics (the memory model's Unordered events may
//! tear between elements but never inside an aligned one), `Atomics.*`
//! are sequentially consistent.
//!
//! The address space for the largest size the block may grow to is
//! reserved when it is made and committed as it grows, so the bytes never
//! move: a pointer into the block stays valid for as long as the block
//! lives, and a growable buffer's length can change under another agent's
//! feet without invalidating anything it holds.
//!
//! The block also holds its waiter lists (§25.4.3, WaiterList records),
//! for `Atomics.wait`, `Atomics.waitAsync`, `Atomics.notify` and the
//! WebAssembly `memory.atomic.wait32/64` and `memory.atomic.notify`
//! instructions. The lists' critical section is a mutex; each waiter has
//! a condition variable of its own (used with that one mutex), and an
//! asynchronous waiter has a function that wakes its agent's event loop.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// The granularity of reservations: the bytes are committed in pages.
const PAGE: usize = 4096;
/// Address space for a growable block is reserved up to its maximum, but
/// never more than this.
pub const MAX_RESERVE: usize = 1 << 32;

/// A read-modify-write operation (the `Atomics` functions and the
/// WebAssembly `atomic.rmw` instructions).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rmw {
    Add,
    Sub,
    And,
    Or,
    Xor,
    Exchange,
}

/// How a synchronous wait ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitResult {
    /// The value was not the expected one ("not-equal").
    NotEqual,
    /// Woken by a notify ("ok").
    Ok,
    /// The timeout passed ("timed-out").
    TimedOut,
    /// The agent was told to stop (its interrupt flag was set).
    Interrupted,
}

/// A waiter record: one agent waiting on one location.
pub struct Waiter {
    notified: AtomicBool,
    cond: Condvar,
    /// For a waiter of `Atomics.waitAsync`: wakes its agent's event loop
    /// once it is notified.
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Waiter {
    /// Whether a notify has taken this waiter off its list.
    pub fn is_notified(&self) -> bool {
        self.notified.load(Ordering::SeqCst)
    }
}

/// What `wait_async` gives back.
pub enum AsyncWait {
    NotEqual,
    /// A zero timeout: it timed out at once.
    TimedOut,
    /// Waiting: poll the waiter (`is_notified`) and, when its time is up,
    /// take it off the list with [`SharedMemory::cancel_wait`].
    Pending(Arc<Waiter>),
}

/// The memory of a SharedArrayBuffer or a shared WebAssembly memory.
pub struct SharedMemory {
    base: *mut u8,
    /// Bytes of address space reserved at `base`.
    reserved: usize,
    /// Bytes committed (readable and writable) from `base`.
    committed: Mutex<usize>,
    len: AtomicUsize,
    /// The largest length the block may grow to, for a growable one.
    max: Option<usize>,
    /// The waiter lists, by byte index: the critical section.
    waiters: Mutex<HashMap<usize, VecDeque<Arc<Waiter>>>>,
}

// SAFETY: the block is only read and written through atomic operations
// (or by callers who take on that obligation through `as_ptr`), and its
// own state is behind atomics and mutexes.
unsafe impl Send for SharedMemory {}
unsafe impl Sync for SharedMemory {}

impl std::fmt::Debug for SharedMemory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SharedMemory({} bytes, max {:?})", self.len(), self.max)
    }
}

fn round_up(n: usize, to: usize) -> usize {
    n.div_ceil(to).saturating_mul(to)
}

#[cfg(windows)]
mod os {
    use std::ffi::c_void;
    const MEM_COMMIT: u32 = 0x1000;
    const MEM_RESERVE: u32 = 0x2000;
    const MEM_RELEASE: u32 = 0x8000;
    const PAGE_NOACCESS: u32 = 0x01;
    const PAGE_READWRITE: u32 = 0x04;
    unsafe extern "system" {
        fn VirtualAlloc(addr: *mut c_void, size: usize, kind: u32, protect: u32) -> *mut c_void;
        fn VirtualFree(addr: *mut c_void, size: usize, kind: u32) -> i32;
    }
    pub fn reserve(bytes: usize) -> *mut u8 {
        unsafe { VirtualAlloc(std::ptr::null_mut(), bytes, MEM_RESERVE, PAGE_NOACCESS) as *mut u8 }
    }
    /// Commits `[0, bytes)` (fresh pages read as zero).
    pub fn commit(base: *mut u8, bytes: usize) -> bool {
        bytes == 0 || unsafe { !VirtualAlloc(base as *mut c_void, bytes, MEM_COMMIT, PAGE_READWRITE).is_null() }
    }
    pub fn release(base: *mut u8, _bytes: usize) {
        unsafe { VirtualFree(base as *mut c_void, 0, MEM_RELEASE) };
    }
}

#[cfg(not(windows))]
mod os {
    use std::alloc::{Layout, alloc_zeroed, dealloc};
    // Zeroed memory from the allocator: large blocks come from fresh
    // anonymous mappings whose pages are only backed once touched.
    pub fn reserve(bytes: usize) -> *mut u8 {
        match Layout::from_size_align(bytes, 64) {
            Ok(l) => unsafe { alloc_zeroed(l) },
            Err(_) => std::ptr::null_mut(),
        }
    }
    pub fn commit(_base: *mut u8, _bytes: usize) -> bool {
        true
    }
    pub fn release(base: *mut u8, bytes: usize) {
        if let Ok(l) = Layout::from_size_align(bytes, 64) {
            unsafe { dealloc(base, l) };
        }
    }
}

macro_rules! by_size {
    ($self:ident, $off:expr, $size:expr, |$a:ident| $body:expr) => {{
        let p = unsafe { $self.base.add($off) };
        match $size {
            1 => {
                let $a = unsafe { AtomicU8::from_ptr(p) };
                Some(u64::from($body))
            }
            2 => {
                let $a = unsafe { AtomicU16::from_ptr(p as *mut u16) };
                Some(u64::from($body))
            }
            4 => {
                let $a = unsafe { AtomicU32::from_ptr(p as *mut u32) };
                Some(u64::from($body))
            }
            8 => {
                let $a = unsafe { AtomicU64::from_ptr(p as *mut u64) };
                Some($body)
            }
            _ => None,
        }
    }};
}

impl SharedMemory {
    /// A zeroed block of `len` bytes that may grow to `max` (a growable
    /// SharedArrayBuffer, or a shared WebAssembly memory); `None` when the
    /// memory cannot be had.
    pub fn new(len: usize, max: Option<usize>) -> Option<Arc<SharedMemory>> {
        Self::with_reserve(len, max, max.unwrap_or(len))
    }

    /// As [`new`](Self::new), reserving address space for `reserve` bytes
    /// (at least `len`): a WebAssembly memory reserves only up to the
    /// size its host lets it grow to, whatever its declared maximum.
    pub fn with_reserve(len: usize, max: Option<usize>, reserve: usize) -> Option<Arc<SharedMemory>> {
        if max.is_some_and(|m| len > m) || len > MAX_RESERVE {
            return None;
        }
        let reserved = round_up(reserve.clamp(len.max(1), MAX_RESERVE), PAGE);
        let base = os::reserve(reserved);
        if base.is_null() {
            return None;
        }
        let commit = round_up(len, PAGE).min(reserved);
        if !os::commit(base, commit) {
            os::release(base, reserved);
            return None;
        }
        Some(Arc::new(SharedMemory {
            base,
            reserved,
            committed: Mutex::new(commit),
            len: AtomicUsize::new(len),
            max,
            waiters: Mutex::new(HashMap::new()),
        }))
    }

    /// The current length in bytes (ArrayBufferByteLength with order
    /// seq-cst).
    #[inline]
    pub fn len(&self) -> usize {
        self.len.load(Ordering::SeqCst)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The most bytes the block may hold: its maximum if it is growable.
    pub fn max(&self) -> Option<usize> {
        self.max
    }

    /// The start of the bytes. They never move. Whoever reads or writes
    /// through this pointer must keep within `len()` and accept that other
    /// threads write the same bytes at the same time.
    #[inline]
    pub fn as_ptr(&self) -> *mut u8 {
        self.base
    }

    /// Grows the block to `new_len` bytes (HostGrowSharedArrayBuffer). The
    /// new bytes read as zero. False if that is beyond the maximum or the
    /// memory cannot be had; growing to the current length or less does
    /// nothing and succeeds only if `new_len` equals it.
    pub fn grow(&self, new_len: usize) -> bool {
        let mut committed = self.committed.lock().unwrap_or_else(|e| e.into_inner());
        let cur = self.len.load(Ordering::SeqCst);
        if new_len < cur {
            return false;
        }
        self.grow_locked(&mut committed, new_len)
    }

    fn grow_locked(&self, committed: &mut usize, new_len: usize) -> bool {
        let cur = self.len.load(Ordering::SeqCst);
        if new_len == cur {
            return true;
        }
        if self.max.is_none_or(|m| new_len > m) || new_len > self.reserved {
            return false;
        }
        let need = round_up(new_len, PAGE).min(self.reserved);
        if need > *committed {
            if !os::commit(self.base, need) {
                return false;
            }
            *committed = need;
        }
        self.len.store(new_len, Ordering::SeqCst);
        true
    }

    /// Grows the block from `old_len` bytes to `new_len`: `Some(false)`
    /// when its length is no longer `old_len` (another agent grew it
    /// first; look again), `None` when it cannot grow that much.
    pub fn grow_from(&self, old_len: usize, new_len: usize) -> Option<bool> {
        let mut committed = self.committed.lock().unwrap_or_else(|e| e.into_inner());
        if self.len.load(Ordering::SeqCst) != old_len {
            return Some(false);
        }
        if new_len < old_len || !self.grow_locked(&mut committed, new_len) { None } else { Some(true) }
    }

    /// The byte range `[off, off + n)` if it is within the block now.
    #[inline]
    fn check(&self, off: usize, n: usize) -> bool {
        off.checked_add(n).is_some_and(|end| end <= self.len())
    }

    /// Copies `out.len()` bytes from `off` (relaxed atomic reads, a word at
    /// a time where aligned). False, with nothing read, when the range is
    /// out of bounds.
    pub fn read(&self, off: usize, out: &mut [u8]) -> bool {
        if !self.check(off, out.len()) {
            return false;
        }
        let mut i = 0;
        let n = out.len();
        while i < n && (self.base as usize + off + i) % 8 != 0 {
            out[i] = unsafe { AtomicU8::from_ptr(self.base.add(off + i)) }.load(Ordering::Relaxed);
            i += 1;
        }
        while i + 8 <= n {
            let w = unsafe { AtomicU64::from_ptr(self.base.add(off + i) as *mut u64) }.load(Ordering::Relaxed);
            out[i..i + 8].copy_from_slice(&w.to_ne_bytes());
            i += 8;
        }
        while i < n {
            out[i] = unsafe { AtomicU8::from_ptr(self.base.add(off + i)) }.load(Ordering::Relaxed);
            i += 1;
        }
        true
    }

    /// The bytes `[off, off + n)` as a vector, `None` when out of bounds.
    pub fn read_vec(&self, off: usize, n: usize) -> Option<Vec<u8>> {
        let mut v = vec![0; n];
        self.read(off, &mut v).then_some(v)
    }

    /// Writes `data` at `off` (relaxed atomic writes). False, with nothing
    /// written, when out of bounds.
    pub fn write(&self, off: usize, data: &[u8]) -> bool {
        if !self.check(off, data.len()) {
            return false;
        }
        let mut i = 0;
        let n = data.len();
        while i < n && (self.base as usize + off + i) % 8 != 0 {
            unsafe { AtomicU8::from_ptr(self.base.add(off + i)) }.store(data[i], Ordering::Relaxed);
            i += 1;
        }
        while i + 8 <= n {
            let w = u64::from_ne_bytes(data[i..i + 8].try_into().expect("8 bytes"));
            unsafe { AtomicU64::from_ptr(self.base.add(off + i) as *mut u64) }.store(w, Ordering::Relaxed);
            i += 8;
        }
        while i < n {
            unsafe { AtomicU8::from_ptr(self.base.add(off + i)) }.store(data[i], Ordering::Relaxed);
            i += 1;
        }
        true
    }

    /// Sets `n` bytes from `off` to `v`.
    pub fn fill(&self, off: usize, n: usize, v: u8) -> bool {
        if !self.check(off, n) {
            return false;
        }
        for i in 0..n {
            unsafe { AtomicU8::from_ptr(self.base.add(off + i)) }.store(v, Ordering::Relaxed);
        }
        true
    }

    /// Copies `n` bytes from `from` to `to` within the block (as if through
    /// a buffer, so overlapping ranges are fine).
    pub fn copy_within(&self, from: usize, to: usize, n: usize) -> bool {
        if !self.check(from, n) || !self.check(to, n) {
            return false;
        }
        let mut tmp = vec![0u8; n];
        self.read(from, &mut tmp) && self.write(to, &tmp)
    }

    /// Whether `off` is a properly aligned location for an access of
    /// `size` bytes that is within the block.
    #[inline]
    pub fn aligned(&self, off: usize, size: usize) -> bool {
        matches!(size, 1 | 2 | 4 | 8) && off % size == 0 && self.check(off, size)
    }

    /// A sequentially consistent load of `size` (1, 2, 4 or 8) bytes at an
    /// aligned `off`, zero-extended; `None` when misaligned or out of bounds.
    pub fn load(&self, off: usize, size: usize) -> Option<u64> {
        if !self.aligned(off, size) {
            return None;
        }
        by_size!(self, off, size, |a| a.load(Ordering::SeqCst))
    }

    /// A sequentially consistent store of the low `size` bytes of `v`.
    pub fn store(&self, off: usize, size: usize, v: u64) -> bool {
        if !self.aligned(off, size) {
            return false;
        }
        let p = unsafe { self.base.add(off) };
        let o = Ordering::SeqCst;
        unsafe {
            match size {
                1 => AtomicU8::from_ptr(p).store(v as u8, o),
                2 => AtomicU16::from_ptr(p as *mut u16).store(v as u16, o),
                4 => AtomicU32::from_ptr(p as *mut u32).store(v as u32, o),
                _ => AtomicU64::from_ptr(p as *mut u64).store(v, o),
            }
        }
        true
    }

    /// A read-modify-write of `size` bytes at `off`: the old value.
    pub fn rmw(&self, off: usize, size: usize, op: Rmw, v: u64) -> Option<u64> {
        if !self.aligned(off, size) {
            return None;
        }
        let o = Ordering::SeqCst;
        by_size!(self, off, size, |a| match op {
            Rmw::Add => a.fetch_add(v as _, o),
            Rmw::Sub => a.fetch_sub(v as _, o),
            Rmw::And => a.fetch_and(v as _, o),
            Rmw::Or => a.fetch_or(v as _, o),
            Rmw::Xor => a.fetch_xor(v as _, o),
            Rmw::Exchange => a.swap(v as _, o),
        })
    }

    /// Compare-and-exchange of `size` bytes at `off`: the old value (the
    /// replacement was stored if it equals `expected`).
    pub fn compare_exchange(&self, off: usize, size: usize, expected: u64, replacement: u64) -> Option<u64> {
        if !self.aligned(off, size) {
            return None;
        }
        let o = Ordering::SeqCst;
        by_size!(self, off, size, |a| match a.compare_exchange(expected as _, replacement as _, o, o) {
            Ok(x) | Err(x) => x,
        })
    }

    fn lists(&self) -> MutexGuard<'_, HashMap<usize, VecDeque<Arc<Waiter>>>> {
        self.waiters.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// DoWait, synchronous mode (§25.4.3.14): in the critical section, if
    /// `still(self)` is true, waits at byte `index` until notified, until
    /// `timeout` passes, or until `interrupt` is set (looked at every 50 ms).
    /// `still` reads the location and compares it with the expected value.
    pub fn wait(&self, index: usize, still: impl FnOnce(&SharedMemory) -> bool, timeout: Option<Duration>, interrupt: Option<&AtomicBool>) -> WaitResult {
        let mut lists = self.lists();
        if !still(self) {
            return WaitResult::NotEqual;
        }
        let deadline = timeout.and_then(|t| Instant::now().checked_add(t));
        let me = Arc::new(Waiter { notified: AtomicBool::new(false), cond: Condvar::new(), wake: None });
        lists.entry(index).or_default().push_back(me.clone());
        loop {
            if me.is_notified() {
                return WaitResult::Ok;
            }
            let now = Instant::now();
            let stop = interrupt.is_some_and(|f| f.load(Ordering::Relaxed));
            if stop || deadline.is_some_and(|d| now >= d) {
                // Still on the list (a notify takes it off before setting the flag).
                if let Some(list) = lists.get_mut(&index) {
                    list.retain(|w| !Arc::ptr_eq(w, &me));
                    if list.is_empty() {
                        lists.remove(&index);
                    }
                }
                return if stop { WaitResult::Interrupted } else { WaitResult::TimedOut };
            }
            let slice = Duration::from_millis(50);
            let step = deadline.map_or(slice, |d| (d - now).min(slice));
            lists = match me.cond.wait_timeout(lists, step) {
                Ok((g, _)) => g,
                Err(e) => e.into_inner().0,
            };
        }
    }

    /// DoWait, asynchronous mode (`Atomics.waitAsync`): `wake` is called
    /// (from the notifying thread) once the waiter is notified.
    pub fn wait_async(&self, index: usize, still: impl FnOnce(&SharedMemory) -> bool, zero_timeout: bool, wake: Arc<dyn Fn() + Send + Sync>) -> AsyncWait {
        let mut lists = self.lists();
        if !still(self) {
            return AsyncWait::NotEqual;
        }
        if zero_timeout {
            return AsyncWait::TimedOut;
        }
        let me = Arc::new(Waiter { notified: AtomicBool::new(false), cond: Condvar::new(), wake: Some(wake) });
        lists.entry(index).or_default().push_back(me.clone());
        AsyncWait::Pending(me)
    }

    /// Takes an asynchronous waiter whose time is up off its list: true if
    /// it was still waiting (it timed out), false if a notify came first.
    pub fn cancel_wait(&self, index: usize, waiter: &Arc<Waiter>) -> bool {
        let mut lists = self.lists();
        if waiter.is_notified() {
            return false;
        }
        if let Some(list) = lists.get_mut(&index) {
            list.retain(|w| !Arc::ptr_eq(w, waiter));
            if list.is_empty() {
                lists.remove(&index);
            }
        }
        true
    }

    /// `Atomics.notify` / `memory.atomic.notify`: wakes up to `count` of
    /// the agents waiting at byte `index`, oldest first; how many woke.
    pub fn notify(&self, index: usize, count: usize) -> usize {
        let mut lists = self.lists();
        let Some(list) = lists.get_mut(&index) else { return 0 };
        let mut n = 0;
        let mut woken = Vec::new();
        while n < count {
            let Some(w) = list.pop_front() else { break };
            w.notified.store(true, Ordering::SeqCst);
            w.cond.notify_one();
            if let Some(wake) = &w.wake {
                woken.push(wake.clone());
            }
            n += 1;
        }
        if list.is_empty() {
            lists.remove(&index);
        }
        drop(lists);
        for wake in woken {
            wake();
        }
        n
    }

    /// How many agents wait at byte `index` (for tests).
    pub fn waiting(&self, index: usize) -> usize {
        self.lists().get(&index).map_or(0, VecDeque::len)
    }
}

impl Drop for SharedMemory {
    fn drop(&mut self) {
        os::release(self.base, self.reserved);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grows_in_place_and_zero_fills() {
        let m = SharedMemory::new(10, Some(100_000)).unwrap();
        assert!(m.write(0, &[1, 2, 3]));
        let p = m.as_ptr();
        assert!(!m.write(9, &[1, 2]));
        assert!(m.grow(90_000));
        assert_eq!(m.as_ptr(), p);
        assert_eq!(m.read_vec(0, 4).unwrap(), [1, 2, 3, 0]);
        assert_eq!(m.read_vec(89_990, 10).unwrap(), [0; 10]);
        assert!(!m.grow(100_001));
        assert!(!m.grow(5));
        let fixed = SharedMemory::new(8, None).unwrap();
        assert!(!fixed.grow(16));
    }

    #[test]
    fn atomics_across_threads() {
        let m = SharedMemory::new(64, None).unwrap();
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let m = m.clone();
                std::thread::spawn(move || {
                    for _ in 0..10_000 {
                        m.rmw(8, 4, Rmw::Add, 1).unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(m.load(8, 4), Some(40_000));
        assert_eq!(m.compare_exchange(8, 4, 40_000, 7), Some(40_000));
        assert_eq!(m.load(8, 4), Some(7));
        assert_eq!(m.load(9, 4), None);
    }

    #[test]
    fn wait_and_notify() {
        let m = SharedMemory::new(16, None).unwrap();
        assert_eq!(m.wait(0, |m| m.load(0, 4) == Some(1), None, None), WaitResult::NotEqual);
        assert_eq!(m.wait(0, |m| m.load(0, 4) == Some(0), Some(Duration::from_millis(10)), None), WaitResult::TimedOut);
        let m2 = m.clone();
        let t = std::thread::spawn(move || m2.wait(0, |m| m.load(0, 4) == Some(0), None, None));
        while m.waiting(0) == 0 {
            std::thread::yield_now();
        }
        assert_eq!(m.notify(0, 1), 1);
        assert_eq!(t.join().unwrap(), WaitResult::Ok);
        let flag = Arc::new(AtomicBool::new(false));
        let woke = Arc::new(AtomicBool::new(false));
        let w2 = woke.clone();
        let AsyncWait::Pending(w) = m.wait_async(4, |_| true, false, Arc::new(move || w2.store(true, Ordering::SeqCst))) else { panic!() };
        assert_eq!(m.notify(4, 5), 1);
        assert!(w.is_notified() && woke.load(Ordering::SeqCst));
        assert!(!m.cancel_wait(4, &w));
        flag.store(true, Ordering::SeqCst);
        assert_eq!(m.wait(0, |_| true, None, Some(&flag)), WaitResult::Interrupted);
    }
}
