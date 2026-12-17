//! The interpreter: one loop over a function's instructions. Every frame
//! is a row of slots in one stack: a call puts the callee's frame where
//! the caller left its arguments, so they are the callee's first locals
//! and its results come back in the same place. Calls between functions
//! of modules push a frame and stay in the loop; only a host function that
//! calls back in starts another run.
//!
//! Instructions name the slots they use, relative to the frame (`regs`).
//! The validator made sure that every slot an instruction names is inside
//! its frame, and a frame's slots exist before its function starts, so the
//! slots are read and written without further checks.

use crate::compile::{FuncCode, MemOp};
use crate::instr::{Instr, V, Val, exec_numeric};
use crate::module::{CompositeType, StorageType, ValType};
use crate::store::{ExnInst, Func, GC_ARRAY_TAG, GC_I31_TAG, GC_STRUCT_TAG, GC_TAG_MASK, Host, InstanceIndex, PAGE, Store, Trap};
use std::rc::Rc;

/// Most frames one run may have.
const MAX_FRAMES: usize = 20_000;
/// Most slots one run's stack may hold.
const MAX_STACK: usize = 4 << 20;
/// Most runs inside one another (through host functions).
const MAX_DEPTH: u32 = 150;
/// Calls and backward branches between two looks at [`Host::interrupted`].
const TICK: u32 = 1 << 15;

struct Frame {
    code: *const FuncCode,
    inst: *const InstanceIndex,
    func: u32,
    pc: usize,
    fp: usize,
}

struct SuspendedFrame {
    func: u32,
    pc: usize,
    fp: usize,
}

/// A WebAssembly execution suspended on a JSPI `Suspending` import call.
pub struct Suspended {
    stack: Vec<u64>,
    frames: Vec<SuspendedFrame>,
    cur_func: u32,
    pc: usize,
    fp: usize,
    resume_base: usize,
    resume_results: usize,
    is_tail_call: bool,
    direct_host: bool,
}

/// Outcome of a resumable WebAssembly call.
pub enum ExecResult {
    Done(Vec<u64>),
    Suspended(Suspended),
}

pub(crate) fn run(store: &mut Store, host: &mut dyn Host, func: u32, args: &[u64]) -> Result<Vec<u64>, Trap> {
    match run_resumable(store, host, func, args)? {
        ExecResult::Done(v) => Ok(v),
        ExecResult::Suspended(_) => Err(Trap::Suspend),
    }
}

pub(crate) fn run_resumable(store: &mut Store, host: &mut dyn Host, func: u32, args: &[u64]) -> Result<ExecResult, Trap> {
    if store.depth >= MAX_DEPTH {
        return Err(Trap::StackExhausted);
    }
    store.depth += 1;
    let result = run_inner(store, host, func, args);
    store.depth -= 1;
    result
}

pub(crate) fn resume(store: &mut Store, host: &mut dyn Host, suspended: Suspended, outcome: Result<Vec<u64>, Trap>) -> Result<ExecResult, Trap> {
    if suspended.direct_host {
        return outcome.map(ExecResult::Done);
    }
    if store.depth >= MAX_DEPTH {
        return Err(Trap::StackExhausted);
    }
    store.depth += 1;
    let result = resume_inner(store, host, suspended, outcome);
    store.depth -= 1;
    result
}

fn wasm_ptrs(store: &Store, func: u32) -> (*const FuncCode, *const InstanceIndex) {
    match &store.funcs[func as usize].func {
        Func::Wasm { code, inst } => (Rc::as_ptr(code), Rc::as_ptr(inst)),
        Func::Host { .. } => unreachable!("expected Wasm function"),
    }
}

fn resume_inner(store: &mut Store, host: &mut dyn Host, s: Suspended, outcome: Result<Vec<u64>, Trap>) -> Result<ExecResult, Trap> {
    let (code, inst) = wasm_ptrs(store, s.cur_func);
    let frames: Vec<Frame> = s
        .frames
        .into_iter()
        .map(|f| {
            let (code, inst) = wasm_ptrs(store, f.func);
            Frame { code, inst, func: f.func, pc: f.pc, fp: f.fp }
        })
        .collect();
    run_loop(
        store,
        host,
        s.stack,
        frames,
        s.cur_func,
        code,
        inst,
        s.pc,
        s.fp,
        Some((s.resume_base, s.resume_results, s.is_tail_call, outcome)),
    )
}

/// How many slots values of these types take.
fn slots(types: &[crate::ValType]) -> usize {
    types.iter().map(|t| t.slots() as usize).sum()
}

#[allow(unused_assignments, unused_unsafe)]
fn run_inner(store: &mut Store, host: &mut dyn Host, func: u32, args: &[u64]) -> Result<ExecResult, Trap> {
    let (code0, inst0) = match &store.funcs[func as usize].func {
        Func::Wasm { code, inst } => (Rc::as_ptr(code), Rc::as_ptr(inst)),
        Func::Host { id } => {
            let (id, ty) = (*id, store.funcs[func as usize].ty.clone());
            let mut results = vec![0; slots(&ty.results)];
            return match host.call(store, id, &ty, args, &mut results) {
                Ok(()) => Ok(ExecResult::Done(results)),
                Err(Trap::Suspend) => Ok(ExecResult::Suspended(Suspended {
                    stack: Vec::new(),
                    frames: Vec::new(),
                    cur_func: func,
                    pc: 0,
                    fp: 0,
                    resume_base: 0,
                    resume_results: results.len(),
                    is_tail_call: false,
                    direct_host: true,
                })),
                Err(t) => Err(t),
            };
        }
    };
    let mut stack: Vec<u64> = Vec::with_capacity(1024);
    stack.extend_from_slice(args);
    let frames: Vec<Frame> = Vec::with_capacity(64);
    run_loop(store, host, stack, frames, func, code0, inst0, 0, 0, None)
}

