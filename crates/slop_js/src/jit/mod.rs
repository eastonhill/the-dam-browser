//! Tier-1 Baseline x86-64 JIT compiler for `slop_js` (zero external dependencies).
//!
//! Controlled by environment variables:
//! - `SLOP_NO_JIT=1`: disable JIT compilation completely (for A/B comparison and debugging).
//! - `SLOP_JIT_THRESHOLD=N`: override function/loop hotness threshold (default: 32; set `1` to stress-test).
//! - `SLOP_DEBUG_JIT=1`: log JIT compilation events to stderr.

pub mod abi;
pub mod baseline;
pub mod helpers;
pub mod mem;
pub mod opt;
pub mod opt_ea;
pub mod opt_fn;
pub mod x64;

use crate::bytecode::FuncProto;
use crate::interp::Runtime;
use crate::jit::mem::CodeBuf;
use std::sync::OnceLock;

/// Compiled machine code for one [`FuncProto`], plus OSR entry offsets and Tier-2 optimized loops.
pub struct CompiledFn {
    pub code: CodeBuf,
    /// Byte offset in `code` of the function entry point (starts at `proto.entry_pc`).
    pub entry_offset: usize,
    /// Sorted list of `(bytecode_pc, byte_offset)` OSR entry points (targets of `Op::Loop`).
    pub osr_entries: Vec<(u32, usize)>,
    /// Tier-2 unboxed optimized loops owned alongside `code` (addresses embedded in Tier-1 stay live!).
    pub opt_loops: Vec<opt::OptLoop>,
    /// Lazily-compiled Tier-2 loops (compiled on first entry when live register values were not yet
    /// initialized at initial `compile_proto` time, e.g. a second loop after an earlier loop).
    pub lazy_opt_loops: std::cell::RefCell<Vec<(u32, Option<opt::OptLoop>)>>,
    /// Optional Tier-2B unboxed numeric function entry (for self-recursion & `PreparedCallback`).
    pub opt_fn: Option<opt_fn::OptFn>,
    /// How entries at the function's start ([0]) and at loop heads ([1]) went:
    /// see [`EntryStats`].
    pub entry_stats: [EntryStats; 2],
}

/// `SLOP_DEBUG_JIT_BAILS`: counts bail-outs by the instruction they happened at.
pub fn bail_stats_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("SLOP_DEBUG_JIT_BAILS").is_some())
}

thread_local! {
    static BAILS: std::cell::RefCell<std::collections::HashMap<String, (u64, u64)>> = Default::default();
}

/// Records a bail-out at `op`; `useless`: before any loop back-edge.
pub fn record_bail(op: &crate::bytecode::Op, useless: bool, at: &str) {
    let name = format!("{op:?}");
    let mut name = name.split(['(', ' ', '{']).next().unwrap_or("").to_string();
    if std::env::var_os("SLOP_DEBUG_JIT_BAILS_AT").is_some() {
        name = format!("{name} in {at}");
    }
    BAILS.with(|b| {
        let mut b = b.borrow_mut();
        let e = b.entry(name).or_default();
        e.0 += 1;
        e.1 += u64::from(useless);
    });
}

/// The bail-outs counted on this thread, most frequent first.
pub fn bail_report() -> String {
    BAILS.with(|b| {
        let mut v: Vec<_> = b.borrow().iter().map(|(k, v)| (k.clone(), *v)).collect();
        v.sort_by(|a, b| b.1.0.cmp(&a.1.0));
        let mut out = String::from("jit bail-outs (count, of which before any back-edge) by instruction:\n");
        for (k, (n, u)) in v.iter().take(40) {
            out.push_str(&format!("{n:10} {u:10}  {k}\n"));
        }
        out
    })
}

/// Entering compiled code costs a context set-up and, when the code bails
/// out to the interpreter, a hand-over back. Code that bails out before
/// taking a single loop back-edge on nearly every entry (an operation or
/// operand type the baseline compiler does not handle comes early in it)
/// is slower than staying in the interpreter, so such an entry is turned off.
#[derive(Default)]
pub struct EntryStats {
    entries: std::cell::Cell<u32>,
    useless: std::cell::Cell<u32>,
    pub off: std::cell::Cell<bool>,
}

impl EntryStats {
    /// Entries looked at before deciding.
    const WINDOW: u32 = 64;

