//! Tier-2B Unboxed Numeric Function Compiler (Self-Recursion + Fast `PreparedCallback`).
//!
//! Compiles pure numeric / boolean-predicate `FuncProto`s (no env, register-only params,
//! `<= 4` params, `<= 8` regs) into a zero-`Frame` native calling convention:
//!
//! ```ignore
//! extern "C" fn(budget: *mut u32, args: *const f64, out: *mut f64) -> u32
//! // Returns: 0 = Number(*out), 1 = Bool(*out != 0.0), 2 = deopt (fall back to interpreter)
//! ```
//!
//! Self-recursive functions (such as `fib(n)`) call an internal x86-64 entry point directly
//! with unboxed `f64` parameters in `xmm6..` and return value in `xmm0`, verifying the
//! self-binding once before entry and bounding recursion depth so deep stacks cleanly fall back.

use crate::bytecode::{FuncProto, Op, REG_FLAG};
use crate::jit::helpers::{jit_js_mod, jit_to_int32, jit_to_uint32};
use crate::jit::mem::CodeBuf;
use crate::jit::x64::{Asm, C_ARG_REGS, Cond, Label, Mem, Reg, Xmm};
use crate::value::Value;

pub type OptFnEntry = unsafe extern "C" fn(budget: *mut u32, args: *mut f64, out: *mut f64) -> u32;

pub const OPT_RET_NUM: u32 = 0;
pub const OPT_RET_BOOL: u32 = 1;
pub const OPT_RET_DEOPT: u32 = 2;
pub const OPT_RET_UNDEF: u32 = 3;

const MAX_SELF_DEPTH: i32 = 200;

/// How a self-recursive `OptFn` resolves its own closure binding (verified once by caller before entry).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum SelfBinding {
    None,
    Local { hops: u16, slot: u16 },
    Global(u32), // ic index into `proto.ics`
}

/// A compiled Tier-2B unboxed numeric function.
pub struct OptFn {
    pub code: CodeBuf,
    pub nparams: usize,
    pub self_binding: SelfBinding,
    /// Optional single captured numeric env variable `(hops, slot)` passed in/out via `args[3]`.
    pub env_slot: Option<(u16, u16)>,
}

impl OptFn {
    #[inline(always)]
    pub fn entry_fn(&self) -> OptFnEntry {
        // SAFETY: byte 0 of `self.code` is the `OptFnEntry` wrapper.
        unsafe { std::mem::transmute(self.code.as_ptr()) }
    }
}

/// Lightweight Copy handle cached inside `PreparedCallback` (valid while `cb.code: Rc<FuncProto>` lives).
#[derive(Copy, Clone)]
pub struct OptFnCall {
    pub entry: OptFnEntry,
    pub nparams: usize,
    pub self_binding: SelfBinding,
    pub env_slot: Option<(u16, u16)>,
}

const REG_POOL: [Xmm; 8] = [
    Xmm::Xmm6,
    Xmm::Xmm7,
    Xmm::Xmm8,
    Xmm::Xmm9,
    Xmm::Xmm10,
    Xmm::Xmm11,
    Xmm::Xmm12,
    Xmm::Xmm13,
];
const ENV_XMM: Xmm = Xmm::Xmm13;
const VSTACK_XMMS: [Xmm; 4] = [Xmm::Xmm0, Xmm::Xmm1, Xmm::Xmm2, Xmm::Xmm3];
const XMM_TMP1: Xmm = Xmm::Xmm4;
const XMM_TMP2: Xmm = Xmm::Xmm5;

#[cfg(windows)]
const FN_SAVED_GPRS: &[Reg] = &[Reg::Rbx, Reg::Rbp, Reg::Rdi, Reg::Rsi, Reg::R12, Reg::R13];
#[cfg(not(windows))]
const FN_SAVED_GPRS: &[Reg] = &[Reg::Rbx, Reg::Rbp, Reg::R12, Reg::R13];

// Stack layout for outer wrapper:
// - `FN_SAVED_GPRS.len()` is even (6 on Win, 4 on SysV) -> after pushes, RSP % 16 == 8.
// - On Windows: reserve 32 (shadow) + 8*16 (128, xmm6..xmm13) + 8 (align) = 168 bytes -> RSP % 16 == 0!
// - On SysV Linux: XMM6..XMM13 are caller-saved, so only 8 bytes alignment is needed -> RSP % 16 == 0!
#[cfg(windows)]
const WRAP_XMM_OFF: i32 = 32;
#[cfg(windows)]
const WRAP_FRAME_BYTES: i32 = 168;
#[cfg(not(windows))]
const WRAP_FRAME_BYTES: i32 = 8;

// Pinned registers inside `self_internal`:
// - `rbx`: `budget: *mut u32` (decremented on each recursive call; deopt when <= 0)
// - `r12`: `depth: i32` (incremented on each recursive call; deopt when >= MAX_SELF_DEPTH)
const R_BUDGET: Reg = Reg::Rbx;
const R_DEPTH: Reg = Reg::R12;

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum SlotTy {
    Num(Xmm),
    /// Boolean value materialized in `Xmm` as `0.0` (false) or `1.0` (true).
    Bool(Xmm),
    Undef,
    SelfCallee,
    SelfThis,
}

enum FnCold {
    ToInt32 {
        label: Label,
        resume: Label,
        src: Xmm,
        dst: Reg,
    },
    ToUint32 {
        label: Label,
        resume: Label,
        src: Xmm,
        dst: Reg,
    },
    ModSlow {
        label: Label,
        resume: Label,
        lhs: Xmm,
        rhs: Xmm,
        dst: Xmm,
    },
}