#[allow(unused_assignments, unused_unsafe, clippy::too_many_arguments)]
fn run_loop(
    store: &mut Store,
    host: &mut dyn Host,
    mut stack: Vec<u64>,
    mut frames: Vec<Frame>,
    mut cur_func: u32,
    mut code: *const FuncCode,
    mut inst: *const InstanceIndex,
    mut pc: usize,
    mut fp: usize,
    resume_state: Option<(usize, usize, bool, Result<Vec<u64>, Trap>)>,
) -> Result<ExecResult, Trap> {
    // Everything the store holds lives until the store is dropped, and the
    // store is not dropped while it runs: the pointers stay valid.
    let mut regs: *mut u64 = std::ptr::null_mut();
    let mut instrs: *const Instr = std::ptr::null();
    let mut fuel = TICK;
    // Memory 0 of the instance that runs.
    let mut mem_ptr: *mut u8 = std::ptr::null_mut();
    let mut mem_len: u64 = 0;

    macro_rules! c {
        () => {
            unsafe { &*code }
        };
    }
    macro_rules! i {
        () => {
            unsafe { &*inst }
        };
    }
    macro_rules! r {
        ($s:expr) => {
            unsafe { *regs.add($s as usize) }
        };
    }
    macro_rules! w {
        ($s:expr, $v:expr) => {{
            let v = $v;
            unsafe { *regs.add($s as usize) = v };
        }};
    }
    macro_rules! refresh_mem {
        () => {
            match i!().memories.first() {
                Some(&m) => {
                    let d = store.memories[m as usize].bytes();
                    mem_ptr = d.as_mut_ptr();
                    mem_len = d.len() as u64;
                }
                None => {
                    mem_ptr = std::ptr::null_mut();
                    mem_len = 0;
                }
            }
        };
    }
    // Start the function `code` with its frame at `fp`: make room for the
    // frame and clear the locals that are not parameters.
    macro_rules! enter {
        () => {{
            let c = c!();
            let need = fp + c.frame as usize;
            if need > MAX_STACK {
                return Err(Trap::StackExhausted);
            }
            if stack.len() < need {
                stack.resize(need.max(stack.len() * 2).min(MAX_STACK), 0);
            }
            regs = unsafe { stack.as_mut_ptr().add(fp) };
            // The frame fits (above), and locals_end <= frame.
            unsafe { std::ptr::write_bytes(regs.add(c.params as usize), 0, (c.locals_end - c.params) as usize) };
            instrs = c.instrs.as_ptr();
            pc = 0;
        }};
    }
    macro_rules! tick {
        () => {
            fuel -= 1;
            if fuel == 0 {
                fuel = TICK;
                if host.interrupted() {
                    return Err(Trap::Interrupted);
                }
            }
        };
    }
    // Jump to `$t`; a backward jump counts towards the next interrupt check.
    macro_rules! jump {
        ($t:expr) => {{
            let t = $t as usize;
            if t < pc {
                tick!();
            }
            pc = t;
        }};
    }
    // The effective address of an access of `$n` bytes, or a trap.
    macro_rules! ea {
        ($a:expr, $o:expr, $n:expr) => {{
            let ea = r!($a).wrapping_add(u64::from($o));
            if ea < u64::from($o) || mem_len < $n || ea > mem_len - $n {
                // A shared memory may have grown on another thread since
                // the size was last looked at.
                refresh_mem!();
                if ea < u64::from($o) || mem_len < $n || ea > mem_len - $n {
                    return Err(Trap::MemoryOutOfBounds);
                }
            }
            ea as usize
        }};
    }
    macro_rules! load {
        ($d:expr, $a:expr, $o:expr, $t:ty, |$v:ident| $conv:expr) => {{
            let at = ea!($a, $o, size_of::<$t>() as u64);
            let $v = <$t>::from_le_bytes(unsafe { std::ptr::read_unaligned(mem_ptr.add(at) as *const [u8; size_of::<$t>()]) });
            w!($d, $conv);
        }};
    }
    macro_rules! store {
        ($a:expr, $v:expr, $o:expr, $t:ty) => {{
            let at = ea!($a, $o, size_of::<$t>() as u64);
            let v = r!($v) as $t;
            unsafe { std::ptr::write_unaligned(mem_ptr.add(at) as *mut [u8; size_of::<$t>()], v.to_le_bytes()) };
        }};
    }
    // Unwind to a handler that catches exception `$e`, or return Err(Trap::Exception(e)).
    macro_rules! unwind_exn {
        ($e:expr, $skip_cur:expr) => {{
            let e: u32 = $e;
            let mut skip = $skip_cur;
            loop {
                if !skip {
                    if let Some(target) = catch(store, c!(), i!(), (pc - 1) as u32, e, regs) {
                        pc = target as usize;
                        break;
                    }
                }
                skip = false;
                match frames.pop() {
                    Some(f) => {
                        code = f.code;
                        inst = f.inst;
                        cur_func = f.func;
                        pc = f.pc;
                        fp = f.fp;
                        regs = unsafe { stack.as_mut_ptr().add(fp) };
                        instrs = c!().instrs.as_ptr();
                    }
                    None => return Err(Trap::Exception(e)),
                }
            }
            refresh_mem!();
        }};
    }
    // Throw exception `$e`: find the handler that catches it in this frame
    // or the ones that called it, or leave the run.
    macro_rules! throw {
        ($e:expr) => {{
            unwind_exn!($e, false);
            continue;
        }};
    }
    // Call host function `$id` of type `$ty` with the arguments in the
    // slots from `$base` on; its results go there.
    macro_rules! call_host {
        ($id:expr, $ty:expr, $base:expr, $is_tail:expr) => {{
            let ty = $ty;
            let base = $base as usize;
            let np = slots(&ty.params);
            let args: Vec<u64> = (0..np).map(|k| r!(base + k)).collect();
            let nres = slots(&ty.results);
            let mut results = vec![0u64; nres];
            let r = host.call(store, $id, &ty, &args, &mut results);
            refresh_mem!();
            match r {
                Ok(()) => {
                    for (k, v) in results.into_iter().enumerate() {
                        w!(base + k, v);
                    }
                }
                Err(Trap::Suspend) => {
                    let sframes = frames.into_iter().map(|f| SuspendedFrame { func: f.func, pc: f.pc, fp: f.fp }).collect();
                    return Ok(ExecResult::Suspended(Suspended {
                        stack,
                        frames: sframes,
                        cur_func,
                        pc,
                        fp,
                        resume_base: base,
                        resume_results: nres,
                        is_tail_call: $is_tail,
                        direct_host: false,
                    }));
                }
                Err(Trap::Exception(e)) => {
                    unwind_exn!(e, $is_tail);
                    continue;
                }
                Err(t) => return Err(t),
            }
        }};
    }
    // Call the function at address `$addr` with its frame at slot `$base`.
    macro_rules! call {
        ($addr:expr, $base:expr) => {{
            let addr = $addr as usize;
            tick!();
            match &store.funcs[addr].func {
                Func::Wasm { code: callee, inst: ci } => {
                    if frames.len() >= MAX_FRAMES {
                        return Err(Trap::StackExhausted);
                    }
                    let (callee, ci) = (Rc::as_ptr(callee), Rc::as_ptr(ci));
                    frames.push(Frame { code, inst, func: cur_func, pc, fp });
                    fp += $base as usize;
                    let same = std::ptr::eq(ci, inst);
                    code = callee;
                    inst = ci;
                    cur_func = addr as u32;
                    enter!();
                    if !same {
                        refresh_mem!();
                    }
                }
                Func::Host { id } => {
                    let (id, ty) = (*id, store.funcs[addr].ty.clone());
                    call_host!(id, ty, $base, false);
                }
            }
        }};
    }
    // Leave the function with the `$n` slots from `$from` as its results.
    macro_rules! ret {
        ($from:expr, $n:expr) => {{
            let (from, n) = ($from as usize, $n as usize);
            if from != 0 {
                unsafe { std::ptr::copy(regs.add(from), regs, n) };
            }
            match frames.pop() {
                Some(f) => {
                    let same = std::ptr::eq(f.inst, inst);
                    code = f.code;
                    inst = f.inst;
                    cur_func = f.func;
                    pc = f.pc;
                    fp = f.fp;
                    regs = unsafe { stack.as_mut_ptr().add(fp) };
                    instrs = c!().instrs.as_ptr();
                    if !same {
                        refresh_mem!();
                    }
                }
                None => {
                    stack.truncate(n);
                    return Ok(ExecResult::Done(stack));
                }
            }
        }};
    }
    // A tail call: the callee's frame replaces this one.
    macro_rules! tail_call {
        ($addr:expr, $base:expr) => {{
            let addr = $addr as usize;
            tick!();
            let n = slots(&store.funcs[addr].ty.params);
            unsafe { std::ptr::copy(regs.add($base as usize), regs, n) };
            match &store.funcs[addr].func {
                Func::Wasm { code: callee, inst: ci } => {
                    let (callee, ci) = (Rc::as_ptr(callee), Rc::as_ptr(ci));
                    let same = std::ptr::eq(ci, inst);
                    code = callee;
                    inst = ci;
                    cur_func = addr as u32;
                    enter!();
                    if !same {
                        refresh_mem!();
                    }
                }
                Func::Host { id } => {
                    let (id, ty) = (*id, store.funcs[addr].ty.clone());
                    call_host!(id, ty.clone(), 0, true);
                    ret!(0, slots(&ty.results));
                }
            }
        }};
    }
    // The function an indirect call site names, or a trap.
    macro_rules! indirect {
        ($site:expr) => {{
            let site = c!().indirect[$site as usize];
            let i = r!(site.idx);
            let t = &store.tables[i!().tables[site.table as usize] as usize];
            let Some(&r) = usize::try_from(i).ok().and_then(|i| t.elems.get(i)) else {
                return Err(Trap::UndefinedElement);
            };
            if r == 0 {
                return Err(Trap::UninitializedElement);
            }
            let addr = r - 1;
            if !store.is_type_subtype(store.funcs[addr as usize].type_id, i!().types[site.ty as usize]) {
                return Err(Trap::IndirectCallTypeMismatch);
            }
            addr
        }};
    }
    macro_rules! br_cmp {
        ($a:expr, $b:expr, $t:expr, $ty:ty, $op:tt) => {{
            if (r!($a) as $ty) $op (r!($b) as $ty) {
                jump!($t);
            }
        }};
    }

    if let Some((base, nres, is_tail, outcome)) = resume_state {
        regs = unsafe { stack.as_mut_ptr().add(fp) };
        instrs = c!().instrs.as_ptr();
        refresh_mem!();
        match outcome {
            Ok(results) => {
                for (k, v) in results.into_iter().enumerate() {
                    w!(base + k, v);
                }
                if is_tail {
                    ret!(0, nres);
                }
            }
            Err(Trap::Exception(e)) => {
                unwind_exn!(e, is_tail);
            }
            Err(t) => return Err(t),
        }
    } else {
        enter!();
        refresh_mem!();
    }

    loop {
        let instr = unsafe { *instrs.add(pc) };
        pc += 1;
        match instr {
            Instr::Copy { d, s } => w!(d, r!(s)),
            Instr::Const { d, lo, hi } => w!(d, u64::from(lo) | (u64::from(hi) << 32)),
            Instr::I32AddImm { d, a, k } => w!(d, u64::from((r!(a) as u32).wrapping_add(k))),
            Instr::I32AndImm { d, a, k } => w!(d, u64::from(r!(a) as u32 & k)),
            Instr::I32ShlImm { d, a, k } => w!(d, u64::from((r!(a) as u32) << k)),
            Instr::I32ShrSImm { d, a, k } => w!(d, u64::from(((r!(a) as i32) >> k) as u32)),
            Instr::I32ShrUImm { d, a, k } => w!(d, u64::from((r!(a) as u32) >> k)),
            Instr::I64AddImm { d, a, k } => w!(d, r!(a).wrapping_add(k as i32 as i64 as u64)),
            Instr::Jump(t) => jump!(t),
            Instr::JumpIfNz { c, t } => {
                if r!(c) as u32 != 0 {
                    jump!(t);
                }
            }
            Instr::JumpIfZ { c, t } => {
                if r!(c) as u32 == 0 {
                    jump!(t);
                }
            }
            Instr::JumpIfRefNull { c, t } => {
                if r!(c) == 0 {
                    jump!(t);
                }
            }
            Instr::JumpIfRefNonNull { c, t } => {
                if r!(c) != 0 {
                    jump!(t);
                }
            }
            Instr::BrI32Eq { a, b, t } => br_cmp!(a, b, t, u32, ==),
            Instr::BrI32Ne { a, b, t } => br_cmp!(a, b, t, u32, !=),
            Instr::BrI32LtS { a, b, t } => br_cmp!(a, b, t, i32, <),
            Instr::BrI32LtU { a, b, t } => br_cmp!(a, b, t, u32, <),
            Instr::BrI32GtS { a, b, t } => br_cmp!(a, b, t, i32, >),
            Instr::BrI32GtU { a, b, t } => br_cmp!(a, b, t, u32, >),
            Instr::BrI32LeS { a, b, t } => br_cmp!(a, b, t, i32, <=),
            Instr::BrI32LeU { a, b, t } => br_cmp!(a, b, t, u32, <=),
            Instr::BrI32GeS { a, b, t } => br_cmp!(a, b, t, i32, >=),
            Instr::BrI32GeU { a, b, t } => br_cmp!(a, b, t, u32, >=),
            Instr::I32Load { d, a, o } => load!(d, a, o, u32, |v| u64::from(v)),
            Instr::I64Load { d, a, o } => load!(d, a, o, u64, |v| v),
            Instr::F32Load { d, a, o } => load!(d, a, o, u32, |v| u64::from(v)),
            Instr::F64Load { d, a, o } => load!(d, a, o, u64, |v| v),
            Instr::I32Load8S { d, a, o } => load!(d, a, o, i8, |v| v as i32 as u32 as u64),
            Instr::I32Load8U { d, a, o } => load!(d, a, o, u8, |v| u64::from(v)),
            Instr::I32Load16S { d, a, o } => load!(d, a, o, i16, |v| v as i32 as u32 as u64),
            Instr::I32Load16U { d, a, o } => load!(d, a, o, u16, |v| u64::from(v)),
            Instr::I64Load8S { d, a, o } => load!(d, a, o, i8, |v| v as i64 as u64),
            Instr::I64Load8U { d, a, o } => load!(d, a, o, u8, |v| u64::from(v)),
            Instr::I64Load16S { d, a, o } => load!(d, a, o, i16, |v| v as i64 as u64),
            Instr::I64Load16U { d, a, o } => load!(d, a, o, u16, |v| u64::from(v)),
            Instr::I64Load32S { d, a, o } => load!(d, a, o, i32, |v| v as i64 as u64),
            Instr::I64Load32U { d, a, o } => load!(d, a, o, u32, |v| u64::from(v)),
            Instr::V128Load { d, a, o } => {
                let at = ea!(a, o, 16);
                let v = u128::from_le_bytes(unsafe { std::ptr::read_unaligned(mem_ptr.add(at) as *const [u8; 16]) });
                unsafe { V(v).put(regs, d) };
            }
            Instr::I32Store { a, v, o } => store!(a, v, o, u32),
            Instr::I64Store { a, v, o } => store!(a, v, o, u64),
            Instr::I32Store8 { a, v, o } | Instr::I64Store8 { a, v, o } => store!(a, v, o, u8),
            Instr::I32Store16 { a, v, o } | Instr::I64Store16 { a, v, o } => store!(a, v, o, u16),
            Instr::I64Store32 { a, v, o } => store!(a, v, o, u32),
            Instr::V128Store { a, v, o } => {
                let at = ea!(a, o, 16);
                let x = unsafe { V::get(regs, v) };
                unsafe { std::ptr::write_unaligned(mem_ptr.add(at) as *mut [u8; 16], x.0.to_le_bytes()) };
            }
            Instr::Call { f, base } => call!(i!().funcs[f as usize], base),
            Instr::CallIndirect { site, base } => {
                let addr = indirect!(site);
                call!(addr, base);
            }
            Instr::Return { from, n } => ret!(from, n),
            Instr::ReturnCall { f, base } => tail_call!(i!().funcs[f as usize], base),
            Instr::ReturnCallIndirect { site, base } => {
                let addr = indirect!(site);
                tail_call!(addr, base);
            }
            Instr::CallRef { fref, base } => {
                let rf = r!(fref);
                if rf == 0 {
                    return Err(Trap::NullReference);
                }
                call!(rf - 1, base);
            }
            Instr::ReturnCallRef { fref, base } => {
                let rf = r!(fref);
                if rf == 0 {
                    return Err(Trap::NullReference);
                }
                tail_call!(rf - 1, base);
            }
            Instr::Select { d, b, c } => {
                if r!(c) as u32 == 0 {
                    w!(d, r!(b));
                }
            }
            Instr::Select2 { d, b, c } => {
                if r!(c) as u32 == 0 {
                    w!(d, r!(b));
                    w!(d + 1, r!(b + 1));
                }
            }
            Instr::Copy2 { d, s } => {
                w!(d, r!(s));
                w!(d + 1, r!(s + 1));
            }
            Instr::BrTable { c, table, from } => {
                let t = &c!().br_tables[table as usize];
                let i = (r!(c) as u32 as usize).min(t.len() - 1);
                let e = t[i];
                if e.to != from {
                    unsafe { std::ptr::copy(regs.add(from as usize), regs.add(e.to as usize), e.n as usize) };
                }
                jump!(e.target);
            }
            Instr::Unreachable => return Err(Trap::Unreachable),
            Instr::ConstV128 { d, k } => unsafe { V(c!().v128s[k as usize]).put(regs, d) },
            Instr::GlobalGet { d, g } => w!(d, store.globals[i!().globals[g as usize] as usize].value),
            Instr::GlobalSet { s, g } => store.globals[i!().globals[g as usize] as usize].value = r!(s),
            Instr::GlobalGet2 { d, g } => {
                let gl = &store.globals[i!().globals[g as usize] as usize];
                w!(d, gl.value);
                w!(d + 1, gl.hi);
            }
            Instr::GlobalSet2 { s, g } => {
                let gl = &mut store.globals[i!().globals[g as usize] as usize];
                gl.value = r!(s);
                gl.hi = r!(s + 1);
            }
            Instr::TableGet { d, i, t } => {
                let ix = r!(i);
                match usize::try_from(ix).ok().and_then(|ix| store.tables[i!().tables[t as usize] as usize].elems.get(ix)) {
                    Some(&v) => w!(d, v),
                    None => return Err(Trap::TableOutOfBounds),
                }
            }
            Instr::TableSet { i, v, t } => {
                let (ix, v) = (r!(i), r!(v));
                match usize::try_from(ix).ok().and_then(|ix| store.tables[i!().tables[t as usize] as usize].elems.get_mut(ix)) {
                    Some(e) => *e = v,
                    None => return Err(Trap::TableOutOfBounds),
                }
            }
            Instr::MemAccess { x, a, site } => {
                let s = c!().mem_sites[site as usize];
                let m = i!().memories[s.mem as usize] as usize;
                mem_access(store.memories[m].bytes(), regs, x, r!(a), s)?;
            }
            Instr::Atomic { base, site } => {
                let s = c!().mem_sites[site as usize];
                let m = i!().memories[s.mem as usize] as usize;
                atomic(&mut store.memories[m], host, regs, base, s)?;
                // Another agent may have grown a shared memory meanwhile.
                refresh_mem!();
            }
            Instr::AtomicFence => std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst),
            Instr::MemorySize { d, mem } => {
                let m = i!().memories[mem as usize] as usize;
                w!(d, (store.memories[m].len() / PAGE) as u64);
            }
            Instr::MemoryGrow { d, s, mem } => {
                let m = i!().memories[mem as usize];
                let idx64 = store.memories[m as usize].limits.idx64;
                let fail = if idx64 { u64::MAX } else { u64::from(u32::MAX) };
                let old = store.memory_grow(m, r!(s));
                w!(d, old.map_or(fail, u64::from));
                refresh_mem!();
            }
            Instr::MemoryInit { base, seg, mem } => {
                let (dst, src, n) = (r!(base), r!(base + 1), r!(base + 2));
                let dropped = store.instances[i!().id as usize].data_dropped[seg as usize];
                let bytes: &[u8] = if dropped { &[] } else { &i!().module.data[seg as usize].bytes };
                let m = store.memories[i!().memories[mem as usize] as usize].bytes();
                let (Some(from), Some(to)) = (range(src, n, bytes.len()), range(dst, n, m.len())) else {
                    return Err(Trap::MemoryOutOfBounds);
                };
                m[to].copy_from_slice(&bytes[from]);
            }
            Instr::DataDrop(seg) => store.instances[i!().id as usize].data_dropped[seg as usize] = true,
            Instr::MemoryCopy { base, dst, src } => {
                let (d, s, n) = (r!(base), r!(base + 1), r!(base + 2));
                let (dm, sm) = (i!().memories[dst as usize] as usize, i!().memories[src as usize] as usize);
                let (Some(to), Some(from)) = (range(d, n, store.memories[dm].len()), range(s, n, store.memories[sm].len())) else {
                    return Err(Trap::MemoryOutOfBounds);
                };
                if dm == sm {
                    store.memories[dm].bytes().copy_within(from, to.start);
                } else {
                    let bytes = store.memories[sm].bytes()[from].to_vec();
                    store.memories[dm].bytes()[to].copy_from_slice(&bytes);
                }
            }
            Instr::MemoryFill { base, mem } => {
                let (d, v, n) = (r!(base), r!(base + 1) as u8, r!(base + 2));
                let m = store.memories[i!().memories[mem as usize] as usize].bytes();
                let Some(to) = range(d, n, m.len()) else {
                    return Err(Trap::MemoryOutOfBounds);
                };
                m[to].fill(v);
            }
            Instr::TableInit { base, elem, table } => {
                let (d, s, n) = (r!(base), r!(base + 1), r!(base + 2));
                let items = store.instances[i!().id as usize].elems[elem as usize].clone();
                let t = &mut store.tables[i!().tables[table as usize] as usize].elems;
                let (Some(from), Some(to)) = (range(s, n, items.len()), range(d, n, t.len())) else {
                    return Err(Trap::TableOutOfBounds);
                };
                t[to].copy_from_slice(&items[from]);
            }
            Instr::ElemDrop(elem) => store.instances[i!().id as usize].elems[elem as usize] = Rc::new([]),
            Instr::TableCopy { base, dst, src } => {
                let (d, s, n) = (r!(base), r!(base + 1), r!(base + 2));
                let (dt, st) = (i!().tables[dst as usize] as usize, i!().tables[src as usize] as usize);
                let (Some(to), Some(from)) = (range(d, n, store.tables[dt].elems.len()), range(s, n, store.tables[st].elems.len())) else {
                    return Err(Trap::TableOutOfBounds);
                };
                if dt == st {
                    store.tables[dt].elems.copy_within(from, to.start);
                } else {
                    let items = store.tables[st].elems[from].to_vec();
                    store.tables[dt].elems[to].copy_from_slice(&items);
                }
            }
            Instr::TableGrow { base, t } => {
                let (v, n) = (r!(base), r!(base + 1));
                let ta = i!().tables[t as usize];
                let fail = if store.tables[ta as usize].ty.limits.idx64 { u64::MAX } else { u64::from(u32::MAX) };
                let old = store.table_grow(ta, n, v);
                w!(base, old.map_or(fail, u64::from));
            }
            Instr::TableSize { d, t } => w!(d, store.tables[i!().tables[t as usize] as usize].elems.len() as u64),
            Instr::TableFill { base, t } => {
                let (d, v, n) = (r!(base), r!(base + 1), r!(base + 2));
                let elems = &mut store.tables[i!().tables[t as usize] as usize].elems;
                let Some(to) = range(d, n, elems.len()) else {
                    return Err(Trap::TableOutOfBounds);
                };
                elems[to].fill(v);
            }
            Instr::RefIsNull { d, a } => w!(d, u64::from(r!(a) == 0)),
            Instr::RefFunc { d, f } => w!(d, u64::from(i!().funcs[f as usize]) + 1),
            Instr::RefEq { d, a, b } => w!(d, u64::from(r!(a) == r!(b))),
            Instr::RefAsNonNull { d, a } => {
                let v = r!(a);
                if v == 0 {
                    return Err(Trap::NullReference);
                }
                w!(d, v);
            }
            Instr::StructNew { base, ty } => {
                let type_id = i!().types[ty as usize];
                let CompositeType::Struct(field_defs) = store.composite_type(type_id) else {
                    return Err(Trap::Unreachable);
                };
                let mut fields = Vec::with_capacity(field_defs.len());
                let mut slot = base as usize;
                for fd in field_defs {
                    if fd.storage == StorageType::Val(ValType::V128) {
                        fields.push(r!(slot));
                        fields.push(r!(slot + 1));
                        slot += 2;
                    } else {
                        fields.push(mask_field(fd.storage, r!(slot)));
                        slot += 1;
                    }
                }
                let addr = store.alloc_struct(type_id, fields);
                w!(base, GC_STRUCT_TAG | u64::from(addr));
            }
            Instr::StructNewDefault { d, ty } => {
                let type_id = i!().types[ty as usize];
                let CompositeType::Struct(field_defs) = store.composite_type(type_id) else {
                    return Err(Trap::Unreachable);
                };
                let total: usize = field_defs.iter().map(|f| f.storage.unpacked().slots() as usize).sum();
                let addr = store.alloc_struct(type_id, vec![0u64; total]);
                w!(d, GC_STRUCT_TAG | u64::from(addr));
            }
            Instr::StructGet { d, a, off } => {
                let addr = decode_struct(r!(a))?;
                w!(d, store.structs[addr].fields[off as usize]);
            }
            Instr::StructGet2 { d, a, off } => {
                let addr = decode_struct(r!(a))?;
                let s = &store.structs[addr];
                w!(d, s.fields[off as usize]);
                w!(d + 1, s.fields[off as usize + 1]);
            }
            Instr::StructGetS8 { d, a, off } => {
                let addr = decode_struct(r!(a))?;
                let v = store.structs[addr].fields[off as usize];
                w!(d, (v as u8 as i8 as i32 as u32) as u64);
            }
            Instr::StructGetU8 { d, a, off } => {
                let addr = decode_struct(r!(a))?;
                let v = store.structs[addr].fields[off as usize];
                w!(d, u64::from(v as u8));
            }
            Instr::StructGetS16 { d, a, off } => {
                let addr = decode_struct(r!(a))?;
                let v = store.structs[addr].fields[off as usize];
                w!(d, (v as u16 as i16 as i32 as u32) as u64);
            }
            Instr::StructGetU16 { d, a, off } => {
                let addr = decode_struct(r!(a))?;
                let v = store.structs[addr].fields[off as usize];
                w!(d, u64::from(v as u16));
            }
            Instr::StructSet { a, v, off } => {
                let addr = decode_struct(r!(a))?;
                store.structs[addr].fields[off as usize] = r!(v);
            }
            Instr::StructSet2 { a, v, off } => {
                let addr = decode_struct(r!(a))?;
                let s = &mut store.structs[addr];
                s.fields[off as usize] = r!(v);
                s.fields[off as usize + 1] = r!(v + 1);
            }
            Instr::StructSet8 { a, v, off } => {
                let addr = decode_struct(r!(a))?;
                store.structs[addr].fields[off as usize] = r!(v) & 0xff;
            }
            Instr::StructSet16 { a, v, off } => {
                let addr = decode_struct(r!(a))?;
                store.structs[addr].fields[off as usize] = r!(v) & 0xffff;
            }
            Instr::ArrayNewDefault { d, len, ty } => {
                let n = r!(len) as u32 as usize;
                if n > 16_000_000 {
                    return Err(Trap::MemoryOutOfBounds);
                }
                let type_id = i!().types[ty as usize];
                let CompositeType::Array(field) = *store.composite_type(type_id) else {
                    return Err(Trap::Unreachable);
                };
                let stride = if field.storage == StorageType::Val(ValType::V128) { 2 } else { 1 };
                let addr = store.alloc_array(type_id, field, vec![0u64; n * stride]);
                w!(d, GC_ARRAY_TAG | u64::from(addr));
            }
            Instr::ArrayNew { base, ty } => {
                let type_id = i!().types[ty as usize];
                let CompositeType::Array(field) = *store.composite_type(type_id) else {
                    return Err(Trap::Unreachable);
                };
                let stride = if field.storage == StorageType::Val(ValType::V128) { 2 } else { 1 };
                let n = r!(base as usize + stride) as u32 as usize;
                if n > 16_000_000 {
                    return Err(Trap::MemoryOutOfBounds);
                }
                let elems = if stride == 1 {
                    vec![mask_field(field.storage, r!(base)); n]
                } else {
                    let (lo, hi) = (r!(base), r!(base + 1));
                    let mut v = Vec::with_capacity(n * 2);
                    for _ in 0..n {
                        v.push(lo);
                        v.push(hi);
                    }
                    v
                };
                let addr = store.alloc_array(type_id, field, elems);
                w!(base, GC_ARRAY_TAG | u64::from(addr));
            }
            Instr::ArrayNewFixed { base, ty, n } => {
                let type_id = i!().types[ty as usize];
                let CompositeType::Array(field) = *store.composite_type(type_id) else {
                    return Err(Trap::Unreachable);
                };
                let stride = if field.storage == StorageType::Val(ValType::V128) { 2 } else { 1 };
                let n = n as usize;
                let mut elems = Vec::with_capacity(n * stride);
                if stride == 1 {
                    for k in 0..n {
                        elems.push(mask_field(field.storage, r!(base as usize + k)));
                    }
                } else {
                    for k in 0..n {
                        elems.push(r!(base as usize + k * 2));
                        elems.push(r!(base as usize + k * 2 + 1));
                    }
                }
                let addr = store.alloc_array(type_id, field, elems);
                w!(base, GC_ARRAY_TAG | u64::from(addr));
            }
            Instr::ArrayGet { d, a, i } => {
                let addr = decode_array(r!(a))?;
                let idx = r!(i) as u32 as usize;
                let Some(&v) = store.arrays[addr].elems.get(idx) else {
                    return Err(Trap::ArrayOutOfBounds);
                };
                w!(d, v);
            }
            Instr::ArrayGet2 { d, a, i } => {
                let addr = decode_array(r!(a))?;
                let idx = r!(i) as u32 as usize;
                let arr = &store.arrays[addr];
                if idx >= arr.len() {
                    return Err(Trap::ArrayOutOfBounds);
                }
                w!(d, arr.elems[idx * 2]);
                w!(d + 1, arr.elems[idx * 2 + 1]);
            }
            Instr::ArrayGetS8 { d, a, i } => {
                let addr = decode_array(r!(a))?;
                let idx = r!(i) as u32 as usize;
                let Some(&v) = store.arrays[addr].elems.get(idx) else {
                    return Err(Trap::ArrayOutOfBounds);
                };
                w!(d, (v as u8 as i8 as i32 as u32) as u64);
            }
            Instr::ArrayGetU8 { d, a, i } => {
                let addr = decode_array(r!(a))?;
                let idx = r!(i) as u32 as usize;
                let Some(&v) = store.arrays[addr].elems.get(idx) else {
                    return Err(Trap::ArrayOutOfBounds);
                };
                w!(d, u64::from(v as u8));
            }
            Instr::ArrayGetS16 { d, a, i } => {
                let addr = decode_array(r!(a))?;
                let idx = r!(i) as u32 as usize;
                let Some(&v) = store.arrays[addr].elems.get(idx) else {
                    return Err(Trap::ArrayOutOfBounds);
                };
                w!(d, (v as u16 as i16 as i32 as u32) as u64);
            }
            Instr::ArrayGetU16 { d, a, i } => {
                let addr = decode_array(r!(a))?;
                let idx = r!(i) as u32 as usize;
                let Some(&v) = store.arrays[addr].elems.get(idx) else {
                    return Err(Trap::ArrayOutOfBounds);
                };
                w!(d, u64::from(v as u16));
            }
            Instr::ArraySet { a, i, v } => {
                let addr = decode_array(r!(a))?;
                let idx = r!(i) as u32 as usize;
                let val = r!(v);
                let arr = &mut store.arrays[addr];
                let masked = mask_field(arr.elem.storage, val);
                let Some(slot) = arr.elems.get_mut(idx) else {
                    return Err(Trap::ArrayOutOfBounds);
                };
                *slot = masked;
            }
            Instr::ArraySet2 { a, i, v } => {
                let addr = decode_array(r!(a))?;
                let idx = r!(i) as u32 as usize;
                let (lo, hi) = (r!(v), r!(v + 1));
                let arr = &mut store.arrays[addr];
                if idx >= arr.len() {
                    return Err(Trap::ArrayOutOfBounds);
                }
                arr.elems[idx * 2] = lo;
                arr.elems[idx * 2 + 1] = hi;
            }
            Instr::ArrayLen { d, a } => {
                let addr = decode_array(r!(a))?;
                w!(d, store.arrays[addr].len() as u64);
            }
            Instr::ArrayNewData { base, ty, seg } => {
                let offset = r!(base) as u32 as u64;
                let n = r!(base + 1) as u32 as u64;
                if n > 16_000_000 {
                    return Err(Trap::MemoryOutOfBounds);
                }
                let type_id = i!().types[ty as usize];
                let CompositeType::Array(field) = *store.composite_type(type_id) else {
                    return Err(Trap::Unreachable);
                };
                let elem_bytes = storage_byte_size(field.storage);
                let byte_len = n.checked_mul(elem_bytes).ok_or(Trap::MemoryOutOfBounds)?;
                let dropped = store.instances[i!().id as usize].data_dropped[seg as usize];
                let bytes: &[u8] = if dropped { &[] } else { &i!().module.data[seg as usize].bytes };
                let Some(slice) = range(offset, byte_len, bytes.len()) else {
                    return Err(Trap::MemoryOutOfBounds);
                };
                let stride = if field.storage == StorageType::Val(ValType::V128) { 2 } else { 1 };
                let mut elems = vec![0u64; n as usize * stride];
                decode_data_elems(field.storage, &bytes[slice], &mut elems);
                let addr = store.alloc_array(type_id, field, elems);
                w!(base, GC_ARRAY_TAG | u64::from(addr));
            }
            Instr::ArrayNewElem { base, ty, elem } => {
                let offset = r!(base) as u32 as u64;
                let n = r!(base + 1) as u32 as u64;
                if n > 16_000_000 {
                    return Err(Trap::MemoryOutOfBounds);
                }
                let type_id = i!().types[ty as usize];
                let CompositeType::Array(field) = *store.composite_type(type_id) else {
                    return Err(Trap::Unreachable);
                };
                let items = store.instances[i!().id as usize].elems[elem as usize].clone();
                let Some(slice) = range(offset, n, items.len()) else {
                    return Err(Trap::ArrayOutOfBounds);
                };
                let addr = store.alloc_array(type_id, field, items[slice].to_vec());
                w!(base, GC_ARRAY_TAG | u64::from(addr));
            }
            Instr::ArrayFill { base } => {
                let addr = decode_array(r!(base))?;
                let d = r!(base + 1) as u32 as u64;
                let stride = store.arrays[addr].stride;
                let n = r!(base as usize + 2 + stride) as u32 as u64;
                let Some(to) = range(d, n, store.arrays[addr].len()) else {
                    return Err(Trap::ArrayOutOfBounds);
                };
                let arr = &mut store.arrays[addr];
                if stride == 1 {
                    let v = mask_field(arr.elem.storage, r!(base + 2));
                    arr.elems[to].fill(v);
                } else {
                    let (lo, hi) = (r!(base + 2), r!(base + 3));
                    for idx in to {
                        arr.elems[idx * 2] = lo;
                        arr.elems[idx * 2 + 1] = hi;
                    }
                }
            }
            Instr::ArrayCopy { base } => {
                let dst_addr = decode_array(r!(base))?;
                let d = r!(base + 1) as u32 as u64;
                let src_addr = decode_array(r!(base + 2))?;
                let s = r!(base + 3) as u32 as u64;
                let n = r!(base + 4) as u32 as u64;
                let (Some(to), Some(from)) = (range(d, n, store.arrays[dst_addr].len()), range(s, n, store.arrays[src_addr].len())) else {
                    return Err(Trap::ArrayOutOfBounds);
                };
                let stride = store.arrays[dst_addr].stride;
                let from_slots = from.start * stride..from.end * stride;
                let to_slots = to.start * stride..to.end * stride;
                if dst_addr == src_addr {
                    store.arrays[dst_addr].elems.copy_within(from_slots, to_slots.start);
                } else {
                    let tmp = store.arrays[src_addr].elems[from_slots].to_vec();
                    store.arrays[dst_addr].elems[to_slots].copy_from_slice(&tmp);
                }
            }
            Instr::ArrayInitData { base, seg } => {
                let addr = decode_array(r!(base))?;
                let d = r!(base + 1) as u32 as u64;
                let s = r!(base + 2) as u32 as u64;
                let n = r!(base + 3) as u32 as u64;
                let storage = store.arrays[addr].elem.storage;
                let stride = store.arrays[addr].stride;
                let Some(to) = range(d, n, store.arrays[addr].len()) else {
                    return Err(Trap::ArrayOutOfBounds);
                };
                let elem_bytes = storage_byte_size(storage);
                let byte_len = n.checked_mul(elem_bytes).ok_or(Trap::MemoryOutOfBounds)?;
                let dropped = store.instances[i!().id as usize].data_dropped[seg as usize];
                let bytes: &[u8] = if dropped { &[] } else { &i!().module.data[seg as usize].bytes };
                let Some(slice) = range(s, byte_len, bytes.len()) else {
                    return Err(Trap::MemoryOutOfBounds);
                };
                decode_data_elems(storage, &bytes[slice], &mut store.arrays[addr].elems[to.start * stride..to.end * stride]);
            }
            Instr::ArrayInitElem { base, elem } => {
                let addr = decode_array(r!(base))?;
                let d = r!(base + 1) as u32 as u64;
                let s = r!(base + 2) as u32 as u64;
                let n = r!(base + 3) as u32 as u64;
                let items = store.instances[i!().id as usize].elems[elem as usize].clone();
                let (Some(to), Some(from)) = (range(d, n, store.arrays[addr].len()), range(s, n, items.len())) else {
                    return Err(Trap::ArrayOutOfBounds);
                };
                store.arrays[addr].elems[to].copy_from_slice(&items[from]);
            }
            Instr::RefTest { d, a, site } => {
                let cs = c!().casts[site as usize];
                let ok = store.ref_matches(r!(a), cs.nullable, cs.heap, &i!().types);
                w!(d, u64::from(ok));
            }
            Instr::RefCast { d, a, site } => {
                let cs = c!().casts[site as usize];
                let v = r!(a);
                if !store.ref_matches(v, cs.nullable, cs.heap, &i!().types) {
                    return Err(Trap::CastFailure);
                }
                w!(d, v);
            }
            Instr::BrOnCast { a, t, site } => {
                let cs = c!().casts[site as usize];
                if store.ref_matches(r!(a), cs.nullable, cs.heap, &i!().types) {
                    jump!(t);
                }
            }
            Instr::BrOnCastFail { a, t, site } => {
                let cs = c!().casts[site as usize];
                if !store.ref_matches(r!(a), cs.nullable, cs.heap, &i!().types) {
                    jump!(t);
                }
            }
            Instr::RefI31 { d, a } => w!(d, GC_I31_TAG | (r!(a) & 0x7fff_ffff)),
            Instr::I31GetS { d, a } => {
                let v = r!(a);
                if (v & GC_TAG_MASK) != GC_I31_TAG {
                    return Err(Trap::NullReference);
                }
                let s = (((v as u32) << 1) as i32) >> 1;
                w!(d, s as u32 as u64);
            }
            Instr::I31GetU { d, a } => {
                let v = r!(a);
                if (v & GC_TAG_MASK) != GC_I31_TAG {
                    return Err(Trap::NullReference);
                }
                w!(d, v & 0x7fff_ffff);
            }
            Instr::Throw { tag, base } => {
                let addr = i!().tags[tag as usize];
                let n = slots(&store.tags[addr as usize].ty.params);
                let values = (0..n).map(|k| r!(base as usize + k)).collect();
                store.exns.push(ExnInst { tag: addr, values });
                let e = store.exns.len() as u32 - 1;
                throw!(e);
            }
            Instr::ThrowRef { s } => {
                let e = r!(s);
                if e == 0 {
                    return Err(Trap::NullReference);
                }
                throw!((e - 1) as u32);
            }
            Instr::ExtractLane { d, a, l } => {
                let v = unsafe { V::get(regs, a) };
                w!(d, extract_lane(v, l));
            }
            Instr::ReplaceLane { d, b, l } => {
                let v = unsafe { V::get(regs, d) };
                let x = r!(b);
                unsafe { replace_lane(v, l, x).put(regs, d) };
            }
            Instr::Shuffle { d, b, k } => {
                let (x, y) = unsafe { (V::get(regs, d).0.to_le_bytes(), V::get(regs, b).0.to_le_bytes()) };
                let lanes = c!().v128s[k as usize].to_le_bytes();
                let out: [u8; 16] = std::array::from_fn(|n| {
                    let l = lanes[n] as usize;
                    if l < 16 { x[l] } else { y[l - 16] }
                });
                unsafe { V(u128::from_le_bytes(out)).put(regs, d) };
            }
            Instr::Wide { base, op } => {
                let (lo, hi) = match op {
                    19 | 20 => {
                        let a = u128::from(r!(base)) | (u128::from(r!(base + 1)) << 64);
                        let b = u128::from(r!(base + 2)) | (u128::from(r!(base + 3)) << 64);
                        let v = if op == 19 { a.wrapping_add(b) } else { a.wrapping_sub(b) };
                        (v as u64, (v >> 64) as u64)
                    }
                    21 => {
                        let v = i128::from(r!(base) as i64) * i128::from(r!(base + 1) as i64);
                        (v as u64, (v >> 64) as u64)
                    }
                    _ => {
                        let v = u128::from(r!(base)) * u128::from(r!(base + 1));
                        (v as u64, (v >> 64) as u64)
                    }
                };
                w!(base, lo);
                w!(base + 1, hi);
            }
            numeric => exec_numeric(numeric, regs)?,
        }
    }
}