    /// Records an entry; `useless`: it bailed out without a back-edge.
    #[inline]
    pub fn record(&self, useless: bool) {
        let e = self.entries.get() + 1;
        let u = self.useless.get() + u32::from(useless);
        if e >= Self::WINDOW {
            if u * 8 >= e * 7 {
                self.off.set(true);
            }
            self.entries.set(0);
            self.useless.set(0);
        } else {
            self.entries.set(e);
            self.useless.set(u);
        }
    }
}

impl CompiledFn {
    #[inline(always)]
    pub fn entry_fn(&self) -> abi::JitEntryFn {
        // SAFETY: `entry_offset` was produced by `baseline::compile` inside `self.code`.
        unsafe { std::mem::transmute(self.code.entry_at(self.entry_offset)) }
    }

    #[inline(always)]
    pub fn osr_fn(&self, pc: u32) -> Option<abi::JitEntryFn> {
        let i = self.osr_entries.binary_search_by_key(&pc, |&(p, _)| p).ok()?;
        let off = self.osr_entries[i].1;
        // SAFETY: `off` was produced by `baseline::compile` inside `self.code`.
        Some(unsafe { std::mem::transmute(self.code.entry_at(off)) })
    }
}

/// Cached per-`FuncProto` JIT compilation state.
#[derive(Default)]
pub enum JitState {
    /// Not yet compiled; waiting for `hotness` to reach threshold.
    #[default]
    Uncompiled,
    /// Successfully compiled into W^X native code.
    Compiled(CompiledFn),
    /// Ineligible or W^X allocation was refused by the OS; stay in interpreter.
    Failed,
}

#[derive(Copy, Clone)]
pub struct JitConfig {
    pub enabled: bool,
    pub threshold: u32,
    pub debug: bool,
}

static CONFIG: OnceLock<JitConfig> = OnceLock::new();

/// An in-process override of the environment's JIT settings: 0 = none, else
/// bit 63 set, bit 0 = enabled, bits 1..33 = threshold. The differential
/// fuzzer (`fuzz/fuzzilli`) runs every program once with the JIT off and once
/// with it compiling everything, in the same process.
static OVERRIDE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Overrides `SLOP_NO_JIT` / `SLOP_JIT_THRESHOLD` for code compiled from now
/// on (`None` returns to the environment's settings). Meant for testing:
/// functions already compiled keep their machine code, so switch between
/// runtimes, not in the middle of one.
pub fn set_config_override(c: Option<(bool, u32)>) {
    let v = c.map_or(0, |(enabled, threshold)| 1 << 63 | u64::from(threshold.max(1)) << 1 | u64::from(enabled));
    OVERRIDE.store(v, std::sync::atomic::Ordering::Relaxed);
}

#[inline(always)]
pub fn config() -> JitConfig {
    let o = OVERRIDE.load(std::sync::atomic::Ordering::Relaxed);
    if o != 0 {
        let base = env_config();
        return JitConfig { enabled: o & 1 != 0, threshold: (o >> 1) as u32, debug: base.debug };
    }
    env_config()
}

#[inline(always)]
fn env_config() -> JitConfig {
    *CONFIG.get_or_init(|| {
        let disabled = std::env::var_os("SLOP_NO_JIT").is_some_and(|v| !v.is_empty() && v != "0");
        let threshold = std::env::var("SLOP_JIT_THRESHOLD")
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|&n| n >= 1)
            .unwrap_or(32);
        let debug = std::env::var_os("SLOP_DEBUG_JIT").is_some_and(|v| !v.is_empty() && v != "0");
        JitConfig { enabled: !disabled, threshold, debug }
    })
}

/// Compiles `proto` with Tier-2 loop optimizer (for eligible hot loops) + Tier-1 baseline compiler.
pub fn compile_proto(proto: &FuncProto, rt: &Runtime, reg_base: usize) -> JitState {
    if !config().enabled {
        return JitState::Failed;
    }
    let opt_loops = opt::compile_loops(proto, rt, reg_base);
    let opt_fn = opt_fn::compile(proto);
    match baseline::compile(proto, opt_loops, opt_fn) {
        Some(compiled) => {
            if config().debug {
                eprintln!(
                    "[jit] compiled {} ops -> {} bytes ({} OSR entries, {} Tier-2 loops)",
                    proto.ops.len(),
                    compiled.code.len(),
                    compiled.osr_entries.len(),
                    compiled.opt_loops.len()
                );
            }
            JitState::Compiled(compiled)
        }
        None => JitState::Failed,
    }
}
