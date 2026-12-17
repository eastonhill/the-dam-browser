//! The process's memory allocator (Windows). Small blocks, up to 512 bytes,
//! come from per-thread free lists by size class; bigger ones from the
//! system heap. Parsing and compiling page scripts makes a heap allocation
//! for every few bytes of source (AST nodes, vectors, strings), and the
//! system heap took about 40% of that time.
//!
//! A thread keeps the blocks it frees, whoever allocated them, for its next
//! allocations of that size. Lists past [`KEEP`] blocks, and all of a
//! thread's lists when it exits (a fiber-local storage callback), go to a
//! shared pool backed by 64 KiB `VirtualAlloc`-aligned slabs (one size class
//! per slab). When every block in a slab has been returned, the slab is
//! released back to Windows with `VirtualFree` so temporary bursts (JS/CSS
//! parsing, DOM snapshots, GC cycles) do not permanently inflate RSS.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

const GRAIN: usize = 16;
const MAX_SMALL: usize = 512;
const CLASSES: usize = MAX_SMALL / GRAIN;
/// Free blocks a thread keeps per class before handing half to the pool.
const KEEP: usize = 512;
/// Blocks a thread takes from the pool at a time.
const BATCH: usize = 64;
/// Windows `VirtualAlloc` granularity (64 KiB): guarantees every slab base is
/// aligned to `SLAB_SIZE`, so any block pointer maps to its `SlabHeader` in
/// O(1) via `ptr & !(SLAB_SIZE - 1)`.
const SLAB_SIZE: usize = 64 * 1024;
const SLAB_MASK: usize = !(SLAB_SIZE - 1);
/// Maximum empty slabs kept cached per size class before `VirtualFree`
/// (at most 4 * 64 KiB * 32 classes = 8 MiB total, avoiding syscall churn on
/// rapid create/destroy bursts while still reclaiming large spikes).
const MAX_EMPTY_SLABS_PER_CLASS: usize = 4;

const MEM_COMMIT: u32 = 0x1000;
const MEM_RESERVE: u32 = 0x2000;
const MEM_RELEASE: u32 = 0x8000;
const PAGE_READWRITE: u32 = 0x04;

/// Total bytes currently reserved/committed in live 64 KiB slabs.
static SLAB_BYTES: AtomicUsize = AtomicUsize::new(0);
/// Free bytes currently sitting inside the shared pool (partial + empty slabs).
static POOLED_FREE_BYTES: AtomicUsize = AtomicUsize::new(0);

/// `(slab_bytes, pooled_free_bytes)` for `/memory` diagnostics.
pub(crate) fn stats() -> (usize, usize) {
    (SLAB_BYTES.load(Ordering::Relaxed), POOLED_FREE_BYTES.load(Ordering::Relaxed))
}

/// The size class of a layout this allocator serves, if any.
#[inline]
fn class_of(size: usize, align: usize) -> Option<usize> {
    (size <= MAX_SMALL && align <= GRAIN).then(|| size.max(1).div_ceil(GRAIN) - 1)
}

#[inline]
fn class_size(class: usize) -> usize {
    (class + 1) * GRAIN
}

/// A free block: its first word links to the next one.
struct Block {
    next: *mut Block,
}

/// A linked list of free blocks (used in per-thread caches).
#[derive(Clone, Copy)]
struct List {
    head: *mut Block,
    len: usize,
}

impl List {
    const EMPTY: List = List { head: null_mut(), len: 0 };

    /// Takes the first `n` blocks (at most `len`) off as a list of their own.
    ///
    /// # Safety
    /// The list's links must be valid.
    unsafe fn split_off_front(&mut self, n: usize) -> List {
        let n = n.min(self.len);
        if n == 0 {
            return List::EMPTY;
        }
        let head = self.head;
        let mut last = head;
        for _ in 1..n {
            last = unsafe { (*last).next };
        }
        self.head = unsafe { (*last).next };
        self.len -= n;
        unsafe { (*last).next = null_mut() };
        List { head, len: n }
    }
}

/// Header at offset 0 of every 64 KiB slab.
#[repr(C, align(16))]
struct SlabHeader {
    class: usize,
    /// Blocks currently checked out from this slab (live OR in a thread cache).
    in_use: usize,
    /// Total number of blocks carved in this slab.
    capacity: usize,
    /// Free blocks owned by `POOL` within this slab.
    free_head: *mut Block,
    free_len: usize,
    /// Doubly-linked list links for `Pool::partial[class]` (or singly-linked
    /// via `next` when stored in `Pool::empty[class]`).
    next: *mut SlabHeader,
    prev: *mut SlabHeader,
    on_partial: bool,
}