/// The range `at..at + n` if it fits in `len`.
#[inline]
fn range(at: u64, n: u64, len: usize) -> Option<std::ops::Range<usize>> {
    let end = at.checked_add(n)?;
    if end > len as u64 {
        return None;
    }
    Some(at as usize..end as usize)
}

#[inline]
fn decode_array(v: u64) -> Result<usize, Trap> {
    if (v & GC_TAG_MASK) != GC_ARRAY_TAG {
        return Err(Trap::NullReference);
    }
    Ok((v & !GC_TAG_MASK) as usize)
}

#[inline]
fn decode_struct(v: u64) -> Result<usize, Trap> {
    if (v & GC_TAG_MASK) != GC_STRUCT_TAG {
        return Err(Trap::NullReference);
    }
    Ok((v & !GC_TAG_MASK) as usize)
}

fn storage_byte_size(storage: StorageType) -> u64 {
    match storage {
        StorageType::I8 => 1,
        StorageType::I16 => 2,
        StorageType::Val(ValType::I32 | ValType::F32) => 4,
        StorageType::Val(ValType::I64 | ValType::F64) => 8,
        StorageType::Val(ValType::V128) => 16,
        StorageType::Val(_) => 0,
    }
}

fn decode_data_elems(storage: StorageType, bytes: &[u8], out: &mut [u64]) {
    match storage {
        StorageType::I8 => {
            for (k, &b) in bytes.iter().enumerate() {
                out[k] = u64::from(b);
            }
        }
        StorageType::I16 => {
            for (k, c) in bytes.chunks_exact(2).enumerate() {
                out[k] = u64::from(u16::from_le_bytes([c[0], c[1]]));
            }
        }
        StorageType::Val(ValType::I32 | ValType::F32) => {
            for (k, c) in bytes.chunks_exact(4).enumerate() {
                out[k] = u64::from(u32::from_le_bytes(c.try_into().expect("4")));
            }
        }
        StorageType::Val(ValType::I64 | ValType::F64) => {
            for (k, c) in bytes.chunks_exact(8).enumerate() {
                out[k] = u64::from_le_bytes(c.try_into().expect("8"));
            }
        }
        StorageType::Val(ValType::V128) => {
            for (k, c) in bytes.chunks_exact(16).enumerate() {
                out[k * 2] = u64::from_le_bytes(c[0..8].try_into().expect("8"));
                out[k * 2 + 1] = u64::from_le_bytes(c[8..16].try_into().expect("8"));
            }
        }
        StorageType::Val(_) => unreachable!("validated numeric/vector storage"),
    }
}