/// Attempts to compile `proto` into a Tier-2B unboxed numeric function.
pub fn compile(proto: &FuncProto) -> Option<OptFn> {
    if !proto.no_env
        || proto.needs_args
        || proto.is_generator
        || proto.is_async
        || proto.is_class_ctor()
        || proto.eval_code
        || proto.ops.is_empty()
        || proto.ops.len() > 256
    {
        return None;
    }
    let nparams = proto.param_slots.len();
    if nparams == 0 || nparams > 4 || proto.nregs as usize > REG_POOL.len() {
        return None;
    }
    let mut param_regs = [0u16; 4];
    for (i, &s) in proto.param_slots.iter().enumerate() {
        if s & REG_FLAG == 0 {
            return None;
        }
        param_regs[i] = s & !REG_FLAG;
    }
    let start_pc = proto.entry_pc;
    let n_ops = proto.ops.len();
    if start_pc >= n_ops {
        return None;
    }

    // Walk active instructions from `start_pc..n_ops` (skipping fallback tails of fused prefixes).
    let mut active = Vec::new();
    let mut pc = start_pc;
    let mut self_binding = SelfBinding::None;
    let mut env_slot: Option<(u16, u16)> = None;
    while pc < n_ops {
        active.push(pc);
        let op = proto.ops[pc];
        let step = match op {
            Op::CmpRR { .. } | Op::CmpRI { .. } | Op::CmpRK { .. } => {
                if matches!(proto.ops.get(pc + 3), Some(Op::JumpIfNotCmp { .. })) {
                    4
                } else {
                    return None;
                }
            }
            Op::CmpTR { .. } | Op::CmpTI { .. } | Op::CmpTK { .. } => {
                if matches!(proto.ops.get(pc + 2), Some(Op::JumpIfNotCmp { .. })) {
                    3
                } else {
                    return None;
                }
            }
            Op::ArithRR { .. } | Op::ArithRI { .. } | Op::ArithRK { .. } => {
                if !proto.ops.get(pc + 3).is_some_and(|o| is_fast_arith(*o)) {
                    return None;
                }
                if matches!(proto.ops.get(pc + 4), Some(Op::SetReg(_) | Op::SetRegChecked { .. })) {
                    5
                } else {
                    4
                }
            }
            Op::ArithTR { .. } | Op::ArithTI { .. } | Op::ArithTK { .. } => {
                if !proto.ops.get(pc + 2).is_some_and(|o| is_fast_arith(*o)) {
                    return None;
                }
                if matches!(proto.ops.get(pc + 3), Some(Op::SetReg(_) | Op::SetRegChecked { .. })) {
                    4
                } else {
                    3
                }
            }
            Op::GetLocal { hops, slot } | Op::GetLocalChecked { hops, slot, .. } => {
                if matches!(proto.ops.get(pc + 1), Some(Op::Undef)) && env_slot.is_none() {
                    let b = SelfBinding::Local { hops, slot };
                    if self_binding == SelfBinding::None {
                        self_binding = b;
                    } else if self_binding != b {
                        return None;
                    }
                    1
                } else if self_binding == SelfBinding::None
                    && nparams <= 3
                    && (proto.nregs as usize) < REG_POOL.len()
                {
                    if let Some(prev) = env_slot {
                        if prev != (hops, slot) {
                            return None;
                        }
                    } else {
                        env_slot = Some((hops, slot));
                    }
                    1
                } else {
                    return None;
                }
            }
            Op::SetLocal { hops, slot } | Op::SetLocalChecked { hops, slot, .. } => {
                if self_binding != SelfBinding::None || nparams > 3 || (proto.nregs as usize) >= REG_POOL.len() {
                    return None;
                }
                if let Some(prev) = env_slot {
                    if prev != (hops, slot) {
                        return None;
                    }
                } else {
                    env_slot = Some((hops, slot));
                }
                1
            }
            Op::GetGlobal(ic) => {
                if env_slot.is_some() || !matches!(proto.ops.get(pc + 1), Some(Op::Undef)) {
                    return None;
                }
                let b = SelfBinding::Global(ic);
                if self_binding == SelfBinding::None {
                    self_binding = b;
                } else if self_binding != b {
                    return None;
                }
                1
            }
            Op::Call(argc) => {
                if argc as usize != nparams || self_binding == SelfBinding::None {
                    return None;
                }
                1
            }
            Op::Undef => {
                // Allowed as `this` for a self-call, or as unreachable implicit-return tail after `Return`.
                1
            }
            Op::Nop
            | Op::Int(_)
            | Op::Const(_)
            | Op::True
            | Op::False
            | Op::Not
            | Op::Pop
            | Op::Dup
            | Op::GetReg(_)
            | Op::GetRegChecked { .. }
            | Op::SetReg(_)
            | Op::SetRegChecked { .. }
            | Op::IncReg { .. }
            | Op::DecReg { .. }
            | Op::Add
            | Op::Sub
            | Op::Mul
            | Op::Div
            | Op::Mod
            | Op::BitAnd
            | Op::BitOr
            | Op::BitXor
            | Op::Shl
            | Op::Shr
            | Op::UShr
            | Op::Neg
            | Op::BitNot
            | Op::Inc
            | Op::Dec
            | Op::Eq
            | Op::Ne
            | Op::StrictEq
            | Op::StrictNe
            | Op::Lt
            | Op::Gt
            | Op::Le
            | Op::Ge
            | Op::Jump(_)
            | Op::JumpIfFalse(_)
            | Op::JumpIfTrue(_)
            | Op::JumpIfNotCmp { .. }
            | Op::Return => 1,
            _ => return None,
        };
        pc += step;
    }

    // Reject if any `Const` is not a number, or any register read isn't a param or previously initialized.
    for &p in &active {
        if let Op::Const(k) = proto.ops[p] {
            if !matches!(proto.consts.get(k as usize), Some(Value::Number(_))) {
                return None;
            }
        }
    }

    // Dry-run stack simulation over CFG (using BFS from `start_pc`) to verify consistent `vstack`
    // at every reachable `pc` and verify all non-param regs are initialized before use.
    let mut state_at: Vec<Option<Vec<SlotTy>>> = vec![None; active.len()];
    let active_idx = |p: usize| active.binary_search(&p).ok();
    state_at[0] = Some(Vec::new());
    let mut work = vec![0usize];
    let mut has_return = false;

    while let Some(idx) = work.pop() {
        let p = active[idx];
        let mut st = state_at[idx].clone().unwrap();
        let op = proto.ops[p];

        let push_num = |st: &mut Vec<SlotTy>| -> Option<Xmm> {
            let n = st.iter().filter(|s| matches!(s, SlotTy::Num(_) | SlotTy::Bool(_))).count();
            let x = *VSTACK_XMMS.get(n)?;
            st.push(SlotTy::Num(x));
            Some(x)
        };
        let push_bool = |st: &mut Vec<SlotTy>| -> Option<Xmm> {
            let n = st.iter().filter(|s| matches!(s, SlotTy::Num(_) | SlotTy::Bool(_))).count();
            let x = *VSTACK_XMMS.get(n)?;
            st.push(SlotTy::Bool(x));
            Some(x)
        };

        let mut nexts: Vec<usize> = Vec::new();
        match op {
            Op::Nop => {
                if idx + 1 < active.len() {
                    nexts.push(idx + 1);
                }
            }
            Op::Int(_) | Op::Const(_) | Op::GetReg(_) | Op::GetRegChecked { .. } => {
                push_num(&mut st)?;
                if idx + 1 < active.len() {
                    nexts.push(idx + 1);
                }
            }
            Op::True | Op::False => {
                push_bool(&mut st)?;
                if idx + 1 < active.len() {
                    nexts.push(idx + 1);
                }
            }
            Op::Not => {
                match st.pop()? {
                    SlotTy::Num(_) | SlotTy::Bool(_) => {
                        push_bool(&mut st)?;
                    }
                    _ => return None,
                }
                if idx + 1 < active.len() {
                    nexts.push(idx + 1);
                }
            }
            Op::Pop => {
                st.pop()?;
                if idx + 1 < active.len() {
                    nexts.push(idx + 1);
                }
            }
            Op::Dup => {
                match *st.last()? {
                    SlotTy::Num(_) => {
                        push_num(&mut st)?;
                    }
                    SlotTy::Bool(_) => {
                        push_bool(&mut st)?;
                    }
                    _ => return None,
                }
                if idx + 1 < active.len() {
                    nexts.push(idx + 1);
                }
            }
            Op::SetReg(_) | Op::SetRegChecked { .. } => {
                if !matches!(st.pop()?, SlotTy::Num(_)) {
                    return None;
                }
                if idx + 1 < active.len() {
                    nexts.push(idx + 1);
                }
            }
            Op::IncReg { .. } | Op::DecReg { .. } => {
                if idx + 1 < active.len() {
                    nexts.push(idx + 1);
                }
            }
            Op::GetLocal { .. } | Op::GetLocalChecked { .. } => {
                if env_slot.is_some() {
                    push_num(&mut st)?;
                } else {
                    st.push(SlotTy::SelfCallee);
                }
                if idx + 1 < active.len() {
                    nexts.push(idx + 1);
                }
            }
            Op::SetLocal { .. } | Op::SetLocalChecked { .. } => {
                if !matches!(st.pop()?, SlotTy::Num(_)) {
                    return None;
                }
                if idx + 1 < active.len() {
                    nexts.push(idx + 1);
                }
            }
            Op::GetGlobal(_) => {
                st.push(SlotTy::SelfCallee);
                if idx + 1 < active.len() {
                    nexts.push(idx + 1);
                }
            }
            Op::Undef => {
                if matches!(st.last(), Some(SlotTy::SelfCallee)) {
                    st.push(SlotTy::SelfThis);
                } else {
                    st.push(SlotTy::Undef);
                }
                if idx + 1 < active.len() {
                    nexts.push(idx + 1);
                }
            }
            Op::Call(argc) => {
                for _ in 0..argc {
                    if !matches!(st.pop()?, SlotTy::Num(_)) {
                        return None;
                    }
                }
                if !matches!(st.pop()?, SlotTy::SelfThis) || !matches!(st.pop()?, SlotTy::SelfCallee) {
                    return None;
                }
                push_num(&mut st)?;
                if idx + 1 < active.len() {
                    nexts.push(idx + 1);
                }
            }
            Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Mod | Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr | Op::UShr => {
                if !matches!(st.pop()?, SlotTy::Num(_)) || !matches!(st.pop()?, SlotTy::Num(_)) {
                    return None;
                }
                push_num(&mut st)?;
                if idx + 1 < active.len() {
                    nexts.push(idx + 1);
                }
            }
            Op::Eq | Op::Ne | Op::StrictEq | Op::StrictNe | Op::Lt | Op::Gt | Op::Le | Op::Ge => {
                if !matches!(st.pop()?, SlotTy::Num(_)) || !matches!(st.pop()?, SlotTy::Num(_)) {
                    return None;
                }
                push_bool(&mut st)?;
                if idx + 1 < active.len() {
                    nexts.push(idx + 1);
                }
            }
            Op::Neg | Op::BitNot | Op::Inc | Op::Dec => {
                if !matches!(st.last()?, SlotTy::Num(_)) {
                    return None;
                }
                if idx + 1 < active.len() {
                    nexts.push(idx + 1);
                }
            }
            Op::ArithRR { .. } | Op::ArithRI { .. } | Op::ArithRK { .. } => {
                let has_store = matches!(proto.ops.get(p + 4), Some(Op::SetReg(_) | Op::SetRegChecked { .. }));
                if !has_store {
                    push_num(&mut st)?;
                }
                if idx + 1 < active.len() {
                    nexts.push(idx + 1);
                }
            }
            Op::ArithTR { .. } | Op::ArithTI { .. } | Op::ArithTK { .. } => {
                if !matches!(st.last()?, SlotTy::Num(_)) {
                    return None;
                }
                let has_store = matches!(proto.ops.get(p + 3), Some(Op::SetReg(_) | Op::SetRegChecked { .. }));
                if has_store {
                    st.pop()?;
                }
                if idx + 1 < active.len() {
                    nexts.push(idx + 1);
                }
            }
            Op::CmpRR { .. } | Op::CmpRI { .. } | Op::CmpRK { .. } => {
                let Op::JumpIfNotCmp { target, .. } = proto.ops[p + 3] else { return None };
                let ti = active_idx(target as usize)?;
                nexts.push(ti);
                if idx + 1 < active.len() {
                    nexts.push(idx + 1);
                }
            }
            Op::CmpTR { .. } | Op::CmpTI { .. } | Op::CmpTK { .. } => {
                let Op::JumpIfNotCmp { target, .. } = proto.ops[p + 2] else { return None };
                if !matches!(st.pop()?, SlotTy::Num(_)) {
                    return None;
                }
                let ti = active_idx(target as usize)?;
                nexts.push(ti);
                if idx + 1 < active.len() {
                    nexts.push(idx + 1);
                }
            }
            Op::JumpIfNotCmp { target, .. } => {
                if !matches!(st.pop()?, SlotTy::Num(_)) || !matches!(st.pop()?, SlotTy::Num(_)) {
                    return None;
                }
                let ti = active_idx(target as usize)?;
                nexts.push(ti);
                if idx + 1 < active.len() {
                    nexts.push(idx + 1);
                }
            }
            Op::Jump(target) => {
                let ti = active_idx(target as usize)?;
                nexts.push(ti);
            }
            Op::JumpIfFalse(target) | Op::JumpIfTrue(target) => {
                if !matches!(st.pop()?, SlotTy::Num(_) | SlotTy::Bool(_)) {
                    return None;
                }
                let ti = active_idx(target as usize)?;
                nexts.push(ti);
                if idx + 1 < active.len() {
                    nexts.push(idx + 1);
                }
            }
            Op::Return => {
                if st.len() != 1 || !matches!(st[0], SlotTy::Num(_) | SlotTy::Bool(_) | SlotTy::Undef) {
                    return None;
                }
                // Self-recursive functions must return Num so recursive call results are Num.
                if self_binding != SelfBinding::None && !matches!(st[0], SlotTy::Num(_)) {
                    return None;
                }
                has_return = true;
            }
            _ => return None,
        }

        for ni in nexts {
            if let Some(prev) = &state_at[ni] {
                if *prev != st {
                    return None;
                }
            } else {
                state_at[ni] = Some(st.clone());
                work.push(ni);
            }
        }
    }
    if !has_return {
        return None;
    }

    // Reject if any register other than `param_regs[0..nparams]` is read without being a parameter
    // (we zero-init extra regs? No, uninitialized JS var is `undefined`, not `0.0`! Only allow
    // extra regs if every reg read is in `param_regs[..nparams]`, or written before read).
    // Simple strict check: every read register must be one of `param_regs[..nparams]`!
    let is_param = |r: u16| param_regs[..nparams].contains(&r);
    for (idx, &p) in active.iter().enumerate() {
        if state_at[idx].is_none() {
            continue;
        }
        let check_r = |r: u16| -> bool { is_param(r) };
        let ok = match proto.ops[p] {
            Op::GetReg(r) | Op::GetRegChecked { slot: r, .. } | Op::IncReg { slot: r, .. } | Op::DecReg { slot: r, .. } => check_r(r),
            Op::CmpRR { a, b } | Op::ArithRR { a, b } => check_r(a) && check_r(b),
            Op::CmpRI { a, .. } | Op::CmpRK { a, .. } | Op::ArithRI { a, .. } | Op::ArithRK { a, .. } => check_r(a),
            Op::CmpTR { b } | Op::ArithTR { b } => check_r(b),
            _ => true,
        };
        if !ok {
            return None;
        }
    }

    // ---- Code Generation ----
    let mut a = Asm::new();
    let self_internal = a.label();
    let deopt_ret = a.label();
    let pc_labels: Vec<Label> = active.iter().map(|_| a.label()).collect();
    let mut cold: Vec<FnCold> = Vec::new();
    let c_one = a.const_f64(1.0);
    let c_zero = a.const_f64(0.0);
    let c_neg_mask = a.const_u128(0x8000_0000_0000_0000, 0);

    // 1. Outer C ABI Wrapper: `extern "C" fn(budget: *mut u32, args: *mut f64, out: *mut f64) -> u32`
    #[cfg(not(windows))]
    let use_fast_leaf_wrapper = self_binding == SelfBinding::None;
    #[cfg(windows)]
    let use_fast_leaf_wrapper = false;

    if use_fast_leaf_wrapper {
        // SysV Linux non-recursive leaf: XMM6..XMM13 are caller-saved, no `budget`/`depth` needed.
        if env_slot.is_some() {
            a.push(Reg::R13);
            a.push(Reg::R12);
            a.sub_r_imm32(Reg::Rsp, 8); // RSP % 16 == 0
            a.mov_rr(Reg::R13, C_ARG_REGS[2]); // `out: *mut f64`
            a.mov_rr(Reg::R12, C_ARG_REGS[1]); // `args: *mut f64`
            for i in 0..nparams {
                a.movsd_xm(REG_POOL[param_regs[i] as usize], Mem::Base(Reg::R12, (i as i32) * 8));
            }
            a.movsd_xm(ENV_XMM, Mem::Base(Reg::R12, 24));
            a.call_label(self_internal);
            let skip_env = a.label();
            a.cmp32_r_imm32(Reg::Rax, OPT_RET_DEOPT as i32);
            a.jcc(Cond::E, skip_env);
            a.movsd_mx(Mem::Base(Reg::R12, 24), ENV_XMM);
            a.bind(skip_env);
            a.movsd_mx(Mem::Base(Reg::R13, 0), Xmm::Xmm0);
            a.add_r_imm32(Reg::Rsp, 8);
            a.pop(Reg::R12);
            a.pop(Reg::R13);
            a.ret();
        } else {
            a.push(Reg::R13); // RSP % 16 == 0
            a.mov_rr(Reg::R13, C_ARG_REGS[2]); // `out: *mut f64`
            for i in 0..nparams {
                a.movsd_xm(REG_POOL[param_regs[i] as usize], Mem::Base(C_ARG_REGS[1], (i as i32) * 8));
            }
            a.call_label(self_internal);
            a.movsd_mx(Mem::Base(Reg::R13, 0), Xmm::Xmm0);
            a.pop(Reg::R13);
            a.ret();
        }
    } else {
        for &r in FN_SAVED_GPRS {
            a.push(r);
        }
        a.sub_r_imm32(Reg::Rsp, WRAP_FRAME_BYTES);
        #[cfg(windows)]
        for (i, &x) in REG_POOL.iter().enumerate() {
            a.movdqu_mx(Mem::Base(Reg::Rsp, WRAP_XMM_OFF + (i as i32) * 16), x);
        }
        a.mov_rr(R_BUDGET, C_ARG_REGS[0]);
        a.mov_rr(Reg::R13, C_ARG_REGS[2]); // save `out: *mut f64` in callee-saved `r13`
        if env_slot.is_some() {
            // `env_slot.is_some()` implies `self_binding == SelfBinding::None`, so `R12` is free.
            a.mov_rr(Reg::R12, C_ARG_REGS[1]);
        } else {
            a.xor32_rr(R_DEPTH, R_DEPTH); // depth = 0
        }
        // Load `args[0..nparams]` into `REG_POOL[param_regs[i]]`
        for i in 0..nparams {
            a.movsd_xm(REG_POOL[param_regs[i] as usize], Mem::Base(C_ARG_REGS[1], (i as i32) * 8));
        }
        if env_slot.is_some() {
            a.movsd_xm(ENV_XMM, Mem::Base(Reg::R12, 24));
        }
        a.call_label(self_internal);
        // Output from `self_internal`: `eax` = 0 (Num) / 1 (Bool) / 2 (Deopt) / 3 (Undef), `xmm0` = result!
        if env_slot.is_some() {
            let skip_env = a.label();
            a.cmp32_r_imm32(Reg::Rax, OPT_RET_DEOPT as i32);
            a.jcc(Cond::E, skip_env);
            a.movsd_mx(Mem::Base(Reg::R12, 24), ENV_XMM);
            a.bind(skip_env);
        }
        a.movsd_mx(Mem::Base(Reg::R13, 0), Xmm::Xmm0);
        #[cfg(windows)]
        for (i, &x) in REG_POOL.iter().enumerate() {
            a.movdqu_xm(x, Mem::Base(Reg::Rsp, WRAP_XMM_OFF + (i as i32) * 16));
        }
        a.add_r_imm32(Reg::Rsp, WRAP_FRAME_BYTES);
        for &r in FN_SAVED_GPRS.iter().rev() {
            a.pop(r);
        }
        a.ret();
    }

    // 2. Internal ultra-fast entry (`self_internal`):
    //    Inputs: params in `REG_POOL[param_regs[..nparams]]`, `rbx` = budget, `r12` = depth.
    //    Outputs: `xmm0` = result, `eax` = 0/1/2.
    //    (Note: `self_internal` is leaf-friendly! If it calls `self_internal` recursively,
    //     only the call site saves live registers + maintains 16-byte stack alignment!)
    a.bind(self_internal);
    if self_binding != SelfBinding::None {
        // Check recursion depth and safepoint/interrupt budget!
        a.cmp32_r_imm32(R_DEPTH, MAX_SELF_DEPTH);
        a.jcc(Cond::Ge, deopt_ret);
        a.mov32_rm(Reg::Rax, Mem::Base(R_BUDGET, 0));
        a.sub_r_imm32(Reg::Rax, 1);
        a.mov32_mr(Mem::Base(R_BUDGET, 0), Reg::Rax);
        a.jcc(Cond::Le, deopt_ret);
    }

    // Reserve aligned frame inside `self_internal` ONLY if `Mod` or `Bit*` calls a C helper!
    // Wait: `call_label(self_internal)` pushed an 8-byte return address, so at `self_internal`
    // RSP % 16 == 8! If a recursive `call` or C helper runs, we ensure RSP % 16 == 0 around every `call`!
    let reg_xmm = |s: u16| REG_POOL[s as usize];

    for (idx, &p) in active.iter().enumerate() {
        let Some(ref init_st) = state_at[idx] else {
            // Unreachable dead code
            a.bind(pc_labels[idx]);
            continue;
        };
        a.bind(pc_labels[idx]);
        let mut st = init_st.clone();
        let op = proto.ops[p];
        match op {
            Op::Nop | Op::GetGlobal(_) | Op::Undef => {}
            Op::GetLocal { .. } | Op::GetLocalChecked { .. } => {
                if env_slot.is_some() {
                    let n = st.iter().filter(|s| matches!(s, SlotTy::Num(_) | SlotTy::Bool(_))).count();
                    let dst = VSTACK_XMMS[n];
                    a.movsd_xx(dst, ENV_XMM);
                }
            }
            Op::SetLocal { .. } | Op::SetLocalChecked { .. } => {
                let SlotTy::Num(src) = st.pop().unwrap() else { unreachable!() };
                a.movsd_xx(ENV_XMM, src);
            }

            Op::Int(i) => {
                let n = st.iter().filter(|s| matches!(s, SlotTy::Num(_) | SlotTy::Bool(_))).count();
                let dst = VSTACK_XMMS[n];
                let c = a.const_f64(i as f64);
                a.movsd_x_label(dst, c);
            }
            Op::Const(k) => {
                let Value::Number(v) = proto.consts[k as usize] else { unreachable!() };
                let n = st.iter().filter(|s| matches!(s, SlotTy::Num(_) | SlotTy::Bool(_))).count();
                let dst = VSTACK_XMMS[n];
                let c = a.const_f64(v);
                a.movsd_x_label(dst, c);
            }
            Op::True => {
                let n = st.iter().filter(|s| matches!(s, SlotTy::Num(_) | SlotTy::Bool(_))).count();
                let dst = VSTACK_XMMS[n];
                a.movsd_x_label(dst, c_one);
            }
            Op::False => {
                let n = st.iter().filter(|s| matches!(s, SlotTy::Num(_) | SlotTy::Bool(_))).count();
                let dst = VSTACK_XMMS[n];
                a.movsd_x_label(dst, c_zero);
            }
            Op::Not => {
                let x = match *st.last().unwrap() {
                    SlotTy::Num(x) | SlotTy::Bool(x) => x,
                    _ => unreachable!(),
                };
                let is_true = a.label();
                let done = a.label();
                a.xorpd_xx(XMM_TMP1, XMM_TMP1);
                a.ucomisd_xx(x, XMM_TMP1);
                a.jcc(Cond::P, is_true);
                a.jcc(Cond::E, is_true);
                a.movsd_x_label(x, c_zero);
                a.jmp(done);
                a.bind(is_true);
                a.movsd_x_label(x, c_one);
                a.bind(done);
            }
            Op::Pop => {}
            Op::Dup => {
                let n = st.iter().filter(|s| matches!(s, SlotTy::Num(_) | SlotTy::Bool(_))).count();
                let dst = VSTACK_XMMS[n];
                let src = match *st.last().unwrap() {
                    SlotTy::Num(x) | SlotTy::Bool(x) => x,
                    _ => unreachable!(),
                };
                a.movsd_xx(dst, src);
            }
            Op::GetReg(s) | Op::GetRegChecked { slot: s, .. } => {
                let n = st.iter().filter(|s| matches!(s, SlotTy::Num(_) | SlotTy::Bool(_))).count();
                let dst = VSTACK_XMMS[n];
                a.movsd_xx(dst, reg_xmm(s));
            }
            Op::SetReg(s) | Op::SetRegChecked { slot: s, .. } => {
                let SlotTy::Num(src) = st.pop().unwrap() else { unreachable!() };
                let dst = reg_xmm(s);
                if src != dst {
                    a.movsd_xx(dst, src);
                }
            }
            Op::IncReg { slot, .. } => {
                a.addsd_x_label(reg_xmm(slot), c_one);
            }
            Op::DecReg { slot, .. } => {
                a.movsd_x_label(XMM_TMP1, c_one);
                a.subsd_xx(reg_xmm(slot), XMM_TMP1);
            }

            // ---- Self-recursive call ----
            Op::Call(argc) => {
                let argc = argc as usize;
                // Collect args from top of `st`.
                let mut arg_xmms = [Xmm::Xmm0; 4];
                for i in (0..argc).rev() {
                    let SlotTy::Num(x) = st.pop().unwrap() else { unreachable!() };
                    arg_xmms[i] = x;
                }
                let _ = st.pop(); // SelfThis
                let _ = st.pop(); // SelfCallee
                // Remaining live stack slots (before this call) must be saved across the recursive call!
                let live_vs: Vec<Xmm> = st
                    .iter()
                    .filter_map(|s| match *s {
                        SlotTy::Num(x) | SlotTy::Bool(x) => Some(x),
                        _ => None,
                    })
                    .collect();
                let dst_xmm = VSTACK_XMMS[live_vs.len()];
                // Save `param_regs[..nparams]` + `live_vs` on the native stack!
                let n_save = nparams + live_vs.len();
                // Entry to `self_internal` has RSP % 16 == 8; subtracting `(n_save * 8)` rounded to `8 mod 16`
                // makes `RSP % 16 == 0` right before `call self_internal`!
                let save_bytes = ((n_save * 8 + 15) & !15) as i32 + 8;
                a.sub_r_imm32(Reg::Rsp, save_bytes);
                for i in 0..nparams {
                    a.movsd_mx(Mem::Base(Reg::Rsp, (i as i32) * 8), reg_xmm(param_regs[i]));
                }
                for (j, &vx) in live_vs.iter().enumerate() {
                    a.movsd_mx(Mem::Base(Reg::Rsp, ((nparams + j) as i32) * 8), vx);
                }
                // Move new arguments into `REG_POOL[param_regs[0..argc]]` (non-overlapping: arg_xmms are in xmm0..3, REG_POOL is xmm6..13!).
                for i in 0..argc {
                    a.movsd_xx(reg_xmm(param_regs[i]), arg_xmms[i]);
                }
                a.inc_r(R_DEPTH);
                a.call_label(self_internal);
                a.dec_r(R_DEPTH);
                // Preserve return value in `XMM_TMP1` BEFORE restoring caller's `live_vs` (which may include `Xmm0`!).
                a.movsd_xx(XMM_TMP1, Xmm::Xmm0);
                // Restore saved caller params & live vstack xmms.
                for i in 0..nparams {
                    a.movsd_xm(reg_xmm(param_regs[i]), Mem::Base(Reg::Rsp, (i as i32) * 8));
                }
                for (j, &vx) in live_vs.iter().enumerate() {
                    a.movsd_xm(vx, Mem::Base(Reg::Rsp, ((nparams + j) as i32) * 8));
                }
                a.add_r_imm32(Reg::Rsp, save_bytes);
                // If recursive call returned deopt (`eax != 0`), propagate deopt immediately!
                a.test32_rr(Reg::Rax, Reg::Rax);
                a.jcc(Cond::Ne, deopt_ret);
                a.movsd_xx(dst_xmm, XMM_TMP1);
            }

            // ---- Fused comparisons ----
            Op::CmpRR { a: ra, b: rb } => {
                let Op::JumpIfNotCmp { cmp, target } = proto.ops[p + 3] else { unreachable!() };
                let tgt = pc_labels[active_idx(target as usize).unwrap()];
                emit_fn_jncmp(&mut a, cmp, reg_xmm(ra), reg_xmm(rb), tgt);
            }
            Op::CmpRI { a: ra, imm } => {
                let Op::JumpIfNotCmp { cmp, target } = proto.ops[p + 3] else { unreachable!() };
                let tgt = pc_labels[active_idx(target as usize).unwrap()];
                let c = a.const_f64(imm as f64);
                a.movsd_x_label(XMM_TMP1, c);
                emit_fn_jncmp(&mut a, cmp, reg_xmm(ra), XMM_TMP1, tgt);
            }
            Op::CmpRK { a: ra, k } => {
                let Op::JumpIfNotCmp { cmp, target } = proto.ops[p + 3] else { unreachable!() };
                let Value::Number(v) = proto.consts[k as usize] else { unreachable!() };
                let tgt = pc_labels[active_idx(target as usize).unwrap()];
                let c = a.const_f64(v);
                a.movsd_x_label(XMM_TMP1, c);
                emit_fn_jncmp(&mut a, cmp, reg_xmm(ra), XMM_TMP1, tgt);
            }
            Op::CmpTR { b: rb } => {
                let Op::JumpIfNotCmp { cmp, target } = proto.ops[p + 2] else { unreachable!() };
                let SlotTy::Num(xa) = st.pop().unwrap() else { unreachable!() };
                let tgt = pc_labels[active_idx(target as usize).unwrap()];
                emit_fn_jncmp(&mut a, cmp, xa, reg_xmm(rb), tgt);
            }
            Op::CmpTI { imm } => {
                let Op::JumpIfNotCmp { cmp, target } = proto.ops[p + 2] else { unreachable!() };
                let SlotTy::Num(xa) = st.pop().unwrap() else { unreachable!() };
                let tgt = pc_labels[active_idx(target as usize).unwrap()];
                let c = a.const_f64(imm as f64);
                a.movsd_x_label(XMM_TMP1, c);
                emit_fn_jncmp(&mut a, cmp, xa, XMM_TMP1, tgt);
            }
            Op::CmpTK { k } => {
                let Op::JumpIfNotCmp { cmp, target } = proto.ops[p + 2] else { unreachable!() };
                let Value::Number(v) = proto.consts[k as usize] else { unreachable!() };
                let SlotTy::Num(xa) = st.pop().unwrap() else { unreachable!() };
                let tgt = pc_labels[active_idx(target as usize).unwrap()];
                let c = a.const_f64(v);
                a.movsd_x_label(XMM_TMP1, c);
                emit_fn_jncmp(&mut a, cmp, xa, XMM_TMP1, tgt);
            }
            Op::JumpIfNotCmp { cmp, target } => {
                let SlotTy::Num(xb) = st.pop().unwrap() else { unreachable!() };
                let SlotTy::Num(xa) = st.pop().unwrap() else { unreachable!() };
                let tgt = pc_labels[active_idx(target as usize).unwrap()];
                emit_fn_jncmp(&mut a, cmp, xa, xb, tgt);
            }

            // ---- Fused arithmetic ----
            Op::ArithRR { a: ra, .. } | Op::ArithRI { a: ra, .. } | Op::ArithRK { a: ra, .. } => {
                let arith_op = proto.ops[p + 3];
                let xa = reg_xmm(ra);
                let rhs = match op {
                    Op::ArithRR { b, .. } => reg_xmm(b),
                    Op::ArithRI { imm, .. } => {
                        let c = a.const_f64(imm as f64);
                        a.movsd_x_label(XMM_TMP2, c);
                        XMM_TMP2
                    }
                    Op::ArithRK { k, .. } => {
                        let Value::Number(v) = proto.consts[k as usize] else { unreachable!() };
                        let c = a.const_f64(v);
                        a.movsd_x_label(XMM_TMP2, c);
                        XMM_TMP2
                    }
                    _ => unreachable!(),
                };
                let dst = match proto.ops.get(p + 4) {
                    Some(&Op::SetReg(d) | &Op::SetRegChecked { slot: d, .. }) => reg_xmm(d),
                    _ => {
                        let n = st.iter().filter(|s| matches!(s, SlotTy::Num(_) | SlotTy::Bool(_))).count();
                        VSTACK_XMMS[n]
                    }
                };
                emit_fn_arith(&mut a, &mut cold, arith_op, dst, xa, rhs);
            }
            Op::ArithTR { .. } | Op::ArithTI { .. } | Op::ArithTK { .. } => {
                let arith_op = proto.ops[p + 2];
                let SlotTy::Num(xa) = st.pop().unwrap() else { unreachable!() };
                let rhs = match op {
                    Op::ArithTR { b } => reg_xmm(b),
                    Op::ArithTI { imm } => {
                        let c = a.const_f64(imm as f64);
                        a.movsd_x_label(XMM_TMP2, c);
                        XMM_TMP2
                    }
                    Op::ArithTK { k } => {
                        let Value::Number(v) = proto.consts[k as usize] else { unreachable!() };
                        let c = a.const_f64(v);
                        a.movsd_x_label(XMM_TMP2, c);
                        XMM_TMP2
                    }
                    _ => unreachable!(),
                };
                let dst = match proto.ops.get(p + 3) {
                    Some(&Op::SetReg(d) | &Op::SetRegChecked { slot: d, .. }) => reg_xmm(d),
                    _ => xa,
                };
                emit_fn_arith(&mut a, &mut cold, arith_op, dst, xa, rhs);
            }

            // ---- Stack arithmetic ----
            Op::Add | Op::Sub | Op::Mul | Op::Div | Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr | Op::UShr => {
                let SlotTy::Num(xb) = st.pop().unwrap() else { unreachable!() };
                let SlotTy::Num(xa) = st.pop().unwrap() else { unreachable!() };
                emit_fn_arith(&mut a, &mut cold, op, xa, xa, xb);
            }

            Op::Mod => {
                // Fast inline non-negative integer `%`, with exact `jit_js_mod` fallback!
                let SlotTy::Num(xb) = st.pop().unwrap() else { unreachable!() };
                let SlotTy::Num(xa) = st.pop().unwrap() else { unreachable!() };
                let slow = a.label();
                let done = a.label();
                // Reject negative numbers AND `-0.0` (IEEE-754 sign bit 63 == 1 -> `-0.0 % b == -0.0`).
                a.movq_rx(Reg::R10, xa);
                a.test_rr(Reg::R10, Reg::R10);
                a.jcc(Cond::S, slow);
                a.cvttsd2si64(Reg::Rax, xa);
                a.test_rr(Reg::Rax, Reg::Rax);
                a.jcc(Cond::S, slow);
                a.cvtsi2sd64(XMM_TMP1, Reg::Rax);
                a.ucomisd_xx(xa, XMM_TMP1);
                a.jcc(Cond::P, slow);
                a.jcc(Cond::Ne, slow);

                let is_tgt = proto.ops.iter().any(|o| {
                    matches!(
                        *o,
                        Op::Jump(t)
                            | Op::JumpIfFalse(t)
                            | Op::JumpIfTrue(t)
                            | Op::JumpIfFalseKeep(t)
                            | Op::JumpIfTrueKeep(t)
                            | Op::Loop(t)
                            if t as usize == p
                    )
                });
                let const_div = if idx > 0 && !is_tgt {
                    match proto.ops.get(p - 1) {
                        Some(&Op::Int(d)) if d > 0 => Some(d),
                        _ => None,
                    }
                } else {
                    None
                };

                if const_div == Some(3) {
                    // Exact `u32` modulo 3 via multiply-shift (`q = (x * 0xAAAA_AAAB) >> 33; r = x - 3*q`), ~5x faster than `div32`!
                    let div64 = a.label();
                    let mod_cv = a.label();
                    a.mov_rr(Reg::Rdx, Reg::Rax);
                    a.shr_r_imm8(Reg::Rdx, 32);
                    a.test_rr(Reg::Rdx, Reg::Rdx);
                    a.jcc(Cond::Ne, div64);
                    a.mov_rr(Reg::R8, Reg::Rax);
                    a.mov_r_imm64(Reg::Rcx, 0xAAAA_AAABu64);
                    a.imul_rr(Reg::Rax, Reg::Rcx);
                    a.shr_r_imm8(Reg::Rax, 33);
                    a.lea(Reg::Rdx, Mem::Scaled(Reg::Rax, Reg::Rax, 2, 0));
                    a.sub_rr(Reg::R8, Reg::Rdx);
                    a.mov_rr(Reg::Rdx, Reg::R8);
                    a.jmp(mod_cv);
                    a.bind(div64);
                    a.mov_r_imm32(Reg::Rcx, 3);
                    a.cqo();
                    a.idiv_r(Reg::Rcx);
                    a.bind(mod_cv);
                    a.cvtsi2sd64(xa, Reg::Rdx);
                    a.bind(done);
                } else if let Some(d) = const_div.filter(|&d| (d & (d - 1)) == 0) {
                    // Power-of-2 modulo for non-negative `i64`: `x & (d - 1)`.
                    a.and32_r_imm32(Reg::Rax, d - 1);
                    a.cvtsi2sd64(xa, Reg::Rax);
                    a.bind(done);
                } else {
                    a.cvttsd2si64(Reg::Rcx, xb);
                    a.cmp_r_imm32(Reg::Rcx, 0);
                    a.jcc(Cond::Le, slow);
                    a.cvtsi2sd64(XMM_TMP1, Reg::Rcx);
                    a.ucomisd_xx(xb, XMM_TMP1);
                    a.jcc(Cond::P, slow);
                    a.jcc(Cond::Ne, slow);

                    // Fast 32-bit unsigned `div` when both operands fit in `u32` (~3.5x faster than 64-bit `idiv`!).
                    let div64 = a.label();
                    let mod_cv = a.label();
                    a.mov_rr(Reg::Rdx, Reg::Rax);
                    a.or_rr(Reg::Rdx, Reg::Rcx);
                    a.shr_r_imm8(Reg::Rdx, 32);
                    a.test_rr(Reg::Rdx, Reg::Rdx);
                    a.jcc(Cond::Ne, div64);
                    a.xor32_rr(Reg::Rdx, Reg::Rdx);
                    a.div32_r(Reg::Rcx);
                    a.jmp(mod_cv);
                    a.bind(div64);
                    a.cqo();
                    a.idiv_r(Reg::Rcx);
                    a.bind(mod_cv);
                    // Remainder is in `rdx` (non-negative exact integer!).
                    a.cvtsi2sd64(xa, Reg::Rdx);
                    a.bind(done);
                }
                cold.push(FnCold::ModSlow { label: slow, resume: done, lhs: xa, rhs: xb, dst: xa });
            }

            Op::Neg => {
                let SlotTy::Num(xa) = *st.last().unwrap() else { unreachable!() };
                a.xorpd_x_label(xa, c_neg_mask);
            }
            Op::Inc => {
                let SlotTy::Num(xa) = *st.last().unwrap() else { unreachable!() };
                a.addsd_x_label(xa, c_one);
            }
            Op::Dec => {
                let SlotTy::Num(xa) = *st.last().unwrap() else { unreachable!() };
                a.movsd_x_label(XMM_TMP1, c_one);
                a.subsd_xx(xa, XMM_TMP1);
            }
            Op::BitNot => {
                let SlotTy::Num(xa) = *st.last().unwrap() else { unreachable!() };
                emit_fn_to_int32(&mut a, &mut cold, Reg::Rax, xa);
                a.not32_r(Reg::Rax);
                a.cvtsi2sd32(xa, Reg::Rax);
            }

            // ---- Comparisons producing Bool (`0.0` or `1.0` in XMM) ----
            Op::Eq | Op::StrictEq | Op::Ne | Op::StrictNe | Op::Lt | Op::Gt | Op::Le | Op::Ge => {
                let SlotTy::Num(xb) = st.pop().unwrap() else { unreachable!() };
                let SlotTy::Num(xa) = st.pop().unwrap() else { unreachable!() };
                let is_true = a.label();
                let is_false = a.label();
                let done = a.label();
                match op {
                    Op::Lt => {
                        a.ucomisd_xx(xb, xa);
                        a.jcc(Cond::A, is_true);
                    }
                    Op::Gt => {
                        a.ucomisd_xx(xa, xb);
                        a.jcc(Cond::A, is_true);
                    }
                    Op::Le => {
                        a.ucomisd_xx(xb, xa);
                        a.jcc(Cond::Ae, is_true);
                    }
                    Op::Ge => {
                        a.ucomisd_xx(xa, xb);
                        a.jcc(Cond::Ae, is_true);
                    }
                    Op::Eq | Op::StrictEq => {
                        a.ucomisd_xx(xa, xb);
                        a.jcc(Cond::P, is_false);
                        a.jcc(Cond::E, is_true);
                    }
                    Op::Ne | Op::StrictNe => {
                        a.ucomisd_xx(xa, xb);
                        a.jcc(Cond::P, is_true);
                        a.jcc(Cond::Ne, is_true);
                    }
                    _ => unreachable!(),
                }
                a.bind(is_false);
                a.movsd_x_label(xa, c_zero);
                a.jmp(done);
                a.bind(is_true);
                a.movsd_x_label(xa, c_one);
                a.bind(done);
            }

            Op::Jump(target) => {
                let tgt = pc_labels[active_idx(target as usize).unwrap()];
                a.jmp(tgt);
            }
            Op::JumpIfFalse(target) => {
                let x = match st.pop().unwrap() {
                    SlotTy::Num(x) | SlotTy::Bool(x) => x,
                    _ => unreachable!(),
                };
                let tgt = pc_labels[active_idx(target as usize).unwrap()];
                a.xorpd_xx(XMM_TMP1, XMM_TMP1);
                a.ucomisd_xx(x, XMM_TMP1);
                a.jcc(Cond::P, tgt);
                a.jcc(Cond::E, tgt);
            }
            Op::JumpIfTrue(target) => {
                let x = match st.pop().unwrap() {
                    SlotTy::Num(x) | SlotTy::Bool(x) => x,
                    _ => unreachable!(),
                };
                let tgt = pc_labels[active_idx(target as usize).unwrap()];
                let skip = a.label();
                a.xorpd_xx(XMM_TMP1, XMM_TMP1);
                a.ucomisd_xx(x, XMM_TMP1);
                a.jcc(Cond::P, skip);
                a.jcc(Cond::Ne, tgt);
                a.bind(skip);
            }

            Op::Return => match st[0] {
                SlotTy::Num(x) => {
                    if x != Xmm::Xmm0 {
                        a.movsd_xx(Xmm::Xmm0, x);
                    }
                    a.xor32_rr(Reg::Rax, Reg::Rax); // OPT_RET_NUM = 0
                    a.ret();
                }
                SlotTy::Bool(x) => {
                    if x != Xmm::Xmm0 {
                        a.movsd_xx(Xmm::Xmm0, x);
                    }
                    a.mov_r_imm32(Reg::Rax, OPT_RET_BOOL);
                    a.ret();
                }
                SlotTy::Undef => {
                    a.mov_r_imm32(Reg::Rax, OPT_RET_UNDEF);
                    a.ret();
                }
                _ => unreachable!(),
            },
            _ => unreachable!(),
        }
    }

    a.bind(deopt_ret);
    a.mov_r_imm32(Reg::Rax, OPT_RET_DEOPT);
    a.ret();

    // Emit cold C helper stubs (note: at `self_internal`, RSP % 16 == 8; `sub rsp, 136` aligns to 0 mod 16!).
    for stub in cold {
        match stub {
            FnCold::ToInt32 { label, resume, src, dst } => {
                a.bind(label);
                a.push(Reg::R8);
                a.push(Reg::R9);
                a.sub_r_imm32(Reg::Rsp, 136); // 8 (align) + 32 (shadow) + 96 (xmm0..xmm5)
                for i in 0..6 {
                    a.movdqu_mx(Mem::Base(Reg::Rsp, 32 + i * 16), unsafe { std::mem::transmute::<u8, Xmm>(i as u8) });
                }
                if src != Xmm::Xmm0 {
                    a.movsd_xx(Xmm::Xmm0, src);
                }
                a.mov_r_imm64(Reg::Rax, jit_to_int32 as *const () as usize as u64);
                a.call_r(Reg::Rax);
                for i in 0..6 {
                    a.movdqu_xm(unsafe { std::mem::transmute::<u8, Xmm>(i as u8) }, Mem::Base(Reg::Rsp, 32 + i * 16));
                }
                a.add_r_imm32(Reg::Rsp, 136);
                a.pop(Reg::R9);
                a.pop(Reg::R8);
                if dst != Reg::Rax {
                    a.mov32_rr(dst, Reg::Rax);
                }
                a.jmp(resume);
            }
            FnCold::ToUint32 { label, resume, src, dst } => {
                a.bind(label);
                a.push(Reg::R8);
                a.push(Reg::R9);
                a.sub_r_imm32(Reg::Rsp, 136);
                for i in 0..6 {
                    a.movdqu_mx(Mem::Base(Reg::Rsp, 32 + i * 16), unsafe { std::mem::transmute::<u8, Xmm>(i as u8) });
                }
                if src != Xmm::Xmm0 {
                    a.movsd_xx(Xmm::Xmm0, src);
                }
                a.mov_r_imm64(Reg::Rax, jit_to_uint32 as *const () as usize as u64);
                a.call_r(Reg::Rax);
                for i in 0..6 {
                    a.movdqu_xm(unsafe { std::mem::transmute::<u8, Xmm>(i as u8) }, Mem::Base(Reg::Rsp, 32 + i * 16));
                }
                a.add_r_imm32(Reg::Rsp, 136);
                a.pop(Reg::R9);
                a.pop(Reg::R8);
                if dst != Reg::Rax {
                    a.mov32_rr(dst, Reg::Rax);
                }
                a.jmp(resume);
            }
            FnCold::ModSlow { label, resume, lhs, rhs, dst } => {
                a.bind(label);
                a.sub_r_imm32(Reg::Rsp, 136); // RSP % 16 == 8 -> 0!
                for i in 0..6 {
                    a.movdqu_mx(Mem::Base(Reg::Rsp, 32 + i * 16), unsafe { std::mem::transmute::<u8, Xmm>(i as u8) });
                }
                a.movsd_xx(XMM_TMP1, rhs);
                if lhs != Xmm::Xmm0 {
                    a.movsd_xx(Xmm::Xmm0, lhs);
                }
                a.movsd_xx(Xmm::Xmm1, XMM_TMP1);
                a.mov_r_imm64(Reg::Rax, jit_js_mod as *const () as usize as u64);
                a.call_r(Reg::Rax);
                a.movsd_mx(Mem::Base(Reg::Rsp, 32 + (dst as i32) * 16), Xmm::Xmm0);
                for i in 0..6 {
                    a.movdqu_xm(unsafe { std::mem::transmute::<u8, Xmm>(i as u8) }, Mem::Base(Reg::Rsp, 32 + i * 16));
                }
                a.add_r_imm32(Reg::Rsp, 136);
                a.jmp(resume);
            }
        }
    }

    let code = a.finish()?;
    if crate::jit::config().debug {
        eprintln!(
            "[jit-opt-fn] compiled {} ops -> {} bytes (nparams={}, self={:?}, env={:?})",
            n_ops,
            code.len(),
            nparams,
            self_binding,
            env_slot
        );
    }
    Some(OptFn { code, nparams, self_binding, env_slot })
}