const HEADER_BYTES: usize = {
    let sz = std::mem::size_of::<SlabHeader>();
    sz.div_ceil(GRAIN) * GRAIN
};

/// Free slabs shared by all threads, organized per size class.
struct Pool {
    /// Doubly-linked list of slabs with `0 < free_len < capacity` (or newly
    /// allocated slabs currently being dispensed).
    partial: [*mut SlabHeader; CLASSES],
    /// Singly-linked cache of completely empty slabs (`in_use == 0`), capped
    /// at [`MAX_EMPTY_SLABS_PER_CLASS`] per class.
    empty: [*mut SlabHeader; CLASSES],
    empty_count: [usize; CLASSES],
}

// SAFETY: slabs in `Pool` are accessed exclusively under `POOL`'s mutex.
unsafe impl Send for Pool {}

static POOL: Mutex<Pool> = Mutex::new(Pool {
    partial: [null_mut(); CLASSES],
    empty: [null_mut(); CLASSES],
    empty_count: [0; CLASSES],
});

fn pool() -> std::sync::MutexGuard<'static, Pool> {
    // Nothing panics while holding it, but never let poisoning stop allocation.
    POOL.lock().unwrap_or_else(|e| e.into_inner())
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn FlsAlloc(callback: Option<unsafe extern "system" fn(*mut c_void)>) -> u32;
    fn FlsFree(index: u32) -> i32;
    fn FlsSetValue(index: u32, value: *mut c_void) -> i32;
    fn VirtualAlloc(addr: *mut c_void, size: usize, alloc_type: u32, protect: u32) -> *mut c_void;
    fn VirtualFree(addr: *mut c_void, size: usize, free_type: u32) -> i32;
}

impl Pool {
    /// Allocate and initialize a fresh 64 KiB slab for `class`.
    unsafe fn alloc_slab(class: usize) -> *mut SlabHeader {
        let raw = unsafe { VirtualAlloc(null_mut(), SLAB_SIZE, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) };
        if raw.is_null() {
            return null_mut();
        }
        debug_assert_eq!(raw as usize & (SLAB_SIZE - 1), 0, "VirtualAlloc must be 64 KiB aligned");
        let base = raw as *mut u8;
        let slab = raw as *mut SlabHeader;
        let block_size = class_size(class);
        let capacity = (SLAB_SIZE - HEADER_BYTES) / block_size;
        let mut head: *mut Block = null_mut();
        // Link blocks in reverse so sequential allocations walk forward in memory.
        for i in (0..capacity).rev() {
            let b = unsafe { base.add(HEADER_BYTES + i * block_size) as *mut Block };
            unsafe { (*b).next = head };
            head = b;
        }
        unsafe {
            slab.write(SlabHeader {
                class,
                in_use: 0,
                capacity,
                free_head: head,
                free_len: capacity,
                next: null_mut(),
                prev: null_mut(),
                on_partial: false,
            });
        }
        SLAB_BYTES.fetch_add(SLAB_SIZE, Ordering::Relaxed);
        POOLED_FREE_BYTES.fetch_add(capacity * block_size, Ordering::Relaxed);
        slab
    }

    #[inline]
    unsafe fn push_partial(&mut self, class: usize, slab: *mut SlabHeader) {
        debug_assert!(unsafe { !(*slab).on_partial });
        let head = self.partial[class];
        unsafe {
            (*slab).prev = null_mut();
            (*slab).next = head;
            (*slab).on_partial = true;
            if !head.is_null() {
                (*head).prev = slab;
            }
        }
        self.partial[class] = slab;
    }

    #[inline]
    unsafe fn remove_partial(&mut self, class: usize, slab: *mut SlabHeader) {
        if unsafe { !(*slab).on_partial } {
            return;
        }
        unsafe {
            let prev = (*slab).prev;
            let next = (*slab).next;
            if !prev.is_null() {
                (*prev).next = next;
            } else {
                self.partial[class] = next;
            }
            if !next.is_null() {
                (*next).prev = prev;
            }
            (*slab).prev = null_mut();
            (*slab).next = null_mut();
            (*slab).on_partial = false;
        }
    }