#[inline]
fn mask_field(storage: StorageType, v: u64) -> u64 {
    match storage {
        StorageType::I8 => v & 0xff,
        StorageType::I16 => v & 0xffff,
        StorageType::Val(ValType::I32 | ValType::F32) => v & 0xffff_ffff,
        StorageType::Val(_) => v,
    }
}

/// The handler of `code` that catches exception `e` thrown at instruction
/// `at`: its payload goes into the frame and the place to go on is given.
#[inline(never)]
fn catch(store: &Store, code: &FuncCode, inst: &InstanceIndex, at: u32, e: u32, regs: *mut u64) -> Option<u32> {
    let exn = &store.exns[e as usize];
    let mut i = code.handlers.len();
    while i > 0 {
        i -= 1;
        let h = &code.handlers[i];
        if at < h.start || at >= h.end {
            continue;
        }
        if let Some(mark) = h.delegate {
            i = (mark as usize).min(i);
            continue;
        }
        for c in &h.catches {
            if matches!(c.kind, 0 | 1 | 4) && inst.tags[c.tag as usize] != exn.tag {
                continue;
            }
            let mut k = c.to as usize;
            let exnref = u64::from(e) + 1;
            if c.kind >= 4 {
                unsafe { *regs.add(k) = exnref };
                k += 1;
            }
            if c.kind < 2 || c.kind == 4 {
                for &v in &exn.values {
                    unsafe { *regs.add(k) = v };
                    k += 1;
                }
            }
            if c.kind == 1 || c.kind == 3 {
                unsafe { *regs.add(k) = exnref };
            }
            return Some(c.target);
        }
    }
    None
}