fn emit_fn_to_int32(a: &mut Asm, cold: &mut Vec<FnCold>, dst: Reg, src: Xmm) {
    let slow = a.label();
    let done = a.label();
    a.cvttsd2si64(dst, src);
    a.mov_rr(Reg::R10, dst);
    a.neg_r(Reg::R10);
    a.jcc(Cond::O, slow);
    a.bind(done);
    cold.push(FnCold::ToInt32 { label: slow, resume: done, src, dst });
}

fn emit_fn_to_uint32(a: &mut Asm, cold: &mut Vec<FnCold>, dst: Reg, src: Xmm) {
    let slow = a.label();
    let done = a.label();
    a.cvttsd2si64(dst, src);
    a.mov_rr(Reg::R10, dst);
    a.neg_r(Reg::R10);
    a.jcc(Cond::O, slow);
    a.bind(done);
    cold.push(FnCold::ToUint32 { label: slow, resume: done, src, dst });
}

fn emit_fn_arith(a: &mut Asm, cold: &mut Vec<FnCold>, op: Op, dst: Xmm, lhs: Xmm, rhs: Xmm) {
    match op {
        Op::Add => {
            if dst == rhs && dst != lhs {
                a.addsd_xx(dst, lhs);
            } else {
                a.movsd_xx(dst, lhs);
                a.addsd_xx(dst, rhs);
            }
        }
        Op::Mul => {
            if dst == rhs && dst != lhs {
                a.mulsd_xx(dst, lhs);
            } else {
                a.movsd_xx(dst, lhs);
                a.mulsd_xx(dst, rhs);
            }
        }
        Op::Sub => {
            if dst == rhs && dst != lhs {
                a.movsd_xx(XMM_TMP1, lhs);
                a.subsd_xx(XMM_TMP1, rhs);
                a.movsd_xx(dst, XMM_TMP1);
            } else {
                a.movsd_xx(dst, lhs);
                a.subsd_xx(dst, rhs);
            }
        }
        Op::Div => {
            if dst == rhs && dst != lhs {
                a.movsd_xx(XMM_TMP1, lhs);
                a.divsd_xx(XMM_TMP1, rhs);
                a.movsd_xx(dst, XMM_TMP1);
            } else {
                a.movsd_xx(dst, lhs);
                a.divsd_xx(dst, rhs);
            }
        }
        Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr | Op::UShr => {
            emit_fn_to_int32(a, cold, Reg::R9, lhs);
            emit_fn_to_uint32(a, cold, Reg::Rcx, rhs);
            match op {
                Op::BitAnd => {
                    a.and32_rr(Reg::R9, Reg::Rcx);
                    a.cvtsi2sd32(dst, Reg::R9);
                }
                Op::BitOr => {
                    a.or32_rr(Reg::R9, Reg::Rcx);
                    a.cvtsi2sd32(dst, Reg::R9);
                }
                Op::BitXor => {
                    a.xor32_rr(Reg::R9, Reg::Rcx);
                    a.cvtsi2sd32(dst, Reg::R9);
                }
                Op::Shl => {
                    a.shl32_r_cl(Reg::R9);
                    a.cvtsi2sd32(dst, Reg::R9);
                }
                Op::Shr => {
                    a.sar32_r_cl(Reg::R9);
                    a.cvtsi2sd32(dst, Reg::R9);
                }
                Op::UShr => {
                    a.shr32_r_cl(Reg::R9);
                    a.mov32_rr(Reg::R9, Reg::R9);
                    a.cvtsi2sd64(dst, Reg::R9);
                }
                _ => unreachable!(),
            }
        }
        _ => unreachable!(),
    }
}

fn emit_fn_jncmp(a: &mut Asm, cmp: u8, xa: Xmm, xb: Xmm, target: Label) {
    match cmp {
        0 => {
            a.ucomisd_xx(xb, xa);
            a.jcc(Cond::Be, target);
        }
        1 => {
            a.ucomisd_xx(xa, xb);
            a.jcc(Cond::Be, target);
        }
        2 => {
            a.ucomisd_xx(xb, xa);
            a.jcc(Cond::B, target);
        }
        3 => {
            a.ucomisd_xx(xa, xb);
            a.jcc(Cond::B, target);
        }
        4 => {
            a.ucomisd_xx(xa, xb);
            a.jcc(Cond::P, target);
            a.jcc(Cond::Ne, target);
        }
        _ => {
            let next = a.label();
            a.ucomisd_xx(xa, xb);
            a.jcc(Cond::P, next);
            a.jcc(Cond::E, target);
            a.bind(next);
        }
    }
}

#[inline(always)]
fn is_fast_arith(op: Op) -> bool {
    matches!(op, Op::Add | Op::Sub | Op::Mul | Op::Div | Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr | Op::UShr)
}