    /// Up to `BATCH` free blocks of `class` from partial/empty slabs or a fresh slab.
    fn take(&mut self, class: usize) -> List {
        let block_size = class_size(class);
        let mut out = List::EMPTY;
        while out.len < BATCH {
            let mut slab = self.partial[class];
            if slab.is_null() {
                // Reuse a cached empty slab first, else request a fresh 64 KiB slab from Windows.
                if !self.empty[class].is_null() {
                    slab = self.empty[class];
                    self.empty[class] = unsafe { (*slab).next };
                    self.empty_count[class] -= 1;
                    unsafe {
                        (*slab).next = null_mut();
                        (*slab).prev = null_mut();
                        self.push_partial(class, slab);
                    }
                } else {
                    slab = unsafe { Self::alloc_slab(class) };
                    if slab.is_null() {
                        break;
                    }
                    unsafe { self.push_partial(class, slab) };
                }
            }
            let want = BATCH - out.len;
            let mut taken = 0usize;
            while taken < want {
                let b = unsafe { (*slab).free_head };
                if b.is_null() {
                    break;
                }
                unsafe {
                    (*slab).free_head = (*b).next;
                    (*slab).free_len -= 1;
                    (*slab).in_use += 1;
                    (*b).next = out.head;
                }
                out.head = b;
                out.len += 1;
                taken += 1;
            }
            if taken > 0 {
                POOLED_FREE_BYTES.fetch_sub(taken * block_size, Ordering::Relaxed);
            }
            if unsafe { (*slab).free_len == 0 } {
                unsafe { self.remove_partial(class, slab) };
            }
        }
        out
    }

    /// Return a list of blocks belonging to `class` back to their slabs,
    /// releasing empty slabs past [`MAX_EMPTY_SLABS_PER_CLASS`] to Windows.
    unsafe fn return_list(&mut self, class: usize, list: List) {
        if list.len == 0 {
            return;
        }
        let block_size = class_size(class);
        let mut cur = list.head;
        let mut returned = 0usize;
        while !cur.is_null() {
            let next = unsafe { (*cur).next };
            let slab = (cur as usize & SLAB_MASK) as *mut SlabHeader;
            unsafe {
                debug_assert_eq!((*slab).class, class);
                (*cur).next = (*slab).free_head;
                (*slab).free_head = cur;
                (*slab).free_len += 1;
                (*slab).in_use -= 1;
                returned += 1;

                if (*slab).in_use == 0 {
                    // Entire slab is now free: unlink from partial and either
                    // cache one spare or immediately return it to Windows.
                    self.remove_partial(class, slab);
                    if self.empty_count[class] < MAX_EMPTY_SLABS_PER_CLASS {
                        (*slab).next = self.empty[class];
                        (*slab).prev = null_mut();
                        self.empty[class] = slab;
                        self.empty_count[class] += 1;
                    } else {
                        let freed_bytes = (*slab).capacity * block_size;
                        // Account for blocks returned so far before subtracting full slab capacity.
                        POOLED_FREE_BYTES.fetch_add(returned * block_size, Ordering::Relaxed);
                        returned = 0;
                        POOLED_FREE_BYTES.fetch_sub(freed_bytes, Ordering::Relaxed);
                        SLAB_BYTES.fetch_sub(SLAB_SIZE, Ordering::Relaxed);
                        let ok = VirtualFree(slab as *mut c_void, 0, MEM_RELEASE);
                        debug_assert_ne!(ok, 0);
                    }
                } else if !(*slab).on_partial {
                    self.push_partial(class, slab);
                }
            }
            cur = next;
        }
        if returned > 0 {
            POOLED_FREE_BYTES.fetch_add(returned * block_size, Ordering::Relaxed);
        }
    }
}

/// A thread's free lists.
struct Cache {
    lists: UnsafeCell<[List; CLASSES]>,
    /// Its exit callback is armed.
    armed: std::cell::Cell<bool>,
}

thread_local! {
    static CACHE: Cache = const { Cache { lists: UnsafeCell::new([List::EMPTY; CLASSES]), armed: std::cell::Cell::new(false) } };
}

const FLS_OUT_OF_INDEXES: u32 = u32::MAX;
/// The fiber-local slot whose callback flushes an exiting thread's lists (+1; 0 = none yet).
static FLS_INDEX: AtomicU32 = AtomicU32::new(0);