/// What an `ExtractLane` gives: `l` is the opcode and the lane.
fn extract_lane(v: V, l: u32) -> u64 {
    let lane = (l & 0xff) as usize;
    match l >> 8 {
        21 => v.lanes::<i8, 16>()[lane] as i32 as u32 as u64,
        22 => u64::from(v.lanes::<u8, 16>()[lane]),
        24 => v.lanes::<i16, 8>()[lane] as i32 as u32 as u64,
        25 => u64::from(v.lanes::<u16, 8>()[lane]),
        27 | 31 => u64::from(v.lanes::<u32, 4>()[lane]),
        _ => v.lanes::<u64, 2>()[lane],
    }
}

fn replace_lane(v: V, l: u32, x: u64) -> V {
    let lane = (l & 0xff) as usize;
    match l >> 8 {
        23 => {
            let mut a = v.lanes::<u8, 16>();
            a[lane] = x as u8;
            V::from_lanes(a)
        }
        26 => {
            let mut a = v.lanes::<u16, 8>();
            a[lane] = x as u16;
            V::from_lanes(a)
        }
        28 | 32 => {
            let mut a = v.lanes::<u32, 4>();
            a[lane] = x as u32;
            V::from_lanes(a)
        }
        _ => {
            let mut a = v.lanes::<u64, 2>();
            a[lane] = x;
            V::from_lanes(a)
        }
    }
}

/// An atomic instruction: its operands are in the slots from `base` on
/// (the address first) and its result goes to `base`.
#[inline(never)]
fn atomic(mem: &mut crate::store::Memory, host: &mut dyn Host, regs: *mut u64, base: u32, s: crate::compile::MemSite) -> Result<(), Trap> {
    use slop_shmem::{Rmw, WaitResult};
    let r = |i: u32| unsafe { *regs.add((base + i) as usize) };
    let bytes = match s.op {
        MemOp::AtomicLoad { bytes } | MemOp::AtomicStore { bytes } | MemOp::AtomicRmw { bytes, .. } | MemOp::AtomicCmpxchg { bytes } | MemOp::Wait { bytes } => u64::from(bytes),
        MemOp::Notify => 4,
        _ => return Err(Trap::Unreachable),
    };
    let Some(at) = r(0).checked_add(s.offset).and_then(|a| range(a, bytes, mem.len())) else {
        return Err(Trap::MemoryOutOfBounds);
    };
    let at = at.start;
    if at as u64 % bytes != 0 {
        return Err(Trap::UnalignedAtomic);
    }
    let n = bytes as usize;
    let mask = if n == 8 { u64::MAX } else { (1u64 << (8 * n)) - 1 };
    let out = |v: u64| unsafe { *regs.add(base as usize) = v };
    let shared = mem.shared.clone();
    // The plain path, for a memory no other agent sees.
    let load = |mem: &mut crate::store::Memory| {
        let mut b = [0u8; 8];
        b[..n].copy_from_slice(&mem.bytes()[at..at + n]);
        u64::from_le_bytes(b)
    };
    let store = |mem: &mut crate::store::Memory, v: u64| mem.bytes()[at..at + n].copy_from_slice(&v.to_le_bytes()[..n]);
    match s.op {
        MemOp::AtomicLoad { .. } => out(match &shared {
            Some(b) => b.load(at, n).unwrap_or(0),
            None => load(mem),
        }),
        MemOp::AtomicStore { .. } => match &shared {
            Some(b) => {
                b.store(at, n, r(1) & mask);
            }
            None => store(mem, r(1) & mask),
        },
        MemOp::AtomicRmw { op, .. } => {
            let v = r(1) & mask;
            let rmw = [Rmw::Add, Rmw::Sub, Rmw::And, Rmw::Or, Rmw::Xor, Rmw::Exchange][usize::from(op).min(5)];
            let old = match &shared {
                Some(b) => b.rmw(at, n, rmw, v).unwrap_or(0),
                None => {
                    let old = load(mem);
                    let new = match rmw {
                        Rmw::Add => old.wrapping_add(v),
                        Rmw::Sub => old.wrapping_sub(v),
                        Rmw::And => old & v,
                        Rmw::Or => old | v,
                        Rmw::Xor => old ^ v,
                        Rmw::Exchange => v,
                    };
                    store(mem, new & mask);
                    old
                }
            };
            out(old & mask);
        }
        MemOp::AtomicCmpxchg { .. } => {
            let (expected, replacement) = (r(1) & mask, r(2) & mask);
            let old = match &shared {
                Some(b) => b.compare_exchange(at, n, expected, replacement).unwrap_or(0),
                None => {
                    let old = load(mem);
                    if old == expected {
                        store(mem, replacement);
                    }
                    old
                }
            };
            out(old & mask);
        }
        MemOp::Wait { .. } => {
            let Some(b) = shared else { return Err(Trap::ExpectedSharedMemory) };
            if !host.can_block() {
                return Err(Trap::CannotWait);
            }
            let expected = r(1) & mask;
            let timeout = r(2) as i64;
            let timeout = (timeout >= 0).then(|| std::time::Duration::from_nanos(timeout as u64));
            let flag = host.wait_interrupt();
            let result = b.wait(at, |m| m.load(at, n) == Some(expected), timeout, flag.as_deref());
            out(match result {
                WaitResult::Ok => 0,
                WaitResult::NotEqual => 1,
                WaitResult::TimedOut => 2,
                WaitResult::Interrupted => return Err(Trap::Interrupted),
            });
        }
        MemOp::Notify => {
            let count = r(1) as u32 as usize;
            out(match &shared {
                Some(b) => b.notify(at, count) as u64,
                None => 0,
            });
        }
        _ => return Err(Trap::Unreachable),
    }
    Ok(())
}