/// Thread exit: its free lists go to the pool (and empty slabs go back to Windows).
unsafe extern "system" fn flush(cache: *mut c_void) {
    if cache.is_null() {
        return;
    }
    let cache = unsafe { &*(cache as *const Cache) };
    let lists = unsafe { &mut *cache.lists.get() };
    let mut pool = pool();
    for (class, list) in lists.iter_mut().enumerate() {
        if list.len > 0 {
            let taken = *list;
            *list = List::EMPTY;
            unsafe { pool.return_list(class, taken) };
        }
    }
    cache.armed.set(false);
}

/// Makes sure the thread's lists are flushed when it exits.
#[cold]
fn arm(cache: &Cache) {
    let mut index = FLS_INDEX.load(Ordering::Acquire);
    if index == 0 {
        let fresh = unsafe { FlsAlloc(Some(flush)) };
        if fresh == FLS_OUT_OF_INDEXES {
            return;
        }
        index = match FLS_INDEX.compare_exchange(0, fresh + 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => fresh + 1,
            Err(other) => {
                unsafe { FlsFree(fresh) };
                other
            }
        };
    }
    if unsafe { FlsSetValue(index - 1, cache as *const Cache as *mut c_void) } != 0 {
        cache.armed.set(true);
    }
}

pub struct Alloc;

impl Alloc {
    #[inline]
    fn small_alloc(class: usize) -> *mut u8 {
        CACHE.with(|cache| {
            // SAFETY: only this thread touches its lists (the exit callback
            // runs on it too, after its last use here).
            let list = unsafe { &mut (*cache.lists.get())[class] };
            if list.head.is_null() {
                if !cache.armed.get() {
                    arm(cache);
                }
                *list = pool().take(class);
                if list.head.is_null() {
                    return null_mut();
                }
            }
            let block = list.head;
            list.head = unsafe { (*block).next };
            list.len -= 1;
            block as *mut u8
        })
    }

    #[inline]
    fn small_free(ptr: *mut u8, class: usize) {
        CACHE.with(|cache| {
            let list = unsafe { &mut (*cache.lists.get())[class] };
            let block = ptr as *mut Block;
            unsafe { (*block).next = list.head };
            list.head = block;
            list.len += 1;
            if list.len > KEEP {
                let spare = unsafe { list.split_off_front(KEEP / 2) };
                unsafe { pool().return_list(class, spare) };
            } else if !cache.armed.get() {
                arm(cache);
            }
        })
    }
}