/// A memory access through a site: `x` is the slot of the value (loaded
/// or stored), `addr` the address operand.
#[inline(never)]
fn mem_access(mem: &mut [u8], regs: *mut u64, x: u32, addr: u64, s: crate::compile::MemSite) -> Result<(), Trap> {
    let width = match s.op {
        MemOp::Load { bytes, .. } | MemOp::Store { bytes } | MemOp::LoadSplat { bytes } | MemOp::LoadZero { bytes } | MemOp::LoadLane { bytes } | MemOp::StoreLane { bytes } => u64::from(bytes),
        MemOp::V128Load | MemOp::V128Store => 16,
        MemOp::LoadExtend { .. } => 8,
        _ => return Err(Trap::Unreachable),
    };
    let Some(at) = addr.checked_add(s.offset).and_then(|a| range(a, width, mem.len())) else {
        return Err(Trap::MemoryOutOfBounds);
    };
    let bytes = &mut mem[at];
    let le = |b: &[u8]| {
        let mut x = [0u8; 8];
        x[..b.len()].copy_from_slice(b);
        u64::from_le_bytes(x)
    };
    unsafe {
        match s.op {
            MemOp::Load { bytes: n, signed, to64 } => {
                let v = le(bytes);
                let shift = 64 - 8 * u32::from(n);
                let v = if signed { (((v << shift) as i64) >> shift) as u64 } else { v };
                *regs.add(x as usize) = if to64 { v } else { u64::from(v as u32) };
            }
            MemOp::Store { bytes: n } => {
                let v = (*regs.add(x as usize)).to_le_bytes();
                bytes.copy_from_slice(&v[..n as usize]);
            }
            MemOp::V128Load => V(u128::from_le_bytes(bytes[..16].try_into().expect("16"))).put(regs, x),
            MemOp::V128Store => bytes.copy_from_slice(&V::get(regs, x).0.to_le_bytes()),
            MemOp::LoadExtend { bytes: n, signed } => {
                let n = usize::from(n);
                let out = match (n, signed) {
                    (1, true) => V::from_lanes::<i16, 8>(std::array::from_fn(|i| i16::from(bytes[i] as i8))),
                    (1, false) => V::from_lanes::<u16, 8>(std::array::from_fn(|i| u16::from(bytes[i]))),
                    (2, true) => V::from_lanes::<i32, 4>(std::array::from_fn(|i| i32::from(i16::from_le_bytes([bytes[2 * i], bytes[2 * i + 1]])))),
                    (2, false) => V::from_lanes::<u32, 4>(std::array::from_fn(|i| u32::from(u16::from_le_bytes([bytes[2 * i], bytes[2 * i + 1]])))),
                    (_, true) => V::from_lanes::<i64, 2>(std::array::from_fn(|i| i64::from(i32::from_le_bytes(bytes[4 * i..4 * i + 4].try_into().expect("4"))))),
                    (_, false) => V::from_lanes::<u64, 2>(std::array::from_fn(|i| u64::from(u32::from_le_bytes(bytes[4 * i..4 * i + 4].try_into().expect("4"))))),
                };
                out.put(regs, x);
            }
            MemOp::LoadSplat { bytes: n } => {
                let n = usize::from(n);
                let mut out = [0u8; 16];
                for k in 0..16 / n {
                    out[k * n..(k + 1) * n].copy_from_slice(bytes);
                }
                V(u128::from_le_bytes(out)).put(regs, x);
            }
            MemOp::LoadZero { .. } => V(u128::from(le(bytes))).put(regs, x),
            MemOp::LoadLane { bytes: n } => {
                let mut v = V::get(regs, s.v).0.to_le_bytes();
                let (n, l) = (usize::from(n), usize::from(s.lane));
                v[l * n..(l + 1) * n].copy_from_slice(bytes);
                V(u128::from_le_bytes(v)).put(regs, x);
            }
            MemOp::StoreLane { bytes: n } => {
                let v = V::get(regs, s.v).0.to_le_bytes();
                let (n, l) = (usize::from(n), usize::from(s.lane));
                bytes.copy_from_slice(&v[l * n..(l + 1) * n]);
            }
            _ => return Err(Trap::Unreachable),
        }
    }
    Ok(())
}