unsafe impl GlobalAlloc for Alloc {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        match class_of(layout.size(), layout.align()) {
            Some(class) => Self::small_alloc(class),
            None => unsafe { System.alloc(layout) },
        }
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        match class_of(layout.size(), layout.align()) {
            Some(class) => Self::small_free(ptr, class),
            None => unsafe { System.dealloc(ptr, layout) },
        }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        match class_of(layout.size(), layout.align()) {
            Some(class) => {
                let p = Self::small_alloc(class);
                if !p.is_null() {
                    unsafe { p.write_bytes(0, layout.size()) };
                }
                p
            }
            None => unsafe { System.alloc_zeroed(layout) },
        }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let old = class_of(layout.size(), layout.align());
        let new = class_of(new_size, layout.align());
        match (old, new) {
            (None, None) => unsafe { System.realloc(ptr, layout, new_size) },
            (Some(a), Some(b)) if a == b => ptr,
            _ => {
                // SAFETY: the caller guarantees new_size is valid for this alignment.
                let fresh = unsafe { self.alloc(Layout::from_size_align_unchecked(new_size, layout.align())) };
                if !fresh.is_null() {
                    unsafe { std::ptr::copy_nonoverlapping(ptr, fresh, layout.size().min(new_size)) };
                    unsafe { self.dealloc(ptr, layout) };
                }
                fresh
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_classes() {
        assert_eq!(class_of(0, 1), Some(0));
        assert_eq!(class_of(16, 8), Some(0));
        assert_eq!(class_of(17, 8), Some(1));
        assert_eq!(class_of(512, 16), Some(CLASSES - 1));
        assert_eq!(class_of(513, 8), None);
        assert_eq!(class_of(64, 32), None);
        for size in 1..=MAX_SMALL {
            assert!(class_size(class_of(size, 1).unwrap()) >= size);
        }
    }

    /// Blocks allocated on one thread and freed on others, lists overflowing
    /// to the pool and threads exiting with blocks: every block handed out
    /// is distinct, aligned and keeps what was written to it.
    #[test]
    fn blocks_move_between_threads_intact() {
        let a = Alloc;
        let layouts: Vec<Layout> = (1..=40).map(|i| Layout::from_size_align(i * 13 % MAX_SMALL + 1, 8).unwrap()).collect();
        for _ in 0..4 {
            let blocks: Vec<(usize, Layout)> = (0..3000)
                .map(|i| {
                    let l = layouts[i % layouts.len()];
                    let p = unsafe { a.alloc(l) };
                    assert!(!p.is_null() && p as usize % GRAIN == 0);
                    unsafe { p.write_bytes((i % 251) as u8, l.size()) };
                    (p as usize, l)
                })
                .collect();
            let mut addrs: Vec<usize> = blocks.iter().map(|b| b.0).collect();
            addrs.sort_unstable();
            addrs.dedup();
            assert_eq!(addrs.len(), blocks.len(), "a block was handed out twice");
            // Check and free them on other threads (which then exit).
            let chunks: Vec<Vec<(usize, usize, Layout)>> = blocks.chunks(700).map(|c| c.iter().enumerate().map(|(j, b)| (b.0, j, b.1)).collect()).collect();
            let base: Vec<usize> = (0..chunks.len()).map(|k| k * 700).collect();
            std::thread::scope(|s| {
                for (chunk, start) in chunks.into_iter().zip(base) {
                    s.spawn(move || {
                        let a = Alloc;
                        for (p, j, l) in chunk {
                            let want = ((start + j) % 251) as u8;
                            let bytes = unsafe { std::slice::from_raw_parts(p as *const u8, l.size()) };
                            assert!(bytes.iter().all(|&b| b == want), "a block was overwritten");
                            unsafe { a.dealloc(p as *mut u8, l) };
                        }
                        // Allocate a little on the way out, too.
                        let v: Vec<u64> = (0..100).collect();
                        assert_eq!(v.iter().sum::<u64>(), 4950);
                    });
                }
            });
            // The exited threads' blocks went to the pool (some cached, excess released).
            let (slab_bytes, pooled_bytes) = stats();
            assert!(slab_bytes > 0 && pooled_bytes > 0);
        }
    }

    #[test]
    fn empty_slabs_are_returned_to_os() {
        // Allocate ~8 MiB of 256-byte blocks on a worker thread, free them all,
        // and verify slab bytes shrink back down once the thread exits.
        let before = stats().0;
        let peak = std::thread::spawn(|| {
            let a = Alloc;
            let l = Layout::from_size_align(256, 8).unwrap();
            let mut ptrs = Vec::with_capacity(32_768);
            for _ in 0..32_768 {
                let p = unsafe { a.alloc(l) };
                assert!(!p.is_null());
                ptrs.push(p);
            }
            let peak = stats().0;
            for p in ptrs {
                unsafe { a.dealloc(p, l) };
            }
            peak
        })
        .join()
        .unwrap();
        let after = stats().0;
        assert!(peak >= before + 6 * 1024 * 1024, "peak={peak}, before={before}");
        // At least 6 MiB of the 8 MiB burst must have been returned via VirtualFree
        // (parallel test threads in the same binary may hold a few slabs for other classes).
        assert!(
            peak.saturating_sub(after) >= 6 * 1024 * 1024,
            "empty slabs were not returned: before={before}, peak={peak}, after={after}"
        );
    }

    #[test]
    fn realloc_keeps_contents_across_classes() {
        let a = Alloc;
        let mut l = Layout::from_size_align(8, 8).unwrap();
        let mut p = unsafe { a.alloc(l) };
        unsafe { p.write_bytes(7, 8) };
        for size in [12, 40, 300, 512, 600, 5000, 100, 9] {
            p = unsafe { a.realloc(p, l, size) };
            let keep = l.size().min(size).min(8);
            let bytes = unsafe { std::slice::from_raw_parts(p, keep) };
            assert!(bytes.iter().all(|&b| b == 7));
            l = Layout::from_size_align(size, 8).unwrap();
        }
        unsafe { a.dealloc(p, l) };
    }
}
