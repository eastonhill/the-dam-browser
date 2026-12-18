//! Tier-1 Baseline (single-pass) bytecode -> x86-64 JIT compiler with OSR.
//!
//! Register allocation (pinned throughout a JIT frame):
//! - `rbx`: `ctx: *mut JitCtx`
//! - `r12`: `regs_ptr: *mut Option<Value>` (`&mut heap.reg_stack[reg_base]`)
//! - `r13`: `val_ptr: *mut Value` (`heap.val_stack.as_mut_ptr()`)
//! - `r14`: `val_len: usize` (`heap.val_stack.len()`)
//! - `r15`: `val_cap: usize` (`heap.val_stack.capacity()`)
//! - `xmm0..xmm5`: caller-saved FP / 128-bit scratch registers
//! - `rax, rcx, rdx, r8..r11`: scratch GPRs

use crate::bytecode::{FuncProto, Op};
use crate::heap::W;
use crate::interner::atoms;
use crate::jit::abi::*;
use crate::jit::helpers::*;
use crate::jit::x64::{Asm, C_ARG_REGS, Cond, Label, Mem, Reg, Xmm};
use crate::jit::CompiledFn;
use crate::value::Value;

const R_CTX: Reg = Reg::Rbx;
const R_REGS: Reg = Reg::R12;
const R_VPTR: Reg = Reg::R13;
const R_VLEN: Reg = Reg::R14;
const R_VCAP: Reg = Reg::R15;

#[cfg(windows)]
const SAVED_GPRS: &[Reg] = &[Reg::Rbx, Reg::Rbp, Reg::Rdi, Reg::Rsi, Reg::R12, Reg::R13, Reg::R14, Reg::R15];
#[cfg(windows)]
const FRAME_BYTES: i32 = 40; // 8 (align) + 32 (Win64 shadow space)
#[cfg(windows)]
const T2_FAIL_MASK_OFF: i32 = 32;

#[cfg(not(windows))]
const SAVED_GPRS: &[Reg] = &[Reg::Rbx, Reg::Rbp, Reg::R12, Reg::R13, Reg::R14, Reg::R15];
#[cfg(not(windows))]
const FRAME_BYTES: i32 = 8; // 8 (align)
#[cfg(not(windows))]
const T2_FAIL_MASK_OFF: i32 = 0;

/// Cold out-of-line stub emitted at the end of the function to keep the hot path dense.
enum ColdStub {
    Bailout {
        label: Label,
        pc: usize,
    },
    GrowStack {
        label: Label,
        resume: Label,
        needed: usize,
    },
    PushClone {
        label: Label,
        resume: Label,
        // `rax` holds `*const Value` to clone and push.
    },
    DropSlot {
        label: Label,
        resume: Label,
        // `rax` holds `*mut Value` to drop in-place.
    },
    Safepoint {
        label: Label,
        target: Label,
        pc: usize,
    },
    ThrowTdz {
        label: Label,
        pc: usize,
        name: u32,
    },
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
    /// Calls `f(ctx, pc)` returning `u32` (0 = ok, !=0 = throw/bailout -> epilogue).
    CallHelper2 {
        label: Label,
        resume: Label,
        func: usize,
        arg1: u64,
    },
    /// Calls `f(ctx, arg1, arg2)` returning `u32` (0 = ok, !=0 = epilogue).
    CallHelper3 {
        label: Label,
        resume: Label,
        func: usize,
        arg1: u64,
        arg2: u64,
    },
    /// Calls `f(ctx, arg1, arg2, arg3)` returning `u32` (0 = ok, !=0 = epilogue).
    CallHelper4 {
        label: Label,
        resume: Label,
        func: usize,
        arg1: u64,
        arg2: u64,
        arg3: u64,
    },
    /// Calls `jit_iter_next(ctx, pc)` returning 0 (continue), 2 (jump done_target), or 1 (epilogue).
    /// When `matchall_sum` is `Some((acc_reg, cap_idx))`, tries `jit_matchall_sum_cap_len` first.
    CallIterNext {
        label: Label,
        resume: Label,
        done_target: Label,
        pc: usize,
        matchall_sum: Option<(u16, u16)>,
    },
    /// Calls `jit_for_in_next(ctx, pc)` returning 0 (continue), 2 (jump done_target), or 1 (epilogue).
    CallForInNext {
        label: Label,
        resume: Label,
        done_target: Label,
        pc: usize,
    },
    /// Calls `jit_case(ctx)` returning 1 (matched -> jump `target`) or 0 (fall through -> `resume`).
    CallCase {
        label: Label,
        resume: Label,
        target: Label,
    },
    /// Calls `f(ctx)` returning void (cannot throw).
    CallVoid1 {
        label: Label,
        resume: Label,
        func: usize,
    },
    /// Calls `f(ctx, arg1)` returning void (cannot throw).
    CallVoid2 {
        label: Label,
        resume: Label,
        func: usize,
        arg1: u64,
    },
}

struct Compiler<'a> {
    proto: &'a FuncProto,
    layout: &'static HeapLayout,
    a: Asm,
    pc_labels: Vec<Label>,
    /// True for any `pc` targeted by a jump, loop, handler, or OSR entry (prevents cross-pc fusion).
    is_jump_target: Vec<bool>,
    /// For Tier-2 optimized loops: `(header_pc, tier1_body_label, fail_bit)` so Tier-1 back-edges
    /// don't retry a failed pre-header on every iteration, while outer loops skipped by inner-loop
    /// OSR still promote to Tier-2 on their first Tier-1 back-edge.
    tier1_loop_headers: Vec<(usize, Label, Option<u8>)>,
    epilogue: Label,
    cold: Vec<ColdStub>,
    c_one: Option<Label>,
    c_neg_mask: Option<Label>,
    c_tag_num: Option<Label>,
}

/// Compiles `proto` with the Tier-1 baseline compiler (embedding fast calls to any Tier-2 `opt_loops`),
/// returning `None` if ineligible or if W^X code allocation is denied.
pub fn compile(
    proto: &FuncProto,
    opt_loops: Vec<crate::jit::opt::OptLoop>,
    opt_fn: Option<crate::jit::opt_fn::OptFn>,
) -> Option<CompiledFn> {
    if proto.is_generator || proto.is_async || proto.ops.is_empty() || proto.ops.len() > 32_768 {
        return None;
    }

    let mut a = Asm::new();
    let n_ops = proto.ops.len();
    let mut pc_labels = Vec::with_capacity(n_ops + 1);
    for _ in 0..=n_ops {
        pc_labels.push(a.label());
    }
    let shared_prologue = a.label();
    let epilogue = a.label();

    let mut osr_pcs: Vec<u32> = proto
        .ops
        .iter()
        .filter_map(|op| match *op {
            Op::Loop(t) if (t as usize) < n_ops => Some(t),
            _ => None,
        })
        .collect();
    osr_pcs.sort_unstable();
    osr_pcs.dedup();

    let entry_stub = a.label();
    let mut osr_stubs: Vec<(u32, Label)> = Vec::with_capacity(osr_pcs.len());
    for &t in &osr_pcs {
        osr_stubs.push((t, a.label()));
    }

    a.bind(entry_stub);
    let entry_target = pc_labels[proto.entry_pc.min(n_ops)];
    a.lea_label(Reg::Rax, entry_target);
    a.jmp(shared_prologue);

    for &(t, stub) in &osr_stubs {
        a.bind(stub);
        a.lea_label(Reg::Rax, pc_labels[t as usize]);
        a.jmp(shared_prologue);
    }

    a.bind(shared_prologue);
    for &r in SAVED_GPRS {
        a.push(r);
    }
    a.sub_r_imm32(Reg::Rsp, FRAME_BYTES);
    // Copy `ctx` from `C_ARG_REGS[0]` BEFORE zeroing `rcx`: on Windows x64,
    // `C_ARG_REGS[0]` IS `rcx`, so zeroing `rcx` first would null out `R_CTX`!
    a.mov_rr(R_CTX, C_ARG_REGS[0]);
    a.xor32_rr(Reg::Rcx, Reg::Rcx);
    a.mov_mr(Mem::Base(Reg::Rsp, T2_FAIL_MASK_OFF), Reg::Rcx);
    a.mov_rm(R_REGS, Mem::Base(R_CTX, CTX_OFF_REGS_PTR));
    a.mov_rm(R_VPTR, Mem::Base(R_CTX, CTX_OFF_VAL_PTR));
    a.mov_rm(R_VLEN, Mem::Base(R_CTX, CTX_OFF_VAL_LEN));
    a.mov_rm(R_VCAP, Mem::Base(R_CTX, CTX_OFF_VAL_CAP));
    a.jmp_r(Reg::Rax);

    // Collect loops not yet compiled in `opt_loops` that are structurally eligible for
    // lazy Tier-2 compilation on first entry (once their live register values are initialized).
    // Both innermost loops and nested outer loops are eligible; if an outer loop compiles and
    // runs, it executes the entire nest in one Tier-2 call, while inner loops remain available
    // as fallbacks if an outer loop misses its pre-header.
    let mut lazy_loops: Vec<(u32, u32, Label)> = Vec::new();
    for (back_pc, &op) in proto.ops.iter().enumerate() {
        let Op::Loop(header_u32) = op else { continue };
        let header_pc = header_u32 as usize;
        if header_pc >= back_pc
            || opt_loops.binary_search_by_key(&header_u32, |ol| ol.header_pc).is_ok()
            || lazy_loops.iter().any(|&(hp, _, _)| hp == header_u32)
        {
            continue;
        }
        if crate::jit::opt::is_lazy_loop_candidate(proto, header_pc, back_pc) {
            lazy_loops.push((header_u32, back_pc as u32, a.label()));
        }
    }
    lazy_loops.sort_by_key(|&(hp, _, _)| hp);

    let mut tier1_loop_headers = Vec::with_capacity(opt_loops.len() + lazy_loops.len());
    for (idx, ol) in opt_loops.iter().enumerate() {
        tier1_loop_headers.push((ol.header_pc as usize, a.label(), (idx < 64).then_some(idx as u8)));
    }
    let opt_len = opt_loops.len();
    for (idx, &(hp, _, t1_lbl)) in lazy_loops.iter().enumerate() {
        let bit = opt_len + idx;
        tier1_loop_headers.push((hp as usize, t1_lbl, (bit < 64).then_some(bit as u8)));
    }

    let mut is_jump_target = vec![false; n_ops + 1];
    is_jump_target[proto.entry_pc.min(n_ops)] = true;
    for op in &proto.ops {
        if let Some(t) = op.target() {
            if (t as usize) <= n_ops {
                is_jump_target[t as usize] = true;
            }
        }
    }

    let mut c = Compiler {
        proto,
        layout: heap_layout(),
        a,
        pc_labels,
        is_jump_target,
        tier1_loop_headers,
        epilogue,
        cold: Vec::new(),
        c_one: None,
        c_neg_mask: None,
        c_tag_num: None,
    };

    for pc in 0..n_ops {
        let lbl = c.pc_labels[pc];
        c.a.bind(lbl);
        // If `pc` is the header of a Tier-2 optimized loop, invoke it first!
        if let Ok(oi) = opt_loops.binary_search_by_key(&(pc as u32), |ol| ol.header_pc) {
            let ol = &opt_loops[oi];
            let (_, t1_body, fail_bit) = c.tier1_loop_headers[oi];
            let opt_ptr = ol.entry_fn() as usize as u64;
            let normal_exit = (ol.back_pc as usize + 1).min(n_ops);
            c.a.mov_mr(Mem::Base(R_CTX, CTX_OFF_VAL_LEN), R_VLEN);
            c.a.mov_rr(C_ARG_REGS[0], R_CTX);
            c.a.mov_r_imm64(Reg::Rax, opt_ptr);
            c.a.call_r(Reg::Rax);
            c.emit_reload_ptrs();
            // If Tier-2 threw or terminated, exit straight to epilogue.
            c.a.cmp_m32_imm32(Mem::Base(R_CTX, CTX_OFF_EXIT_KIND), EXIT_THROW);
            c.a.jcc(Cond::E, c.epilogue);
            // Check exit_pc:
            c.a.mov_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_EXIT_PC));
            // Normal loop exit (back_pc + 1) -> continue directly in Tier-1!
            c.a.cmp_r_imm32(Reg::Rax, normal_exit as i32);
            c.a.jcc(Cond::E, c.pc_labels[normal_exit]);
            // Pre-header guard missed -> record failed bit and fall through into Tier-1 loop body!
            c.a.cmp_r_imm32(Reg::Rax, pc as i32);
            c.a.jcc(Cond::Ne, c.epilogue);
            if let Some(bit) = fail_bit {
                c.a.mov_rm(Reg::Rcx, Mem::Base(Reg::Rsp, T2_FAIL_MASK_OFF));
                c.a.mov_r_imm64(Reg::Rdx, 1u64 << bit);
                c.a.or_rr(Reg::Rcx, Reg::Rdx);
                c.a.mov_mr(Mem::Base(Reg::Rsp, T2_FAIL_MASK_OFF), Reg::Rcx);
            }
            c.a.bind(t1_body);
        } else if let Ok(li) = lazy_loops.binary_search_by_key(&(pc as u32), |&(hp, _, _)| hp) {
            let (_, back_u32, t1_body) = lazy_loops[li];
            let fail_bit = c.tier1_loop_headers[opt_loops.len() + li].2;
            let normal_exit = (back_u32 as usize + 1).min(n_ops);
            let packed = (pc as u64) | ((back_u32 as u64) << 32);
            c.a.mov_mr(Mem::Base(R_CTX, CTX_OFF_VAL_LEN), R_VLEN);
            c.a.mov_rr(C_ARG_REGS[0], R_CTX);
            c.a.mov_r_imm64(C_ARG_REGS[1], packed);
            c.a.mov_r_imm64(Reg::Rax, jit_try_lazy_opt_loop as *const () as usize as u64);
            c.a.call_r(Reg::Rax);
            c.emit_reload_ptrs();
            c.a.cmp_m32_imm32(Mem::Base(R_CTX, CTX_OFF_EXIT_KIND), EXIT_THROW);
            c.a.jcc(Cond::E, c.epilogue);
            c.a.mov_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_EXIT_PC));
            c.a.cmp_r_imm32(Reg::Rax, normal_exit as i32);
            c.a.jcc(Cond::E, c.pc_labels[normal_exit]);
            c.a.cmp_r_imm32(Reg::Rax, pc as i32);
            c.a.jcc(Cond::Ne, c.epilogue);
            if let Some(bit) = fail_bit {
                c.a.mov_rm(Reg::Rcx, Mem::Base(Reg::Rsp, T2_FAIL_MASK_OFF));
                c.a.mov_r_imm64(Reg::Rdx, 1u64 << bit);
                c.a.or_rr(Reg::Rcx, Reg::Rdx);
                c.a.mov_mr(Mem::Base(Reg::Rsp, T2_FAIL_MASK_OFF), Reg::Rcx);
            }
            c.a.bind(t1_body);
        }
        c.compile_op(pc);
    }

    let end_lbl = c.pc_labels[n_ops];
    c.a.bind(end_lbl);
    c.a.mov_m32_imm32(Mem::Base(R_CTX, CTX_OFF_EXIT_KIND), EXIT_RETURN);
    c.a.jmp(c.epilogue);

    c.a.bind(c.epilogue);
    c.a.mov_mr(Mem::Base(R_CTX, CTX_OFF_VAL_LEN), R_VLEN);
    c.a.add_r_imm32(Reg::Rsp, FRAME_BYTES);
    for &r in SAVED_GPRS.iter().rev() {
        c.a.pop(r);
    }
    c.a.ret();

    c.emit_cold_stubs();

    let entry_offset = c.a.label_offset(entry_stub).unwrap();
    let osr_entries: Vec<(u32, usize)> = osr_stubs
        .iter()
        .map(|&(pc, l)| (pc, c.a.label_offset(l).unwrap()))
        .collect();

    let code = c.a.finish()?;
    Some(CompiledFn {
        code,
        entry_offset,
        osr_entries,
        opt_loops,
        lazy_opt_loops: Default::default(),
        opt_fn,
        entry_stats: Default::default(),
    })
}

impl<'a> Compiler<'a> {
    fn const_one(&mut self) -> Label {
        if let Some(l) = self.c_one {
            l
        } else {
            let l = self.a.const_f64(1.0);
            self.c_one = Some(l);
            l
        }
    }

    fn const_neg_mask(&mut self) -> Label {
        if let Some(l) = self.c_neg_mask {
            l
        } else {
            let l = self.a.const_u128(0x8000_0000_0000_0000, 0);
            self.c_neg_mask = Some(l);
            l
        }
    }

    fn const_tag_num(&mut self) -> Label {
        if let Some(l) = self.c_tag_num {
            l
        } else {
            let l = self.a.const_u64(TAG_NUMBER as u64);
            self.c_tag_num = Some(l);
            l
        }
    }

    fn emit_bailout(&mut self, pc: usize) {
        let l = self.a.label();
        self.a.jmp(l);
        self.cold.push(ColdStub::Bailout { label: l, pc });
    }

    fn bailout_label(&mut self, pc: usize) -> Label {
        let l = self.a.label();
        self.cold.push(ColdStub::Bailout { label: l, pc });
        l
    }

    fn emit_call_helper2(&mut self, func: usize, arg1: u64) {
        let l = self.a.label();
        let resume = self.a.label();
        self.a.jmp(l);
        self.a.bind(resume);
        self.cold.push(ColdStub::CallHelper2 { label: l, resume, func, arg1 });
    }

    fn emit_call_helper3(&mut self, func: usize, arg1: u64, arg2: u64) {
        let l = self.a.label();
        let resume = self.a.label();
        self.a.jmp(l);
        self.a.bind(resume);
        self.cold.push(ColdStub::CallHelper3 { label: l, resume, func, arg1, arg2 });
    }

    fn emit_call_helper4(&mut self, func: usize, arg1: u64, arg2: u64, arg3: u64) {
        let l = self.a.label();
        let resume = self.a.label();
        self.a.jmp(l);
        self.a.bind(resume);
        self.cold.push(ColdStub::CallHelper4 { label: l, resume, func, arg1, arg2, arg3 });
    }

    fn emit_call_void1(&mut self, func: usize) {
        let l = self.a.label();
        let resume = self.a.label();
        self.a.jmp(l);
        self.a.bind(resume);
        self.cold.push(ColdStub::CallVoid1 { label: l, resume, func });
    }

    fn emit_call_void2(&mut self, func: usize, arg1: u64) {
        let l = self.a.label();
        let resume = self.a.label();
        self.a.jmp(l);
        self.a.bind(resume);
        self.cold.push(ColdStub::CallVoid2 { label: l, resume, func, arg1 });
    }

    fn ensure_stack(&mut self, needed: usize) {
        let grow = self.a.label();
        let resume = self.a.label();
        if needed == 1 {
            self.a.cmp_rr(R_VLEN, R_VCAP);
            self.a.jcc(Cond::Ae, grow);
        } else {
            self.a.lea(Reg::Rax, Mem::Base(R_VLEN, needed as i32));
            self.a.cmp_rr(Reg::Rax, R_VCAP);
            self.a.jcc(Cond::A, grow);
        }
        self.a.bind(resume);
        self.cold.push(ColdStub::GrowStack { label: grow, resume, needed });
    }

    fn emit_val_slot_addr(&mut self, dst: Reg, depth: i32) {
        self.a.mov_rr(dst, R_VLEN);
        if depth != 0 {
            self.a.sub_r_imm32(dst, depth);
        }
        self.a.shl_r_imm8(dst, 4);
        self.a.add_rr(dst, R_VPTR);
    }

    fn emit_val_push_addr(&mut self, dst: Reg) {
        self.a.mov_rr(dst, R_VLEN);
        self.a.shl_r_imm8(dst, 4);
        self.a.add_rr(dst, R_VPTR);
    }

    fn emit_store_num_16(&mut self, addr: Mem, xmm_val: Xmm, xmm_tmp: Xmm) {
        let tag_l = self.const_tag_num();
        self.a.movsd_x_label(xmm_tmp, tag_l);
        self.a.punpcklqdq(xmm_tmp, xmm_val);
        self.a.movdqu_mx(addr, xmm_tmp);
    }

    fn emit_store_const_16(&mut self, addr: Mem, low: u64, high: u64, xmm_tmp: Xmm) {
        let l = self.a.const_u128(low, high);
        self.a.movdqu_x_label(xmm_tmp, l);
        self.a.movdqu_mx(addr, xmm_tmp);
    }

    /// ToBoolean of the value at `slot` (§7.1.2), without popping it: jumps
    /// to `truthy` or `falsy`; symbols and BigInts go to `bail`. Uses rax, rdx,
    /// xmm0 and xmm1.
    fn emit_truthy_test(&mut self, slot: Reg, truthy: Label, falsy: Label, bail: Label) {
        let len_off = self.layout.str_rc_len_off;
        let (not_bool, not_obj, not_str) = (self.a.label(), self.a.label(), self.a.label());
        self.a.movzx_r_m8(Reg::Rax, Mem::Base(slot, VAL_OFF_TAG));
        self.a.cmp32_r_imm32(Reg::Rax, TAG_BOOL as i32);
        self.a.jcc(Cond::Ne, not_bool);
        self.a.cmp_m8_imm8(Mem::Base(slot, VAL_OFF_BOOL), 0);
        self.a.jcc(Cond::Ne, truthy);
        self.a.jmp(falsy);
        self.a.bind(not_bool);
        self.a.cmp32_r_imm32(Reg::Rax, TAG_NULL as i32);
        self.a.jcc(Cond::Be, falsy);
        self.a.cmp32_r_imm32(Reg::Rax, TAG_OBJECT as i32);
        self.a.jcc(Cond::Ne, not_obj);
        // Objects are true, except the one with [[IsHTMLDDA]] (B.3.6.1).
        self.a.mov32_rm(Reg::Rdx, Mem::Base(slot, VAL_OFF_OBJ));
        self.a.mov32_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_HTML_DDA));
        self.a.cmp32_rr(Reg::Rdx, Reg::Rax);
        self.a.jcc(Cond::E, falsy);
        self.a.jmp(truthy);
        self.a.bind(not_obj);
        self.a.cmp32_r_imm32(Reg::Rax, TAG_STRING as i32);
        self.a.jcc(Cond::Ne, not_str);
        self.a.mov_rm(Reg::Rdx, Mem::Base(slot, VAL_OFF_NUM));
        self.a.cmp_m64_imm32(Mem::Base(Reg::Rdx, len_off), 0);
        self.a.jcc(Cond::E, falsy);
        self.a.jmp(truthy);
        self.a.bind(not_str);
        self.a.cmp32_r_imm32(Reg::Rax, TAG_NUMBER as i32);
        self.a.jcc(Cond::Ne, bail);
        self.a.movsd_xm(Xmm::Xmm0, Mem::Base(slot, VAL_OFF_NUM));
        self.a.xorpd_xx(Xmm::Xmm1, Xmm::Xmm1);
        self.a.ucomisd_xx(Xmm::Xmm0, Xmm::Xmm1);
        self.a.jcc(Cond::P, falsy);
        self.a.jcc(Cond::E, falsy);
        self.a.jmp(truthy);
    }

    /// Pops the top value (at `slot`, which this clobbers), dropping a string or BigInt.
    fn emit_pop_slot(&mut self, slot: Reg) {
        self.emit_drop_if_rc(slot);
        self.a.dec_r(R_VLEN);
    }

    fn emit_drop_if_rc(&mut self, slot_reg: Reg) {
        let drop_lbl = self.a.label();
        let str_lbl = self.a.label();
        let done_lbl = self.a.label();
        self.a.movzx_r_m8(Reg::Rax, Mem::Base(slot_reg, VAL_OFF_TAG));
        self.a.cmp32_r_imm32(Reg::Rax, TAG_STRING as i32);
        self.a.jcc(Cond::E, str_lbl);
        self.a.cmp32_r_imm32(Reg::Rax, TAG_BIGINT as i32);
        self.a.jcc(Cond::E, drop_lbl);
        self.a.jmp(done_lbl);

        // Inline Rc::drop fast path for shared strings (`strong_count > 1`: just decrement!).
        self.a.bind(str_lbl);
        self.a.mov_rm(Reg::Rcx, Mem::Base(slot_reg, VAL_OFF_NUM));
        self.a.mov_rm(Reg::R9, Mem::Base(Reg::Rcx, 0));
        self.a.cmp_r_imm32(Reg::R9, 1);
        self.a.jcc(Cond::Be, drop_lbl);
        self.a.dec_r(Reg::R9);
        self.a.mov_mr(Mem::Base(Reg::Rcx, 0), Reg::R9);
        self.a.jmp(done_lbl);

        let bridge = self.a.label();
        self.a.bind(drop_lbl);
        if slot_reg != Reg::Rax {
            self.a.mov_rr(Reg::Rax, slot_reg);
        }
        self.a.jmp(bridge);

        self.a.bind(done_lbl);
        self.cold.push(ColdStub::DropSlot { label: bridge, resume: done_lbl });
    }

    fn emit_push_clone_from(&mut self, src_reg: Reg) {
        debug_assert!(src_reg != Reg::Rax && src_reg != Reg::Rcx && src_reg != Reg::R9);
        let slow_clone = self.a.label();
        let str_clone = self.a.label();
        let copy_push = self.a.label();
        let done = self.a.label();
        self.a.movzx_r_m8(Reg::Rcx, Mem::Base(src_reg, VAL_OFF_TAG));
        self.a.cmp32_r_imm32(Reg::Rcx, TAG_STRING as i32);
        self.a.jcc(Cond::E, str_clone);
        self.a.cmp32_r_imm32(Reg::Rcx, TAG_BIGINT as i32);
        self.a.jcc(Cond::E, slow_clone);
        self.a.jmp(copy_push);

        // Inline Rc::clone for JsStr (`strong_count += 1` at `RcBox + 0`, zero C call!).
        self.a.bind(str_clone);
        self.a.mov_rm(Reg::Rax, Mem::Base(src_reg, VAL_OFF_NUM));
        self.a.mov_rm(Reg::R9, Mem::Base(Reg::Rax, 0));
        self.a.cmp_r_imm32(Reg::R9, 0x3FFF_FFFF);
        self.a.jcc(Cond::Ae, slow_clone);
        self.a.inc_r(Reg::R9);
        self.a.mov_mr(Mem::Base(Reg::Rax, 0), Reg::R9);

        self.a.bind(copy_push);
        self.a.movdqu_xm(Xmm::Xmm0, Mem::Base(src_reg, 0));
        self.emit_val_push_addr(Reg::Rcx);
        self.a.movdqu_mx(Mem::Base(Reg::Rcx, 0), Xmm::Xmm0);
        self.a.inc_r(R_VLEN);
        self.a.jmp(done);

        let bridge = self.a.label();
        self.a.bind(slow_clone);
        self.a.mov_rr(Reg::Rax, src_reg);
        self.a.jmp(bridge);

        self.a.bind(done);
        self.cold.push(ColdStub::PushClone { label: bridge, resume: done });
    }

    fn emit_load_reg_num(&mut self, slot: u16, dst_xmm: Xmm, miss: Label) {
        let off = (slot as i32) * VALUE_SIZE;
        self.a.cmp_m8_imm8(Mem::Base(R_REGS, off + VAL_OFF_TAG), TAG_NUMBER);
        self.a.jcc(Cond::Ne, miss);
        self.a.movsd_xm(dst_xmm, Mem::Base(R_REGS, off + VAL_OFF_NUM));
    }

    fn emit_load_fast_right(&mut self, op: Op, dst_xmm: Xmm, miss: Label) -> bool {
        match op {
            Op::CmpRR { b, .. } | Op::ArithRR { b, .. } | Op::CmpTR { b } | Op::ArithTR { b } => {
                if (b as u32) >= self.proto.nregs {
                    return false;
                }
                self.emit_load_reg_num(b, dst_xmm, miss);
                true
            }
            Op::CmpRI { imm, .. } | Op::ArithRI { imm, .. } | Op::CmpTI { imm } | Op::ArithTI { imm } => {
                let l = self.a.const_f64(imm as f64);
                self.a.movsd_x_label(dst_xmm, l);
                true
            }
            Op::CmpRK { k, .. } | Op::ArithRK { k, .. } | Op::CmpTK { k } | Op::ArithTK { k } => {
                match self.proto.consts.get(k as usize) {
                    Some(Value::Number(y)) => {
                        let l = self.a.const_f64(*y);
                        self.a.movsd_x_label(dst_xmm, l);
                        true
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    /// Converts `src` (`f64` in XMM) to JS `ToInt32` in `dst` (low 32 bits).
    /// Uses 64-bit `cvttsd2si` so all finite floats in `(-2^63, 2^63)` stay 100% inline!
    fn emit_to_int32(&mut self, dst: Reg, src: Xmm) {
        let slow = self.a.label();
        let done = self.a.label();
        self.a.cvttsd2si64(dst, src);
        self.a.mov_rr(Reg::R10, dst);
        self.a.neg_r(Reg::R10); // OF=1 iff dst == i64::MIN (NaN / Inf / out-of-i64-range)
        self.a.jcc(Cond::O, slow);
        self.a.bind(done);
        self.cold.push(ColdStub::ToInt32 { label: slow, resume: done, src, dst });
    }

    /// Converts `src` (`f64` in XMM) to JS `ToUint32` in `dst` (low 32 bits).
    fn emit_to_uint32(&mut self, dst: Reg, src: Xmm) {
        let slow = self.a.label();
        let done = self.a.label();
        self.a.cvttsd2si64(dst, src);
        self.a.mov_rr(Reg::R10, dst);
        self.a.neg_r(Reg::R10);
        self.a.jcc(Cond::O, slow);
        self.a.bind(done);
        self.cold.push(ColdStub::ToUint32 { label: slow, resume: done, src, dst });
    }

    fn emit_fast_arith_xmm(&mut self, arith_op: Op) -> bool {
        match arith_op {
            Op::Add => self.a.addsd_xx(Xmm::Xmm0, Xmm::Xmm1),
            Op::Sub => self.a.subsd_xx(Xmm::Xmm0, Xmm::Xmm1),
            Op::Mul => self.a.mulsd_xx(Xmm::Xmm0, Xmm::Xmm1),
            Op::Div => self.a.divsd_xx(Xmm::Xmm0, Xmm::Xmm1),
            Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr | Op::UShr => {
                self.a.movq_rx(Reg::R8, Xmm::Xmm1);
                self.emit_to_int32(Reg::R9, Xmm::Xmm0);
                self.a.movq_xr(Xmm::Xmm1, Reg::R8);
                self.emit_to_uint32(Reg::Rcx, Xmm::Xmm1);
                match arith_op {
                    Op::BitAnd => {
                        self.a.and32_rr(Reg::R9, Reg::Rcx);
                        self.a.cvtsi2sd32(Xmm::Xmm0, Reg::R9);
                    }
                    Op::BitOr => {
                        self.a.or32_rr(Reg::R9, Reg::Rcx);
                        self.a.cvtsi2sd32(Xmm::Xmm0, Reg::R9);
                    }
                    Op::BitXor => {
                        self.a.xor32_rr(Reg::R9, Reg::Rcx);
                        self.a.cvtsi2sd32(Xmm::Xmm0, Reg::R9);
                    }
                    Op::Shl => {
                        self.a.shl32_r_cl(Reg::R9);
                        self.a.cvtsi2sd32(Xmm::Xmm0, Reg::R9);
                    }
                    Op::Shr => {
                        self.a.sar32_r_cl(Reg::R9);
                        self.a.cvtsi2sd32(Xmm::Xmm0, Reg::R9);
                    }
                    Op::UShr => {
                        self.a.shr32_r_cl(Reg::R9);
                        self.a.mov32_rr(Reg::R9, Reg::R9);
                        self.a.cvtsi2sd64(Xmm::Xmm0, Reg::R9);
                    }
                    _ => unreachable!(),
                }
            }
            _ => return false,
        }
        true
    }

    fn emit_jump_if_not_cmp_xmm(&mut self, cmp: u8, target: Label) {
        match cmp {
            0 => {
                self.a.ucomisd_xx(Xmm::Xmm1, Xmm::Xmm0);
                self.a.jcc(Cond::Be, target);
            }
            1 => {
                self.a.ucomisd_xx(Xmm::Xmm0, Xmm::Xmm1);
                self.a.jcc(Cond::Be, target);
            }
            2 => {
                self.a.ucomisd_xx(Xmm::Xmm1, Xmm::Xmm0);
                self.a.jcc(Cond::B, target);
            }
            3 => {
                self.a.ucomisd_xx(Xmm::Xmm0, Xmm::Xmm1);
                self.a.jcc(Cond::B, target);
            }
            4 => {
                self.a.ucomisd_xx(Xmm::Xmm0, Xmm::Xmm1);
                self.a.jcc(Cond::P, target);
                self.a.jcc(Cond::Ne, target);
            }
            _ => {
                let next = self.a.label();
                self.a.ucomisd_xx(Xmm::Xmm0, Xmm::Xmm1);
                self.a.jcc(Cond::P, next);
                self.a.jcc(Cond::E, target);
                self.a.bind(next);
            }
        }
    }

    fn emit_cmp_bool_xmm(&mut self, cmp: u8, dst_addr: Mem) {
        let is_true = self.a.label();
        let done = self.a.label();
        let is_false = self.a.label();
        match cmp {
            0 => {
                self.a.ucomisd_xx(Xmm::Xmm1, Xmm::Xmm0);
                self.a.jcc(Cond::A, is_true);
            }
            1 => {
                self.a.ucomisd_xx(Xmm::Xmm0, Xmm::Xmm1);
                self.a.jcc(Cond::A, is_true);
            }
            2 => {
                self.a.ucomisd_xx(Xmm::Xmm1, Xmm::Xmm0);
                self.a.jcc(Cond::Ae, is_true);
            }
            3 => {
                self.a.ucomisd_xx(Xmm::Xmm0, Xmm::Xmm1);
                self.a.jcc(Cond::Ae, is_true);
            }
            4 => {
                self.a.ucomisd_xx(Xmm::Xmm0, Xmm::Xmm1);
                self.a.jcc(Cond::P, is_false);
                self.a.jcc(Cond::E, is_true);
            }
            _ => {
                self.a.ucomisd_xx(Xmm::Xmm0, Xmm::Xmm1);
                self.a.jcc(Cond::P, is_true);
                self.a.jcc(Cond::Ne, is_true);
            }
        }
        self.a.bind(is_false);
        self.emit_store_const_16(dst_addr, TAG_BOOL as u64, 0, Xmm::Xmm2);
        self.a.jmp(done);
        self.a.bind(is_true);
        self.emit_store_const_16(dst_addr, (TAG_BOOL as u64) | (1u64 << 8), 0, Xmm::Xmm2);
        self.a.bind(done);
    }

    /// Loads `&heap.objects[id_reg]` into `dst` (using `scratch` for `objs_ptr`), jumping to `slow` on OOB.
    fn emit_obj_ptr(&mut self, dst: Reg, id_reg: Reg, scratch: Reg, slow: Label) {
        self.a.cmp_r_m64(id_reg, Mem::Base(R_CTX, CTX_OFF_OBJS_LEN));
        self.a.jcc(Cond::Ae, slow);
        self.a.imul_r_imm32(dst, id_reg, self.layout.obj_size);
        self.a.mov_rm(scratch, Mem::Base(R_CTX, CTX_OFF_OBJS_PTR));
        self.a.add_rr(dst, scratch);
    }

    /// Walks `hops` parent links from `ctx.cur_env` and loads `&env.slot[slot]` (`*mut Option<Value>`)
    /// into `Reg::R8`, jumping to `slow` if any env/parent/slot is out of bounds.
    /// Clobbers `Rax`, `Rdx`, `R8`, `R9`, `R11`.
    fn emit_env_slot_ptr(&mut self, hops: u16, slot: u16, slow: Label) {
        let l = self.layout;
        self.a.mov32_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_CUR_ENV));
        self.a.cmp_r_m64(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_ENVS_LEN));
        self.a.jcc(Cond::Ae, slow);
        self.a.mov_rm(Reg::R11, Mem::Base(R_CTX, CTX_OFF_ENVS_PTR));
        self.a.imul_r_imm32(Reg::Rdx, Reg::Rax, l.env_size);
        self.a.add_rr(Reg::Rdx, Reg::R11);
        for _ in 0..hops {
            self.a.cmp_m8_imm8(Mem::Base(Reg::Rdx, l.env_parent + l.opt_env_tag_off), l.opt_env_tag_some);
            self.a.jcc(Cond::Ne, slow);
            self.a.mov32_rm(Reg::Rax, Mem::Base(Reg::Rdx, l.env_parent + l.opt_env_val_off));
            self.a.cmp_r_m64(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_ENVS_LEN));
            self.a.jcc(Cond::Ae, slow);
            self.a.imul_r_imm32(Reg::Rdx, Reg::Rax, l.env_size);
            self.a.add_rr(Reg::Rdx, Reg::R11);
        }
        if slot == 0 {
            let use_vec = self.a.label();
            let have_ptr = self.a.label();
            self.a.cmp_m8_imm8(Mem::Base(Reg::Rdx, l.env_inline_one), 0);
            self.a.jcc(Cond::E, use_vec);
            self.a.lea(Reg::R8, Mem::Base(Reg::Rdx, l.env_inline));
            self.a.jmp(have_ptr);
            self.a.bind(use_vec);
            self.a.mov_r_imm32(Reg::R9, 0);
            self.a.cmp_r_m64(Reg::R9, Mem::Base(Reg::Rdx, l.env_slots + l.vec_len));
            self.a.jcc(Cond::Ae, slow);
            self.a.mov_rm(Reg::R8, Mem::Base(Reg::Rdx, l.env_slots + l.vec_ptr));
            self.a.bind(have_ptr);
        } else {
            self.a.mov_r_imm32(Reg::R9, slot as u32);
            self.a.cmp_r_m64(Reg::R9, Mem::Base(Reg::Rdx, l.env_slots + l.vec_len));
            self.a.jcc(Cond::Ae, slow);
            self.a.mov_rm(Reg::R8, Mem::Base(Reg::Rdx, l.env_slots + l.vec_ptr));
            let soff = (slot as i32) * VALUE_SIZE;
            self.a.add_r_imm32(Reg::R8, soff);
        }
    }

    /// Inline monomorphic `PropIc` read (loads 16-byte trivial Value into `xmm0`, plus `.length` for Array/TypedArray).
    /// Handles own properties (`holder == u32::MAX`) and 1-hop direct-prototype properties
    /// (`holder == obj.proto`, both shaped and dictionary-mode prototypes).
    fn emit_inline_prop_read_v2(&mut self, ic: u32, hit: Label, slow: Label) {
        let l = self.layout;
        self.emit_obj_ptr(Reg::Rdx, Reg::Rax, Reg::R11, slow);
        self.a.cmp_m8_imm8(Mem::Base(Reg::Rdx, l.obj_has_host_hooks), 0);
        self.a.jcc(Cond::Ne, slow);
        self.a.cmp_m8_imm8(Mem::Base(Reg::Rdx, l.obj_kind + l.kind_tag_off), l.kind_tag_proxy);
        self.a.jcc(Cond::E, slow);

        let is_length = self.proto.ics.get(ic as usize).is_some_and(|e| e.name == atoms::LENGTH);
        if is_length {
            let not_arr = self.a.label();
            self.a.cmp_m8_imm8(Mem::Base(Reg::Rdx, l.obj_kind + l.kind_tag_off), l.kind_tag_array);
            self.a.jcc(Cond::Ne, not_arr);
            self.a.mov32_rm(Reg::Rax, Mem::Base(Reg::Rdx, l.obj_kind + l.kind_array_off + l.arr_len));
            self.a.cvtsi2sd64(Xmm::Xmm1, Reg::Rax);
            let tag_l = self.const_tag_num();
            self.a.movsd_x_label(Xmm::Xmm0, tag_l);
            self.a.punpcklqdq(Xmm::Xmm0, Xmm::Xmm1);
            self.a.jmp(hit);

            self.a.bind(not_arr);
            let not_ta = self.a.label();
            self.a.cmp_m8_imm8(Mem::Base(Reg::Rdx, l.obj_kind + l.kind_tag_off), l.kind_tag_typed_array);
            self.a.jcc(Cond::Ne, not_ta);
            // Only while `length` still reaches the intrinsic getter (an own `length`, a replaced
            // prototype or a redefined getter go the slow way, which also refreshes the check).
            emit_ta_length_guard(&mut self.a, l, Reg::Rdx, Reg::R9, Reg::R10, slow);
            self.a.mov_rm(Reg::R8, Mem::Base(Reg::Rdx, l.obj_kind + l.kind_ta_box_off));
            self.a.cmp_m8_imm8(Mem::Base(Reg::R8, l.ta_tracking), 0);
            self.a.jcc(Cond::Ne, slow);
            self.a.mov32_rm(Reg::R9, Mem::Base(Reg::R8, l.ta_buffer));
            self.emit_obj_ptr(Reg::R9, Reg::R9, Reg::R11, slow);
            self.a.cmp_m8_imm8(Mem::Base(Reg::R9, l.obj_kind + l.kind_tag_off), l.kind_tag_array_buffer);
            self.a.jcc(Cond::Ne, slow);
            self.a.mov_rm(Reg::R9, Mem::Base(Reg::R9, l.obj_kind + l.kind_ab_box_off));
            self.a.cmp_m8_imm8(Mem::Base(Reg::R9, l.buf_detached), 0);
            self.a.jcc(Cond::Ne, slow);
            self.a.cmp_m8_imm8(Mem::Base(Reg::R9, l.buf_max_tag), l.buf_max_none_tag);
            self.a.jcc(Cond::Ne, slow);
            self.a.mov_rm(Reg::Rax, Mem::Base(Reg::R8, l.ta_len));
            self.a.cvtsi2sd64(Xmm::Xmm1, Reg::Rax);
            let tag_l = self.const_tag_num();
            self.a.movsd_x_label(Xmm::Xmm0, tag_l);
            self.a.punpcklqdq(Xmm::Xmm0, Xmm::Xmm1);
            self.a.jmp(hit);

            self.a.bind(not_ta);
        }

        let is_lazy_fn_key = self
            .proto
            .ics
            .get(ic as usize)
            .is_some_and(|e| e.name == atoms::NAME || e.name == atoms::LENGTH || e.name == atoms::PROTOTYPE);
        if is_lazy_fn_key {
            self.a.cmp_m8_imm8(Mem::Base(Reg::Rdx, l.obj_kind + l.kind_tag_off), l.kind_tag_closure);
            self.a.jcc(Cond::E, slow);
        }

        // r8 = &code.ics[ic]
        self.a.mov_rm(Reg::R8, Mem::Base(R_CTX, CTX_OFF_ICS_PTR));
        let ic_off = (ic as i32) * l.ic_size;
        if ic_off != 0 {
            self.a.add_r_imm32(Reg::R8, ic_off);
        }
        // Check receiver shape token (empty PropMap has token 1 when shape == None && dict == None;
        // dictionary-mode receiver own properties are handled via `recv_dict`).
        let recv_dict = self.a.label();
        let read_holder = self.a.label();
        let read_prop = self.a.label();
        let holder_dict = self.a.label();
        let read_dict_slot = self.a.label();
        self.a.mov_rm(Reg::R10, Mem::Base(Reg::Rdx, l.obj_props + l.pmap_dict));
        self.a.test_rr(Reg::R10, Reg::R10);
        self.a.jcc(Cond::Ne, recv_dict);
        self.a.mov_rm(Reg::R9, Mem::Base(Reg::Rdx, l.obj_props + l.pmap_shape));
        let empty_shape = self.a.label();
        let cmp_shape = self.a.label();
        self.a.test_rr(Reg::R9, Reg::R9);
        self.a.jcc(Cond::E, empty_shape);
        self.a.add_r_imm32(Reg::R9, l.rc_data_off);
        self.a.jmp(cmp_shape);
        self.a.bind(empty_shape);
        self.a.mov_r_imm32(Reg::R9, 1);
        self.a.bind(cmp_shape);
        self.a.cmp_r_m64(Reg::R9, Mem::Base(Reg::R8, l.ic_shape));
        self.a.jcc(Cond::Ne, slow);

        // Check holder: u32::MAX (own) vs direct prototype `obj.proto == Some(holder)`.
        self.a.mov32_rm(Reg::R10, Mem::Base(Reg::R8, l.ic_holder));
        self.a.cmp32_r_imm32(Reg::R10, -1); // u32::MAX
        self.a.jcc(Cond::E, read_holder); // rdx is already receiver!

        // Direct 1-hop prototype: verify `obj.proto == Some(ObjId(r10))`.
        // (`IC_DEEP` / `IC_ADD` never match a live `ObjId` and fall through to `slow`.)
        self.a.cmp_m8_imm8(Mem::Base(Reg::Rdx, l.obj_proto + l.opt_obj_tag_off), l.opt_obj_tag_some);
        self.a.jcc(Cond::Ne, slow);
        self.a.mov32_rm(Reg::R9, Mem::Base(Reg::Rdx, l.obj_proto + l.opt_obj_val_off));
        self.a.cmp32_rr(Reg::R9, Reg::R10);
        self.a.jcc(Cond::Ne, slow);

        // rdx = &objects[holder]
        self.emit_obj_ptr(Reg::Rdx, Reg::R10, Reg::R11, slow);
        self.a.cmp_m8_imm8(Mem::Base(Reg::Rdx, l.obj_has_host_hooks), 0);
        self.a.jcc(Cond::Ne, slow);
        self.a.cmp_m8_imm8(Mem::Base(Reg::Rdx, l.obj_kind + l.kind_tag_off), l.kind_tag_proxy);
        self.a.jcc(Cond::E, slow);
        if is_lazy_fn_key {
            self.a.cmp_m8_imm8(Mem::Base(Reg::Rdx, l.obj_kind + l.kind_tag_off), l.kind_tag_closure);
            self.a.jcc(Cond::E, slow);
        }
        self.a.mov_rm(Reg::R10, Mem::Base(Reg::Rdx, l.obj_props + l.pmap_dict));
        self.a.test_rr(Reg::R10, Reg::R10);
        self.a.jcc(Cond::Ne, holder_dict);
        self.a.mov_rm(Reg::R9, Mem::Base(Reg::Rdx, l.obj_props + l.pmap_shape));
        self.a.test_rr(Reg::R9, Reg::R9);
        self.a.jcc(Cond::E, slow);
        self.a.add_r_imm32(Reg::R9, l.rc_data_off);
        self.a.cmp_r_m64(Reg::R9, Mem::Base(Reg::R8, l.ic_holder_shape));
        self.a.jcc(Cond::Ne, slow);

        self.a.bind(read_holder);
        self.a.mov32_rm(Reg::R9, Mem::Base(Reg::R8, l.ic_slot));
        self.a.cmp_r_m64(Reg::R9, Mem::Base(Reg::Rdx, l.obj_props + l.pmap_vals_len));
        self.a.jcc(Cond::Ae, slow);
        self.a.mov_rm(Reg::R10, Mem::Base(Reg::Rdx, l.obj_props + l.pmap_vals_ptr));
        self.a.imul_r_imm32(Reg::R9, Reg::R9, l.prop_size);
        self.a.add_rr(Reg::R9, Reg::R10);
        self.a.jmp(read_prop);

        self.a.bind(recv_dict);
        // Dictionary-mode receiver own property (e.g. globalThis, prototypes, post-delete objects):
        // r10 = &Dict, r8 = &ic.
        self.a.cmp_m32_imm32(Mem::Base(Reg::R8, l.ic_holder), u32::MAX);
        self.a.jcc(Cond::Ne, slow);
        self.a.mov_rm(Reg::R9, Mem::Base(Reg::R10, l.dict_token));
        self.a.cmp_r_m64(Reg::R9, Mem::Base(Reg::R8, l.ic_shape));
        self.a.jcc(Cond::Ne, slow);
        self.a.jmp(read_dict_slot);

        self.a.bind(holder_dict);
        // Dictionary-mode prototype (e.g. Array.prototype, String.prototype, Object.prototype):
        // r10 = &Dict
        self.a.mov_rm(Reg::R9, Mem::Base(Reg::R10, l.dict_token));
        self.a.cmp_r_m64(Reg::R9, Mem::Base(Reg::R8, l.ic_holder_shape));
        self.a.jcc(Cond::Ne, slow);

        self.a.bind(read_dict_slot);
        self.a.mov32_rm(Reg::R9, Mem::Base(Reg::R8, l.ic_slot));
        self.a.cmp_r_m64(Reg::R9, Mem::Base(Reg::R10, l.dict_entries + l.vec_len));
        self.a.jcc(Cond::Ae, slow);
        self.a.mov_rm(Reg::R11, Mem::Base(Reg::R10, l.dict_entries + l.vec_ptr));
        self.a.imul_r_imm32(Reg::R9, Reg::R9, l.dict_entry_size);
        self.a.add_rr(Reg::R9, Reg::R11);
        self.a.cmp_m8_imm8(Mem::Base(Reg::R9, l.dict_entry_tag_off), l.dict_entry_tag_some);
        self.a.jcc(Cond::Ne, slow);
        if l.dict_entry_prop_off != 0 {
            self.a.add_r_imm32(Reg::R9, l.dict_entry_prop_off);
        }

        self.a.bind(read_prop);
        // Must be Slot::Data and non-Rc value (Rc falls back to slow path for safe clone).
        self.a.cmp_m8_imm8(Mem::Base(Reg::R9, l.prop_slot + l.slot_tag_off), l.slot_tag_data);
        self.a.jcc(Cond::Ne, slow);
        let val_off = l.prop_slot + l.slot_data_val_off;
        self.a.movzx_r_m8(Reg::Rax, Mem::Base(Reg::R9, val_off + VAL_OFF_TAG));
        self.a.cmp32_r_imm32(Reg::Rax, TAG_STRING as i32);
        self.a.jcc(Cond::E, slow);
        self.a.cmp32_r_imm32(Reg::Rax, TAG_BIGINT as i32);
        self.a.jcc(Cond::E, slow);
        self.a.movdqu_xm(Xmm::Xmm0, Mem::Base(Reg::R9, val_off));
        self.a.jmp(hit);
    }

    fn compile_op(&mut self, pc: usize) {
        let op = self.proto.ops[pc];
        match op {
            Op::Nop | Op::Debugger => {}

            Op::Undef => {
                self.ensure_stack(1);
                self.emit_val_push_addr(Reg::Rcx);
                self.emit_store_const_16(Mem::Base(Reg::Rcx, 0), TAG_UNDEFINED as u64, 0, Xmm::Xmm0);
                self.a.inc_r(R_VLEN);
            }
            Op::Null => {
                self.ensure_stack(1);
                self.emit_val_push_addr(Reg::Rcx);
                self.emit_store_const_16(Mem::Base(Reg::Rcx, 0), TAG_NULL as u64, 0, Xmm::Xmm0);
                self.a.inc_r(R_VLEN);
            }
            Op::True => {
                self.ensure_stack(1);
                self.emit_val_push_addr(Reg::Rcx);
                self.emit_store_const_16(Mem::Base(Reg::Rcx, 0), (TAG_BOOL as u64) | (1u64 << 8), 0, Xmm::Xmm0);
                self.a.inc_r(R_VLEN);
            }
            Op::False => {
                self.ensure_stack(1);
                self.emit_val_push_addr(Reg::Rcx);
                self.emit_store_const_16(Mem::Base(Reg::Rcx, 0), TAG_BOOL as u64, 0, Xmm::Xmm0);
                self.a.inc_r(R_VLEN);
            }
            Op::Int(i) => {
                self.ensure_stack(1);
                self.emit_val_push_addr(Reg::Rcx);
                self.emit_store_const_16(Mem::Base(Reg::Rcx, 0), TAG_NUMBER as u64, (i as f64).to_bits(), Xmm::Xmm0);
                self.a.inc_r(R_VLEN);
            }
            Op::Const(i) => {
                if let Some(v) = self.proto.consts.get(i as usize) {
                    match v {
                        Value::Number(n) => {
                            self.ensure_stack(1);
                            self.emit_val_push_addr(Reg::Rcx);
                            self.emit_store_const_16(Mem::Base(Reg::Rcx, 0), TAG_NUMBER as u64, n.to_bits(), Xmm::Xmm0);
                            self.a.inc_r(R_VLEN);
                        }
                        Value::Undefined => {
                            self.ensure_stack(1);
                            self.emit_val_push_addr(Reg::Rcx);
                            self.emit_store_const_16(Mem::Base(Reg::Rcx, 0), TAG_UNDEFINED as u64, 0, Xmm::Xmm0);
                            self.a.inc_r(R_VLEN);
                        }
                        Value::Null => {
                            self.ensure_stack(1);
                            self.emit_val_push_addr(Reg::Rcx);
                            self.emit_store_const_16(Mem::Base(Reg::Rcx, 0), TAG_NULL as u64, 0, Xmm::Xmm0);
                            self.a.inc_r(R_VLEN);
                        }
                        Value::Bool(b) => {
                            self.ensure_stack(1);
                            self.emit_val_push_addr(Reg::Rcx);
                            self.emit_store_const_16(Mem::Base(Reg::Rcx, 0), (TAG_BOOL as u64) | ((*b as u64) << 8), 0, Xmm::Xmm0);
                            self.a.inc_r(R_VLEN);
                        }
                        Value::String(_) => {
                            // Inline Rc::clone for string literals (zero C-ABI sync/refresh).
                            self.ensure_stack(1);
                            self.a.mov_rm(Reg::R8, Mem::Base(R_CTX, CTX_OFF_CONSTS_PTR));
                            let off = (i as i32) * VALUE_SIZE;
                            if off != 0 {
                                self.a.add_r_imm32(Reg::R8, off);
                            }
                            let slow = self.a.label();
                            let done = self.a.label();
                            self.a.mov_rm(Reg::Rax, Mem::Base(Reg::R8, VAL_OFF_NUM));
                            self.a.mov_rm(Reg::R9, Mem::Base(Reg::Rax, 0));
                            self.a.cmp_r_imm32(Reg::R9, 0x3FFF_FFFF);
                            self.a.jcc(Cond::Ae, slow);
                            self.a.inc_r(Reg::R9);
                            self.a.mov_mr(Mem::Base(Reg::Rax, 0), Reg::R9);
                            self.a.movdqu_xm(Xmm::Xmm0, Mem::Base(Reg::R8, 0));
                            self.emit_val_push_addr(Reg::Rcx);
                            self.a.movdqu_mx(Mem::Base(Reg::Rcx, 0), Xmm::Xmm0);
                            self.a.inc_r(R_VLEN);
                            self.a.jmp(done);
                            let bridge = self.a.label();
                            self.a.bind(slow);
                            self.a.mov_rr(Reg::Rax, Reg::R8);
                            self.a.jmp(bridge);
                            self.a.bind(done);
                            self.cold.push(ColdStub::PushClone { label: bridge, resume: done });
                        }
                        _ => {
                            self.a.mov_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_CONSTS_PTR));
                            let off = (i as i32) * VALUE_SIZE;
                            if off != 0 {
                                self.a.add_r_imm32(Reg::Rax, off);
                            }
                            let stub = self.a.label();
                            let resume = self.a.label();
                            self.a.jmp(stub);
                            self.a.bind(resume);
                            self.cold.push(ColdStub::PushClone { label: stub, resume });
                        }
                    }
                } else {
                    self.emit_bailout(pc);
                }
            }

            Op::Pop => {
                let underflow = self.a.label();
                self.a.cmp_r_m64(R_VLEN, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.jcc(Cond::Be, underflow);
                self.a.dec_r(R_VLEN);
                self.emit_val_push_addr(Reg::R8);
                self.emit_drop_if_rc(Reg::R8);
                self.a.bind(underflow);
            }

            Op::Dup => {
                let bail = self.bailout_label(pc);
                self.a.cmp_r_m64(R_VLEN, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.jcc(Cond::Be, bail);
                self.ensure_stack(1);
                self.emit_val_slot_addr(Reg::R8, 1);
                self.emit_push_clone_from(Reg::R8);
            }

            Op::Dup2 => {
                let bail = self.bailout_label(pc);
                self.a.mov_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.add_r_imm32(Reg::Rax, 2);
                self.a.cmp_rr(R_VLEN, Reg::Rax);
                self.a.jcc(Cond::B, bail);
                self.ensure_stack(2);
                self.emit_val_slot_addr(Reg::R8, 2);
                self.emit_push_clone_from(Reg::R8);
                self.emit_val_slot_addr(Reg::R8, 2); // original top is now at depth 2
                self.emit_push_clone_from(Reg::R8);
            }

            Op::Swap => {
                let done = self.a.label();
                self.a.mov_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.add_r_imm32(Reg::Rax, 2);
                self.a.cmp_rr(R_VLEN, Reg::Rax);
                self.a.jcc(Cond::B, done);
                self.emit_val_slot_addr(Reg::Rcx, 2);
                self.a.movdqu_xm(Xmm::Xmm0, Mem::Base(Reg::Rcx, 0));
                self.a.movdqu_xm(Xmm::Xmm1, Mem::Base(Reg::Rcx, VALUE_SIZE));
                self.a.movdqu_mx(Mem::Base(Reg::Rcx, 0), Xmm::Xmm1);
                self.a.movdqu_mx(Mem::Base(Reg::Rcx, VALUE_SIZE), Xmm::Xmm0);
                self.a.bind(done);
            }

            Op::DupAt(d) => {
                if d > 65_535 {
                    self.emit_bailout(pc);
                    return;
                }
                let needed = (d as i32) + 1;
                let bail = self.bailout_label(pc);
                self.a.mov_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.add_r_imm32(Reg::Rax, needed);
                self.a.cmp_rr(R_VLEN, Reg::Rax);
                self.a.jcc(Cond::B, bail);
                self.ensure_stack(1);
                self.emit_val_slot_addr(Reg::R8, needed);
                self.emit_push_clone_from(Reg::R8);
            }

            Op::Rot3 => {
                let done = self.a.label();
                self.a.mov_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.add_r_imm32(Reg::Rax, 3);
                self.a.cmp_rr(R_VLEN, Reg::Rax);
                self.a.jcc(Cond::B, done);
                self.emit_val_slot_addr(Reg::Rcx, 3);
                self.a.movdqu_xm(Xmm::Xmm0, Mem::Base(Reg::Rcx, 0));
                self.a.movdqu_xm(Xmm::Xmm1, Mem::Base(Reg::Rcx, VALUE_SIZE));
                self.a.movdqu_xm(Xmm::Xmm2, Mem::Base(Reg::Rcx, 2 * VALUE_SIZE));
                self.a.movdqu_mx(Mem::Base(Reg::Rcx, 0), Xmm::Xmm2);
                self.a.movdqu_mx(Mem::Base(Reg::Rcx, VALUE_SIZE), Xmm::Xmm0);
                self.a.movdqu_mx(Mem::Base(Reg::Rcx, 2 * VALUE_SIZE), Xmm::Xmm1);
                self.a.bind(done);
            }

            Op::LoadThis => {
                self.ensure_stack(1);
                self.a.mov_rm(Reg::R8, Mem::Base(R_CTX, CTX_OFF_THIS_PTR));
                self.emit_push_clone_from(Reg::R8);
            }

            // ---- Environment locals & globals ----
            Op::CopyEnv => {
                self.emit_call_void1(jit_copy_env as *const () as usize);
            }
            Op::GetIter => {
                self.emit_call_helper2(jit_get_iter as *const () as usize, pc as u64);
            }
            Op::IterClose => {
                self.emit_call_helper2(jit_iter_close as *const () as usize, pc as u64);
            }
            Op::PushIterClose => {
                self.emit_call_void1(jit_push_iter_close as *const () as usize);
            }
            Op::PushCatch(target) => {
                self.emit_call_void2(jit_push_catch as *const () as usize, target as u64);
            }
            Op::PushFinally(target) => {
                self.emit_call_void2(jit_push_finally as *const () as usize, target as u64);
            }
            Op::EndFinally => {
                self.emit_call_helper2(jit_end_finally as *const () as usize, pc as u64);
            }
            Op::PopHandler => {
                self.emit_call_void1(jit_pop_handler as *const () as usize);
            }
            Op::IterNext(t) => {
                if (t as usize) <= self.proto.ops.len() {
                    let stub = self.a.label();
                    let resume = self.a.label();
                    let matchall_sum = self.detect_matchall_sum_cap_len(pc);
                    self.cold.push(ColdStub::CallIterNext {
                        label: stub,
                        resume,
                        done_target: self.pc_labels[t as usize],
                        pc,
                        matchall_sum,
                    });
                    self.a.jmp(stub);
                    self.a.bind(resume);
                } else {
                    self.emit_bailout(pc);
                }
            }
            Op::GetLocal { hops: hops @ 0..=2, slot } | Op::GetLocalChecked { hops: hops @ 0..=2, slot, .. } => {
                let check_name = match op {
                    Op::GetLocalChecked { name, .. } => name,
                    _ => u32::MAX,
                };
                let slow = self.a.label();
                let done = self.a.label();
                self.ensure_stack(1);
                self.emit_env_slot_ptr(hops, slot, slow);
                self.a.cmp_m8_imm8(Mem::Base(Reg::R8, VAL_OFF_TAG), TAG_NONE);
                self.a.jcc(Cond::E, slow);
                self.emit_push_clone_from(Reg::R8);
                self.a.jmp(done);

                self.a.bind(slow);
                let hs = ((hops as u32) << 16) | (slot as u32);
                self.emit_call_helper4(jit_get_local as *const () as usize, pc as u64, hs as u64, check_name as u64);
                self.a.bind(done);
            }
            Op::GetLocal { hops, slot } => {
                let hs = ((hops as u32) << 16) | (slot as u32);
                self.emit_call_helper4(jit_get_local as *const () as usize, pc as u64, hs as u64, u32::MAX as u64);
            }
            Op::GetLocalChecked { hops, slot, name } => {
                let hs = ((hops as u32) << 16) | (slot as u32);
                self.emit_call_helper4(jit_get_local as *const () as usize, pc as u64, hs as u64, name as u64);
            }
            Op::SetLocal { hops: hops @ 0..=2, slot } | Op::SetLocalChecked { hops: hops @ 0..=2, slot, .. } => {
                let check_name = match op {
                    Op::SetLocalChecked { name, .. } => name,
                    _ => u32::MAX,
                };
                let slow = self.a.label();
                let done = self.a.label();
                self.a.cmp_r_m64(R_VLEN, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.jcc(Cond::Be, slow);
                self.emit_env_slot_ptr(hops, slot, slow);
                self.a.movzx_r_m8(Reg::Rax, Mem::Base(Reg::R8, VAL_OFF_TAG));
                if check_name != u32::MAX {
                    self.a.cmp32_r_imm32(Reg::Rax, TAG_NONE as i32);
                    self.a.jcc(Cond::E, slow);
                }
                self.a.cmp32_r_imm32(Reg::Rax, TAG_STRING as i32);
                self.a.jcc(Cond::E, slow);
                self.a.cmp32_r_imm32(Reg::Rax, TAG_BIGINT as i32);
                self.a.jcc(Cond::E, slow);
                self.a.dec_r(R_VLEN);
                self.emit_val_push_addr(Reg::Rcx);
                self.a.movdqu_xm(Xmm::Xmm0, Mem::Base(Reg::Rcx, 0));
                self.a.movdqu_mx(Mem::Base(Reg::R8, 0), Xmm::Xmm0);
                self.a.jmp(done);

                self.a.bind(slow);
                let hs = ((hops as u32) << 16) | (slot as u32);
                self.emit_call_helper4(jit_set_local as *const () as usize, pc as u64, hs as u64, check_name as u64);
                self.a.bind(done);
            }
            Op::SetLocal { hops, slot } => {
                let hs = ((hops as u32) << 16) | (slot as u32);
                self.emit_call_helper4(jit_set_local as *const () as usize, pc as u64, hs as u64, u32::MAX as u64);
            }
            Op::SetLocalChecked { hops, slot, name } => {
                let hs = ((hops as u32) << 16) | (slot as u32);
                self.emit_call_helper4(jit_set_local as *const () as usize, pc as u64, hs as u64, name as u64);
            }
            Op::IncLocal { hops: hops @ 0..=2, slot, .. } | Op::DecLocal { hops: hops @ 0..=2, slot, .. } => {
                let inc = matches!(op, Op::IncLocal { .. });
                let bail = self.bailout_label(pc);
                self.emit_env_slot_ptr(hops, slot, bail);
                self.a.cmp_m8_imm8(Mem::Base(Reg::R8, VAL_OFF_TAG), TAG_NUMBER);
                self.a.jcc(Cond::Ne, bail);
                self.a.movsd_xm(Xmm::Xmm0, Mem::Base(Reg::R8, VAL_OFF_NUM));
                let one = self.const_one();
                if inc {
                    self.a.addsd_x_label(Xmm::Xmm0, one);
                } else {
                    self.a.movsd_x_label(Xmm::Xmm1, one);
                    self.a.subsd_xx(Xmm::Xmm0, Xmm::Xmm1);
                }
                self.emit_store_num_16(Mem::Base(Reg::R8, 0), Xmm::Xmm0, Xmm::Xmm2);
            }
            Op::GetGlobal(ic) | Op::GetGlobalOpt(ic) => {
                let must_exist = u64::from(matches!(op, Op::GetGlobal(_)));
                let l = self.layout;
                let slow = self.a.label();
                let done = self.a.label();
                self.ensure_stack(1);
                // r8 = &code.ics[ic]
                self.a.mov_rm(Reg::R8, Mem::Base(R_CTX, CTX_OFF_ICS_PTR));
                let ic_off = (ic as i32) * l.ic_size;
                if ic_off != 0 {
                    self.a.add_r_imm32(Reg::R8, ic_off);
                }
                // Check ic.holder == global_lex_gen
                self.a.mov32_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_GLOBAL_LEX_GEN));
                self.a.mov32_rm(Reg::Rcx, Mem::Base(Reg::R8, l.ic_holder));
                self.a.cmp32_rr(Reg::Rax, Reg::Rcx);
                self.a.jcc(Cond::Ne, slow);

                // Load global object (usually in dictionary mode!)
                self.a.mov32_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_GLOBAL_OBJ));
                self.emit_obj_ptr(Reg::Rdx, Reg::Rax, Reg::R11, slow);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rdx, l.obj_has_host_hooks), 0);
                self.a.jcc(Cond::Ne, slow);

                // r9 = dict ptr (non-null for dictionary-mode global)
                self.a.mov_rm(Reg::R9, Mem::Base(Reg::Rdx, l.obj_props + l.pmap_dict));
                self.a.test_rr(Reg::R9, Reg::R9);
                self.a.jcc(Cond::E, slow);
                // Check dict.token == ic.shape
                self.a.mov_rm(Reg::Rax, Mem::Base(Reg::R9, l.dict_token));
                self.a.cmp_r_m64(Reg::Rax, Mem::Base(Reg::R8, l.ic_shape));
                self.a.jcc(Cond::Ne, slow);
                // Check slot < dict.entries.len()
                self.a.mov32_rm(Reg::R10, Mem::Base(Reg::R8, l.ic_slot));
                self.a.cmp_r_m64(Reg::R10, Mem::Base(Reg::R9, l.dict_entries + l.vec_len));
                self.a.jcc(Cond::Ae, slow);
                // entry = dict.entries.ptr + slot * dict_entry_size
                self.a.mov_rm(Reg::R11, Mem::Base(Reg::R9, l.dict_entries + l.vec_ptr));
                self.a.imul_r_imm32(Reg::R10, Reg::R10, l.dict_entry_size);
                self.a.add_rr(Reg::R10, Reg::R11);
                // Check Some tag
                self.a.cmp_m8_imm8(Mem::Base(Reg::R10, l.dict_entry_tag_off), l.dict_entry_tag_some);
                self.a.jcc(Cond::Ne, slow);
                // r9 = &entry.prop
                self.a.lea(Reg::R9, Mem::Base(Reg::R10, l.dict_entry_prop_off));
                self.a.cmp_m8_imm8(Mem::Base(Reg::R9, l.prop_slot + l.slot_tag_off), l.slot_tag_data);
                self.a.jcc(Cond::Ne, slow);
                let val_off = l.prop_slot + l.slot_data_val_off;
                self.a.movzx_r_m8(Reg::Rax, Mem::Base(Reg::R9, val_off + VAL_OFF_TAG));
                self.a.cmp32_r_imm32(Reg::Rax, TAG_STRING as i32);
                self.a.jcc(Cond::E, slow);
                self.a.cmp32_r_imm32(Reg::Rax, TAG_BIGINT as i32);
                self.a.jcc(Cond::E, slow);
                self.a.movdqu_xm(Xmm::Xmm0, Mem::Base(Reg::R9, val_off));
                self.emit_val_push_addr(Reg::Rcx);
                self.a.movdqu_mx(Mem::Base(Reg::Rcx, 0), Xmm::Xmm0);
                self.a.inc_r(R_VLEN);
                self.a.jmp(done);

                self.a.bind(slow);
                self.emit_call_helper4(jit_get_global as *const () as usize, pc as u64, ic as u64, must_exist);
                self.a.bind(done);
            }
            Op::SetGlobal(name) => {
                let l = self.layout;
                let slow = self.a.label();
                let done = self.a.label();
                self.a.cmp_r_m64(R_VLEN, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.jcc(Cond::Be, slow);
                // r8 = &global_set_ic[name & GLOBAL_SET_IC_MASK]
                self.a.mov_rm(Reg::R8, Mem::Base(R_CTX, CTX_OFF_GLOBAL_SET_IC_PTR));
                let ic_off = (((name as usize) & GLOBAL_SET_IC_MASK) as i32) * GSIC_SIZE;
                if ic_off != 0 {
                    self.a.add_r_imm32(Reg::R8, ic_off);
                }
                // Check ic.atom == name && ic.lex_gen == ctx.global_lex_gen
                self.a.cmp_m32_imm32(Mem::Base(Reg::R8, GSIC_OFF_ATOM), name);
                self.a.jcc(Cond::Ne, slow);
                self.a.mov32_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_GLOBAL_LEX_GEN));
                self.a.mov32_rm(Reg::Rcx, Mem::Base(Reg::R8, GSIC_OFF_LEX_GEN));
                self.a.cmp32_rr(Reg::Rax, Reg::Rcx);
                self.a.jcc(Cond::Ne, slow);

                // Load global object (dictionary mode)
                self.a.mov32_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_GLOBAL_OBJ));
                self.emit_obj_ptr(Reg::Rdx, Reg::Rax, Reg::R11, slow);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rdx, l.obj_has_host_hooks), 0);
                self.a.jcc(Cond::Ne, slow);

                // r9 = dict ptr (non-null)
                self.a.mov_rm(Reg::R9, Mem::Base(Reg::Rdx, l.obj_props + l.pmap_dict));
                self.a.test_rr(Reg::R9, Reg::R9);
                self.a.jcc(Cond::E, slow);
                // Check dict.token == ic.shape
                self.a.mov_rm(Reg::Rax, Mem::Base(Reg::R9, l.dict_token));
                self.a.cmp_r_m64(Reg::Rax, Mem::Base(Reg::R8, GSIC_OFF_SHAPE));
                self.a.jcc(Cond::Ne, slow);
                // Check slot < dict.entries.len()
                self.a.mov32_rm(Reg::R10, Mem::Base(Reg::R8, GSIC_OFF_SLOT));
                self.a.cmp_r_m64(Reg::R10, Mem::Base(Reg::R9, l.dict_entries + l.vec_len));
                self.a.jcc(Cond::Ae, slow);
                // entry = dict.entries.ptr + slot * dict_entry_size
                self.a.mov_rm(Reg::R11, Mem::Base(Reg::R9, l.dict_entries + l.vec_ptr));
                self.a.imul_r_imm32(Reg::R10, Reg::R10, l.dict_entry_size);
                self.a.add_rr(Reg::R10, Reg::R11);
                // Check Some tag
                self.a.cmp_m8_imm8(Mem::Base(Reg::R10, l.dict_entry_tag_off), l.dict_entry_tag_some);
                self.a.jcc(Cond::Ne, slow);
                // r9 = &entry.prop; must be writable Slot::Data with non-Rc existing value
                self.a.lea(Reg::R9, Mem::Base(Reg::R10, l.dict_entry_prop_off));
                self.a.cmp_m8_imm8(Mem::Base(Reg::R9, l.prop_slot + l.slot_tag_off), l.slot_tag_data);
                self.a.jcc(Cond::Ne, slow);
                self.a.test_m8_imm8(Mem::Base(Reg::R9, l.prop_flags), W);
                self.a.jcc(Cond::E, slow);
                let val_off = l.prop_slot + l.slot_data_val_off;
                self.a.movzx_r_m8(Reg::Rax, Mem::Base(Reg::R9, val_off + VAL_OFF_TAG));
                self.a.cmp32_r_imm32(Reg::Rax, TAG_STRING as i32);
                self.a.jcc(Cond::E, slow);
                self.a.cmp32_r_imm32(Reg::Rax, TAG_BIGINT as i32);
                self.a.jcc(Cond::E, slow);
                // Pop value from operand stack and move into slot
                self.a.dec_r(R_VLEN);
                self.emit_val_push_addr(Reg::Rcx);
                self.a.movdqu_xm(Xmm::Xmm0, Mem::Base(Reg::Rcx, 0));
                self.a.movdqu_mx(Mem::Base(Reg::R9, val_off), Xmm::Xmm0);
                self.a.jmp(done);

                self.a.bind(slow);
                self.emit_call_helper3(jit_set_global as *const () as usize, pc as u64, name as u64);
                self.a.bind(done);
            }

            // ---- Inline Property ICs ----
            Op::GetProp(ic) => {
                let l = self.layout;
                let is_length = self.proto.ics.get(ic as usize).is_some_and(|e| e.name == atoms::LENGTH);
                let slow = self.a.label();
                let hit = self.a.label();
                let done = self.a.label();
                self.a.cmp_r_m64(R_VLEN, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.jcc(Cond::Be, slow);
                self.emit_val_slot_addr(Reg::Rcx, 1);
                if is_length {
                    let not_str = self.a.label();
                    self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_STRING);
                    self.a.jcc(Cond::Ne, not_str);
                    // Inline `str.length` when string is shared (`strong_count > 1`, so pop just decrements).
                    self.a.mov_rm(Reg::Rax, Mem::Base(Reg::Rcx, VAL_OFF_NUM));
                    self.a.mov_rm(Reg::R10, Mem::Base(Reg::Rax, 0));
                    self.a.cmp_r_imm32(Reg::R10, 1);
                    self.a.jcc(Cond::Be, slow);
                    self.a.mov_rm(Reg::R9, Mem::Base(Reg::Rax, l.str_rc_len_off));
                    self.a.dec_r(Reg::R10);
                    self.a.mov_mr(Mem::Base(Reg::Rax, 0), Reg::R10);
                    self.a.cvtsi2sd64(Xmm::Xmm1, Reg::R9);
                    let tag_l = self.const_tag_num();
                    self.a.movsd_x_label(Xmm::Xmm0, tag_l);
                    self.a.punpcklqdq(Xmm::Xmm0, Xmm::Xmm1);
                    self.a.jmp(hit);
                    self.a.bind(not_str);
                }
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_OBJECT);
                self.a.jcc(Cond::Ne, slow);
                self.a.mov32_rm(Reg::Rax, Mem::Base(Reg::Rcx, VAL_OFF_OBJ));
                self.emit_inline_prop_read_v2(ic, hit, slow);

                self.a.bind(hit);
                // Overwrite top-of-stack Value::Object (no drop) with 16-byte result in xmm0!
                self.emit_val_slot_addr(Reg::Rcx, 1);
                self.a.movdqu_mx(Mem::Base(Reg::Rcx, 0), Xmm::Xmm0);
                self.a.jmp(done);

                self.a.bind(slow);
                self.emit_call_helper3(jit_get_prop_slow as *const () as usize, pc as u64, ic as u64);
                self.a.bind(done);
            }

            Op::GetRegProp { slot, name: ic } => {
                if (slot as u32) >= self.proto.nregs {
                    self.emit_bailout(pc);
                    return;
                }
                self.ensure_stack(1);
                let l = self.layout;
                let is_length = self.proto.ics.get(ic as usize).is_some_and(|e| e.name == atoms::LENGTH);
                let slow = self.a.label();
                let hit = self.a.label();
                let done = self.a.label();
                let off = (slot as i32) * VALUE_SIZE;
                if is_length {
                    let not_str = self.a.label();
                    self.a.cmp_m8_imm8(Mem::Base(R_REGS, off + VAL_OFF_TAG), TAG_STRING);
                    self.a.jcc(Cond::Ne, not_str);
                    // Register keeps ownership of the string: just read `StrInner.len` directly.
                    self.a.mov_rm(Reg::Rax, Mem::Base(R_REGS, off + VAL_OFF_NUM));
                    self.a.mov_rm(Reg::R9, Mem::Base(Reg::Rax, l.str_rc_len_off));
                    self.a.cvtsi2sd64(Xmm::Xmm1, Reg::R9);
                    let tag_l = self.const_tag_num();
                    self.a.movsd_x_label(Xmm::Xmm0, tag_l);
                    self.a.punpcklqdq(Xmm::Xmm0, Xmm::Xmm1);
                    self.a.jmp(hit);
                    self.a.bind(not_str);
                }
                self.a.cmp_m8_imm8(Mem::Base(R_REGS, off + VAL_OFF_TAG), TAG_OBJECT);
                self.a.jcc(Cond::Ne, slow);
                self.a.mov32_rm(Reg::Rax, Mem::Base(R_REGS, off + VAL_OFF_OBJ));
                self.emit_inline_prop_read_v2(ic, hit, slow);

                self.a.bind(hit);
                self.emit_val_push_addr(Reg::Rcx);
                self.a.movdqu_mx(Mem::Base(Reg::Rcx, 0), Xmm::Xmm0);
                self.a.inc_r(R_VLEN);
                self.a.jmp(done);

                self.a.bind(slow);
                self.emit_call_helper4(jit_get_reg_prop_slow as *const () as usize, pc as u64, slot as u64, ic as u64);
                self.a.bind(done);
            }

            Op::GetRegCheckedProp { slot, aux } => {
                if (slot as u32) >= self.proto.nregs || (aux as usize + 1) >= self.proto.aux.len() {
                    self.emit_bailout(pc);
                    return;
                }
                let var_name = self.proto.aux[aux as usize];
                let ic = self.proto.aux[aux as usize + 1];
                let off = (slot as i32) * VALUE_SIZE;
                let tdz = self.a.label();
                self.a.cmp_m8_imm8(Mem::Base(R_REGS, off + VAL_OFF_TAG), TAG_NONE);
                self.a.jcc(Cond::E, tdz);
                self.cold.push(ColdStub::ThrowTdz { label: tdz, pc: pc + 1, name: var_name });

                self.ensure_stack(1);
                let l = self.layout;
                let is_length = self.proto.ics.get(ic as usize).is_some_and(|e| e.name == atoms::LENGTH);
                let slow = self.a.label();
                let hit = self.a.label();
                let done = self.a.label();
                if is_length {
                    let not_str = self.a.label();
                    self.a.cmp_m8_imm8(Mem::Base(R_REGS, off + VAL_OFF_TAG), TAG_STRING);
                    self.a.jcc(Cond::Ne, not_str);
                    self.a.mov_rm(Reg::Rax, Mem::Base(R_REGS, off + VAL_OFF_NUM));
                    self.a.mov_rm(Reg::R9, Mem::Base(Reg::Rax, l.str_rc_len_off));
                    self.a.cvtsi2sd64(Xmm::Xmm1, Reg::R9);
                    let tag_l = self.const_tag_num();
                    self.a.movsd_x_label(Xmm::Xmm0, tag_l);
                    self.a.punpcklqdq(Xmm::Xmm0, Xmm::Xmm1);
                    self.a.jmp(hit);
                    self.a.bind(not_str);
                }
                self.a.cmp_m8_imm8(Mem::Base(R_REGS, off + VAL_OFF_TAG), TAG_OBJECT);
                self.a.jcc(Cond::Ne, slow);
                self.a.mov32_rm(Reg::Rax, Mem::Base(R_REGS, off + VAL_OFF_OBJ));
                self.emit_inline_prop_read_v2(ic, hit, slow);

                self.a.bind(hit);
                self.emit_val_push_addr(Reg::Rcx);
                self.a.movdqu_mx(Mem::Base(Reg::Rcx, 0), Xmm::Xmm0);
                self.a.inc_r(R_VLEN);
                self.a.jmp(done);

                self.a.bind(slow);
                self.emit_call_helper4(jit_get_reg_prop_slow as *const () as usize, pc as u64, slot as u64, ic as u64);
                self.a.bind(done);
            }

            Op::SetProp(ic) | Op::SetPropPop(ic) => {
                let keep = matches!(op, Op::SetProp(_));
                let l = self.layout;
                let slow = self.a.label();
                let done = self.a.label();
                self.a.mov_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.add_r_imm32(Reg::Rax, 2);
                self.a.cmp_rr(R_VLEN, Reg::Rax);
                self.a.jcc(Cond::B, slow);
                self.emit_val_slot_addr(Reg::Rcx, 2);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_OBJECT);
                self.a.jcc(Cond::Ne, slow);
                self.a.mov32_rm(Reg::Rax, Mem::Base(Reg::Rcx, VAL_OFF_OBJ));
                self.emit_obj_ptr(Reg::Rdx, Reg::Rax, Reg::R11, slow);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rdx, l.obj_has_host_hooks), 0);
                self.a.jcc(Cond::Ne, slow);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rdx, l.obj_kind + l.kind_tag_off), l.kind_tag_proxy);
                self.a.jcc(Cond::E, slow);

                self.a.mov_rm(Reg::R8, Mem::Base(R_CTX, CTX_OFF_ICS_PTR));
                let ic_off = (ic as i32) * l.ic_size;
                if ic_off != 0 {
                    self.a.add_r_imm32(Reg::R8, ic_off);
                }
                self.a.cmp_m32_imm32(Mem::Base(Reg::R8, l.ic_holder), u32::MAX);
                self.a.jcc(Cond::Ne, slow);
                self.a.cmp_m64_imm32(Mem::Base(Reg::Rdx, l.obj_props + l.pmap_dict), 0);
                self.a.jcc(Cond::Ne, slow);
                self.a.mov_rm(Reg::R9, Mem::Base(Reg::Rdx, l.obj_props + l.pmap_shape));
                self.a.test_rr(Reg::R9, Reg::R9);
                self.a.jcc(Cond::E, slow);
                self.a.add_r_imm32(Reg::R9, l.rc_data_off);
                self.a.cmp_r_m64(Reg::R9, Mem::Base(Reg::R8, l.ic_shape));
                self.a.jcc(Cond::Ne, slow);

                self.a.mov32_rm(Reg::R9, Mem::Base(Reg::R8, l.ic_slot));
                self.a.cmp_r_m64(Reg::R9, Mem::Base(Reg::Rdx, l.obj_props + l.pmap_vals_len));
                self.a.jcc(Cond::Ae, slow);
                self.a.mov_rm(Reg::R10, Mem::Base(Reg::Rdx, l.obj_props + l.pmap_vals_ptr));
                self.a.imul_r_imm32(Reg::R9, Reg::R9, l.prop_size);
                self.a.add_rr(Reg::R9, Reg::R10);

                // Must be writable Slot::Data.
                self.a.test_m8_imm8(Mem::Base(Reg::R9, l.prop_flags), W);
                self.a.jcc(Cond::E, slow);
                self.a.cmp_m8_imm8(Mem::Base(Reg::R9, l.prop_slot + l.slot_tag_off), l.slot_tag_data);
                self.a.jcc(Cond::Ne, slow);
                let val_off = l.prop_slot + l.slot_data_val_off;

                // Validate all Rc preconditions BEFORE mutating any refcount or slot:
                // - r10 = old RcBox* if existing slot is TAG_STRING (must have strong_count > 1), else 0
                // - r11 = new RcBox* if `keep` and new value is TAG_STRING (must have strong_count < 0x3FFF_FFFF), else 0
                self.a.xor32_rr(Reg::R10, Reg::R10);
                let old_check_done = self.a.label();
                let old_is_str = self.a.label();
                self.a.movzx_r_m8(Reg::Rax, Mem::Base(Reg::R9, val_off + VAL_OFF_TAG));
                self.a.cmp32_r_imm32(Reg::Rax, TAG_STRING as i32);
                self.a.jcc(Cond::E, old_is_str);
                self.a.cmp32_r_imm32(Reg::Rax, TAG_BIGINT as i32);
                self.a.jcc(Cond::E, slow);
                self.a.jmp(old_check_done);

                self.a.bind(old_is_str);
                self.a.mov_rm(Reg::R10, Mem::Base(Reg::R9, val_off + VAL_OFF_NUM));
                self.a.mov_rm(Reg::Rdx, Mem::Base(Reg::R10, 0));
                self.a.cmp_r_imm32(Reg::Rdx, 1);
                self.a.jcc(Cond::Be, slow);
                self.a.bind(old_check_done);

                if keep {
                    let new_check_done = self.a.label();
                    let new_is_str = self.a.label();
                    self.a.xor32_rr(Reg::R11, Reg::R11);
                    self.a.movzx_r_m8(Reg::Rax, Mem::Base(Reg::Rcx, VALUE_SIZE + VAL_OFF_TAG));
                    self.a.cmp32_r_imm32(Reg::Rax, TAG_STRING as i32);
                    self.a.jcc(Cond::E, new_is_str);
                    self.a.cmp32_r_imm32(Reg::Rax, TAG_BIGINT as i32);
                    self.a.jcc(Cond::E, slow);
                    self.a.jmp(new_check_done);

                    self.a.bind(new_is_str);
                    self.a.mov_rm(Reg::R11, Mem::Base(Reg::Rcx, VALUE_SIZE + VAL_OFF_NUM));
                    self.a.mov_rm(Reg::Rdx, Mem::Base(Reg::R11, 0));
                    self.a.cmp_r_imm32(Reg::Rdx, 0x3FFF_FFFF);
                    self.a.jcc(Cond::Ae, slow);
                    self.a.bind(new_check_done);
                }

                // All bail-out checks passed: commit inline String Rc::drop / Rc::clone.
                let skip_old_dec = self.a.label();
                self.a.test_rr(Reg::R10, Reg::R10);
                self.a.jcc(Cond::E, skip_old_dec);
                self.a.mov_rm(Reg::Rdx, Mem::Base(Reg::R10, 0));
                self.a.dec_r(Reg::Rdx);
                self.a.mov_mr(Mem::Base(Reg::R10, 0), Reg::Rdx);
                self.a.bind(skip_old_dec);

                if keep {
                    let skip_new_inc = self.a.label();
                    self.a.test_rr(Reg::R11, Reg::R11);
                    self.a.jcc(Cond::E, skip_new_inc);
                    self.a.mov_rm(Reg::Rdx, Mem::Base(Reg::R11, 0));
                    self.a.inc_r(Reg::Rdx);
                    self.a.mov_mr(Mem::Base(Reg::R11, 0), Reg::Rdx);
                    self.a.bind(skip_new_inc);
                }

                // Store `v` into property slot!
                self.a.movdqu_xm(Xmm::Xmm0, Mem::Base(Reg::Rcx, VALUE_SIZE));
                self.a.movdqu_mx(Mem::Base(Reg::R9, val_off), Xmm::Xmm0);
                if keep {
                    self.a.movdqu_mx(Mem::Base(Reg::Rcx, 0), Xmm::Xmm0);
                    self.a.dec_r(R_VLEN);
                } else {
                    self.a.sub_r_imm32(R_VLEN, 2);
                }
                self.a.jmp(done);

                self.a.bind(slow);
                self.emit_call_helper4(jit_set_prop_slow as *const () as usize, pc as u64, ic as u64, u64::from(keep));
                self.a.bind(done);
            }

            Op::GetMethod(ic) => {
                self.try_emit_str_regexp_method_fused(pc, ic);
                // Inline monomorphic GetMethod: handles own property (holder == u32::MAX) AND
                // direct-prototype property (holder == obj.proto, holder_shape == proto.shape)!
                let l = self.layout;
                let slow = self.a.label();
                let hit = self.a.label();
                let done = self.a.label();
                self.ensure_stack(1);
                self.a.cmp_r_m64(R_VLEN, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.jcc(Cond::Be, slow);
                self.emit_val_slot_addr(Reg::Rcx, 1);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_OBJECT);
                self.a.jcc(Cond::Ne, slow);
                self.a.mov32_rm(Reg::Rax, Mem::Base(Reg::Rcx, VAL_OFF_OBJ));
                self.emit_obj_ptr(Reg::Rdx, Reg::Rax, Reg::R11, slow);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rdx, l.obj_has_host_hooks), 0);
                self.a.jcc(Cond::Ne, slow);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rdx, l.obj_kind + l.kind_tag_off), l.kind_tag_proxy);
                self.a.jcc(Cond::E, slow);

                // r8 = &code.ics[ic]
                self.a.mov_rm(Reg::R8, Mem::Base(R_CTX, CTX_OFF_ICS_PTR));
                let ic_off = (ic as i32) * l.ic_size;
                if ic_off != 0 {
                    self.a.add_r_imm32(Reg::R8, ic_off);
                }
                // Check receiver shape token (note: empty PropMap has token 1 when shape == None && dict == None!)
                let is_lazy_fn_key = self
                    .proto
                    .ics
                    .get(ic as usize)
                    .is_some_and(|e| e.name == atoms::NAME || e.name == atoms::LENGTH || e.name == atoms::PROTOTYPE);
                self.a.cmp_m64_imm32(Mem::Base(Reg::Rdx, l.obj_props + l.pmap_dict), 0);
                self.a.jcc(Cond::Ne, slow);
                self.a.mov_rm(Reg::R9, Mem::Base(Reg::Rdx, l.obj_props + l.pmap_shape));
                let empty_shape = self.a.label();
                let cmp_shape = self.a.label();
                self.a.test_rr(Reg::R9, Reg::R9);
                self.a.jcc(Cond::E, if is_lazy_fn_key { slow } else { empty_shape });
                self.a.add_r_imm32(Reg::R9, l.rc_data_off);
                self.a.jmp(cmp_shape);
                self.a.bind(empty_shape);
                self.a.mov_r_imm32(Reg::R9, 1);
                self.a.bind(cmp_shape);
                self.a.cmp_r_m64(Reg::R9, Mem::Base(Reg::R8, l.ic_shape));
                self.a.jcc(Cond::Ne, slow);

                // Check holder: u32::MAX (own) vs direct prototype `obj.proto == Some(holder)`.
                let read_holder = self.a.label();
                let read_prop = self.a.label();
                let holder_dict = self.a.label();
                self.a.mov32_rm(Reg::R10, Mem::Base(Reg::R8, l.ic_holder));
                self.a.cmp32_r_imm32(Reg::R10, -1); // u32::MAX
                self.a.jcc(Cond::E, read_holder); // rdx is already receiver!
                // Direct prototype: check obj.proto is Some(r10)
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rdx, l.obj_proto + l.opt_obj_tag_off), l.opt_obj_tag_some);
                self.a.jcc(Cond::Ne, slow);
                self.a.mov32_rm(Reg::R9, Mem::Base(Reg::Rdx, l.obj_proto + l.opt_obj_val_off));
                self.a.cmp32_rr(Reg::R9, Reg::R10);
                self.a.jcc(Cond::Ne, slow);
                // rdx = &objects[holder]
                self.emit_obj_ptr(Reg::Rdx, Reg::R10, Reg::R11, slow);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rdx, l.obj_has_host_hooks), 0);
                self.a.jcc(Cond::Ne, slow);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rdx, l.obj_kind + l.kind_tag_off), l.kind_tag_proxy);
                self.a.jcc(Cond::E, slow);
                self.a.mov_rm(Reg::R10, Mem::Base(Reg::Rdx, l.obj_props + l.pmap_dict));
                self.a.test_rr(Reg::R10, Reg::R10);
                self.a.jcc(Cond::Ne, holder_dict);
                self.a.mov_rm(Reg::R9, Mem::Base(Reg::Rdx, l.obj_props + l.pmap_shape));
                self.a.test_rr(Reg::R9, Reg::R9);
                self.a.jcc(Cond::E, slow);
                self.a.add_r_imm32(Reg::R9, l.rc_data_off);
                self.a.cmp_r_m64(Reg::R9, Mem::Base(Reg::R8, l.ic_holder_shape));
                self.a.jcc(Cond::Ne, slow);

                self.a.bind(read_holder);
                self.a.mov32_rm(Reg::R9, Mem::Base(Reg::R8, l.ic_slot));
                self.a.cmp_r_m64(Reg::R9, Mem::Base(Reg::Rdx, l.obj_props + l.pmap_vals_len));
                self.a.jcc(Cond::Ae, slow);
                self.a.mov_rm(Reg::R10, Mem::Base(Reg::Rdx, l.obj_props + l.pmap_vals_ptr));
                self.a.imul_r_imm32(Reg::R9, Reg::R9, l.prop_size);
                self.a.add_rr(Reg::R9, Reg::R10);
                self.a.jmp(read_prop);

                self.a.bind(holder_dict);
                // Dictionary-mode prototype (e.g. Array.prototype, String.prototype, Object.prototype):
                // r10 = &Dict
                self.a.mov_rm(Reg::R9, Mem::Base(Reg::R10, l.dict_token));
                self.a.cmp_r_m64(Reg::R9, Mem::Base(Reg::R8, l.ic_holder_shape));
                self.a.jcc(Cond::Ne, slow);
                self.a.mov32_rm(Reg::R9, Mem::Base(Reg::R8, l.ic_slot));
                self.a.cmp_r_m64(Reg::R9, Mem::Base(Reg::R10, l.dict_entries + l.vec_len));
                self.a.jcc(Cond::Ae, slow);
                self.a.mov_rm(Reg::R11, Mem::Base(Reg::R10, l.dict_entries + l.vec_ptr));
                self.a.imul_r_imm32(Reg::R9, Reg::R9, l.dict_entry_size);
                self.a.add_rr(Reg::R9, Reg::R11);
                self.a.cmp_m8_imm8(Mem::Base(Reg::R9, l.dict_entry_tag_off), l.dict_entry_tag_some);
                self.a.jcc(Cond::Ne, slow);
                if l.dict_entry_prop_off != 0 {
                    self.a.add_r_imm32(Reg::R9, l.dict_entry_prop_off);
                }

                self.a.bind(read_prop);
                self.a.cmp_m8_imm8(Mem::Base(Reg::R9, l.prop_slot + l.slot_tag_off), l.slot_tag_data);
                self.a.jcc(Cond::Ne, slow);
                let val_off = l.prop_slot + l.slot_data_val_off;
                self.a.movzx_r_m8(Reg::Rax, Mem::Base(Reg::R9, val_off + VAL_OFF_TAG));
                self.a.cmp32_r_imm32(Reg::Rax, TAG_STRING as i32);
                self.a.jcc(Cond::E, slow);
                self.a.cmp32_r_imm32(Reg::Rax, TAG_BIGINT as i32);
                self.a.jcc(Cond::E, slow);
                self.a.movdqu_xm(Xmm::Xmm0, Mem::Base(Reg::R9, val_off));
                self.a.jmp(hit);

                self.a.bind(hit);
                // Replace [rcx] (receiver) with method (xmm0) and push receiver (xmm1) above it!
                self.a.movdqu_xm(Xmm::Xmm1, Mem::Base(Reg::Rcx, 0));
                self.a.movdqu_mx(Mem::Base(Reg::Rcx, 0), Xmm::Xmm0);
                self.a.movdqu_mx(Mem::Base(Reg::Rcx, VALUE_SIZE), Xmm::Xmm1);
                self.a.inc_r(R_VLEN);
                self.a.jmp(done);

                self.a.bind(slow);
                self.emit_call_helper3(jit_get_method_slow as *const () as usize, pc as u64, ic as u64);
                self.a.bind(done);
            }

            // ---- Inline Dense Array & TypedArray GetElem / SetElem ----
            Op::GetElem => {
                let l = self.layout;
                let slow = self.a.label();
                let done = self.a.label();
                self.a.mov_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.add_r_imm32(Reg::Rax, 2);
                self.a.cmp_rr(R_VLEN, Reg::Rax);
                self.a.jcc(Cond::B, slow);
                self.emit_val_slot_addr(Reg::Rcx, 2);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_OBJECT);
                self.a.jcc(Cond::Ne, slow);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VALUE_SIZE + VAL_OFF_TAG), TAG_NUMBER);
                self.a.jcc(Cond::Ne, slow);

                // Check key `k` is a non-negative integer index into `r8`.
                self.a.movsd_xm(Xmm::Xmm0, Mem::Base(Reg::Rcx, VALUE_SIZE + VAL_OFF_NUM));
                self.a.cvttsd2si64(Reg::R8, Xmm::Xmm0);
                self.a.test_rr(Reg::R8, Reg::R8);
                self.a.jcc(Cond::S, slow);
                self.a.cvtsi2sd64(Xmm::Xmm1, Reg::R8);
                self.a.ucomisd_xx(Xmm::Xmm0, Xmm::Xmm1);
                self.a.jcc(Cond::P, slow);
                self.a.jcc(Cond::Ne, slow);

                self.a.mov32_rm(Reg::Rax, Mem::Base(Reg::Rcx, VAL_OFF_OBJ));
                self.emit_obj_ptr(Reg::Rdx, Reg::Rax, Reg::R11, slow);

                // Branch 1: Dense Array
                let not_arr = self.a.label();
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rdx, l.obj_kind + l.kind_tag_off), l.kind_tag_array);
                self.a.jcc(Cond::Ne, not_arr);
                let elems_base = l.obj_kind + l.kind_array_off + l.arr_elems;
                self.a.cmp_r_m64(Reg::R8, Mem::Base(Reg::Rdx, elems_base + l.vec_len));
                self.a.jcc(Cond::Ae, slow);
                self.a.mov_rm(Reg::R9, Mem::Base(Reg::Rdx, elems_base + l.vec_ptr));
                self.a.shl_r_imm8(Reg::R8, 4);
                self.a.add_rr(Reg::R9, Reg::R8);
                self.a.movzx_r_m8(Reg::Rax, Mem::Base(Reg::R9, VAL_OFF_TAG));
                self.a.cmp32_r_imm32(Reg::Rax, TAG_NONE as i32);
                self.a.jcc(Cond::E, slow);
                self.a.cmp32_r_imm32(Reg::Rax, TAG_BIGINT as i32);
                self.a.jcc(Cond::E, slow);
                let arr_copy = self.a.label();
                self.a.cmp32_r_imm32(Reg::Rax, TAG_STRING as i32);
                self.a.jcc(Cond::Ne, arr_copy);
                // Inline Rc::clone for string array elements (e.g. `m[1]`, `arr[i]`).
                self.a.mov_rm(Reg::R10, Mem::Base(Reg::R9, VAL_OFF_NUM));
                self.a.mov_rm(Reg::R11, Mem::Base(Reg::R10, 0));
                self.a.cmp_r_imm32(Reg::R11, 0x3FFF_FFFF);
                self.a.jcc(Cond::Ae, slow);
                self.a.inc_r(Reg::R11);
                self.a.mov_mr(Mem::Base(Reg::R10, 0), Reg::R11);
                self.a.bind(arr_copy);
                self.a.movdqu_xm(Xmm::Xmm0, Mem::Base(Reg::R9, 0));
                self.a.movdqu_mx(Mem::Base(Reg::Rcx, 0), Xmm::Xmm0);
                self.a.dec_r(R_VLEN);
                self.a.jmp(done);

                // Branch 2: TypedArray (Float64Array / Int32Array / Uint8Array)
                self.a.bind(not_arr);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rdx, l.obj_kind + l.kind_tag_off), l.kind_tag_typed_array);
                self.a.jcc(Cond::Ne, slow);
                self.a.mov_rm(Reg::R9, Mem::Base(Reg::Rdx, l.obj_kind + l.kind_ta_box_off));
                self.a.cmp_m8_imm8(Mem::Base(Reg::R9, l.ta_tracking), 0);
                self.a.jcc(Cond::Ne, slow);
                self.a.cmp_r_m64(Reg::R8, Mem::Base(Reg::R9, l.ta_len));
                self.a.jcc(Cond::Ae, slow);
                // Resolve backing ArrayBuffer -> r10 = BufferData ptr
                self.a.mov32_rm(Reg::R10, Mem::Base(Reg::R9, l.ta_buffer));
                self.emit_obj_ptr(Reg::R10, Reg::R10, Reg::R11, slow);
                self.a.cmp_m8_imm8(Mem::Base(Reg::R10, l.obj_kind + l.kind_tag_off), l.kind_tag_array_buffer);
                self.a.jcc(Cond::Ne, slow);
                self.a.mov_rm(Reg::R10, Mem::Base(Reg::R10, l.obj_kind + l.kind_ab_box_off));
                self.a.cmp_m8_imm8(Mem::Base(Reg::R10, l.buf_detached), 0);
                self.a.jcc(Cond::Ne, slow);
                self.a.cmp_m8_imm8(Mem::Base(Reg::R10, l.buf_max_tag), l.buf_max_none_tag);
                self.a.jcc(Cond::Ne, slow);
                // r11 = bytes.ptr, rdx = ta.offset
                self.a.mov_rm(Reg::R11, Mem::Base(Reg::R10, l.buf_bytes + l.vec_ptr));
                self.a.mov_rm(Reg::Rdx, Mem::Base(Reg::R9, l.ta_offset));

                // Float64Array
                let not_f64 = self.a.label();
                self.a.cmp_m8_imm8(Mem::Base(Reg::R9, l.ta_kind), l.ta_kind_f64);
                self.a.jcc(Cond::Ne, not_f64);
                self.a.lea(Reg::Rax, Mem::Scaled(Reg::Rdx, Reg::R8, 8, 8));
                self.a.cmp_r_m64(Reg::Rax, Mem::Base(Reg::R10, l.buf_bytes + l.vec_len));
                self.a.jcc(Cond::A, slow);
                self.a.add_rr(Reg::R11, Reg::Rdx);
                self.a.movsd_xm(Xmm::Xmm0, Mem::Scaled(Reg::R11, Reg::R8, 8, 0));
                self.emit_store_num_16(Mem::Base(Reg::Rcx, 0), Xmm::Xmm0, Xmm::Xmm2);
                self.a.dec_r(R_VLEN);
                self.a.jmp(done);

                // Int32Array
                self.a.bind(not_f64);
                let not_i32 = self.a.label();
                self.a.cmp_m8_imm8(Mem::Base(Reg::R9, l.ta_kind), l.ta_kind_i32);
                self.a.jcc(Cond::Ne, not_i32);
                self.a.lea(Reg::Rax, Mem::Scaled(Reg::Rdx, Reg::R8, 4, 4));
                self.a.cmp_r_m64(Reg::Rax, Mem::Base(Reg::R10, l.buf_bytes + l.vec_len));
                self.a.jcc(Cond::A, slow);
                self.a.add_rr(Reg::R11, Reg::Rdx);
                self.a.movsxd_rm(Reg::Rax, Mem::Scaled(Reg::R11, Reg::R8, 4, 0));
                self.a.cvtsi2sd64(Xmm::Xmm0, Reg::Rax);
                self.emit_store_num_16(Mem::Base(Reg::Rcx, 0), Xmm::Xmm0, Xmm::Xmm2);
                self.a.dec_r(R_VLEN);
                self.a.jmp(done);

                // Uint8Array / Uint8ClampedArray
                self.a.bind(not_i32);
                let do_u8_get = self.a.label();
                self.a.cmp_m8_imm8(Mem::Base(Reg::R9, l.ta_kind), l.ta_kind_u8);
                self.a.jcc(Cond::E, do_u8_get);
                self.a.cmp_m8_imm8(Mem::Base(Reg::R9, l.ta_kind), l.ta_kind_u8c);
                self.a.jcc(Cond::Ne, slow);
                self.a.bind(do_u8_get);
                self.a.lea(Reg::Rax, Mem::Scaled(Reg::Rdx, Reg::R8, 1, 1));
                self.a.cmp_r_m64(Reg::Rax, Mem::Base(Reg::R10, l.buf_bytes + l.vec_len));
                self.a.jcc(Cond::A, slow);
                self.a.add_rr(Reg::R11, Reg::Rdx);
                self.a.movzx_r_m8(Reg::Rax, Mem::Scaled(Reg::R11, Reg::R8, 1, 0));
                self.a.cvtsi2sd32(Xmm::Xmm0, Reg::Rax);
                self.emit_store_num_16(Mem::Base(Reg::Rcx, 0), Xmm::Xmm0, Xmm::Xmm2);
                self.a.dec_r(R_VLEN);
                self.a.jmp(done);

                self.a.bind(slow);
                self.emit_call_helper2(jit_get_elem_slow as *const () as usize, pc as u64);
                self.a.bind(done);
            }

            Op::SetElem | Op::SetElemPop => {
                let keep = matches!(op, Op::SetElem);
                let l = self.layout;
                let slow = self.a.label();
                let done = self.a.label();
                self.a.mov_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.add_r_imm32(Reg::Rax, 3);
                self.a.cmp_rr(R_VLEN, Reg::Rax);
                self.a.jcc(Cond::B, slow);
                self.emit_val_slot_addr(Reg::Rcx, 3);
                // [rcx + 0] = base, [rcx + 16] = key, [rcx + 32] = val
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_OBJECT);
                self.a.jcc(Cond::Ne, slow);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VALUE_SIZE + VAL_OFF_TAG), TAG_NUMBER);
                self.a.jcc(Cond::Ne, slow);

                self.a.movsd_xm(Xmm::Xmm0, Mem::Base(Reg::Rcx, VALUE_SIZE + VAL_OFF_NUM));
                self.a.cvttsd2si64(Reg::R8, Xmm::Xmm0);
                self.a.test_rr(Reg::R8, Reg::R8);
                self.a.jcc(Cond::S, slow);
                self.a.cvtsi2sd64(Xmm::Xmm1, Reg::R8);
                self.a.ucomisd_xx(Xmm::Xmm0, Xmm::Xmm1);
                self.a.jcc(Cond::P, slow);
                self.a.jcc(Cond::Ne, slow);

                self.a.mov32_rm(Reg::Rax, Mem::Base(Reg::Rcx, VAL_OFF_OBJ));
                self.emit_obj_ptr(Reg::Rdx, Reg::Rax, Reg::R11, slow);

                // Branch 1: Dense Array (existing non-hole element)
                let not_arr = self.a.label();
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rdx, l.obj_kind + l.kind_tag_off), l.kind_tag_array);
                self.a.jcc(Cond::Ne, not_arr);
                if keep {
                    self.a.movzx_r_m8(Reg::Rax, Mem::Base(Reg::Rcx, 2 * VALUE_SIZE + VAL_OFF_TAG));
                    self.a.cmp32_r_imm32(Reg::Rax, TAG_STRING as i32);
                    self.a.jcc(Cond::E, slow);
                    self.a.cmp32_r_imm32(Reg::Rax, TAG_BIGINT as i32);
                    self.a.jcc(Cond::E, slow);
                }
                let elems_base = l.obj_kind + l.kind_array_off + l.arr_elems;
                self.a.cmp_r_m64(Reg::R8, Mem::Base(Reg::Rdx, elems_base + l.vec_len));
                self.a.jcc(Cond::Ae, slow);
                self.a.mov_rm(Reg::R9, Mem::Base(Reg::Rdx, elems_base + l.vec_ptr));
                self.a.shl_r_imm8(Reg::R8, 4);
                self.a.add_rr(Reg::R9, Reg::R8);
                self.a.movzx_r_m8(Reg::Rax, Mem::Base(Reg::R9, VAL_OFF_TAG));
                self.a.cmp32_r_imm32(Reg::Rax, TAG_NONE as i32);
                self.a.jcc(Cond::E, slow);
                self.a.cmp32_r_imm32(Reg::Rax, TAG_STRING as i32);
                self.a.jcc(Cond::E, slow);
                self.a.cmp32_r_imm32(Reg::Rax, TAG_BIGINT as i32);
                self.a.jcc(Cond::E, slow);
                self.a.movdqu_xm(Xmm::Xmm0, Mem::Base(Reg::Rcx, 2 * VALUE_SIZE));
                self.a.movdqu_mx(Mem::Base(Reg::R9, 0), Xmm::Xmm0);
                if keep {
                    self.a.movdqu_mx(Mem::Base(Reg::Rcx, 0), Xmm::Xmm0);
                    self.a.sub_r_imm32(R_VLEN, 2);
                } else {
                    self.a.sub_r_imm32(R_VLEN, 3);
                }
                self.a.jmp(done);

                // Branch 2: TypedArray (Float64Array & Int32Array with Number value)
                self.a.bind(not_arr);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rdx, l.obj_kind + l.kind_tag_off), l.kind_tag_typed_array);
                self.a.jcc(Cond::Ne, slow);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, 2 * VALUE_SIZE + VAL_OFF_TAG), TAG_NUMBER);
                self.a.jcc(Cond::Ne, slow);
                self.a.mov_rm(Reg::R9, Mem::Base(Reg::Rdx, l.obj_kind + l.kind_ta_box_off));
                self.a.cmp_m8_imm8(Mem::Base(Reg::R9, l.ta_tracking), 0);
                self.a.jcc(Cond::Ne, slow);
                self.a.cmp_r_m64(Reg::R8, Mem::Base(Reg::R9, l.ta_len));
                self.a.jcc(Cond::Ae, slow);
                self.a.mov32_rm(Reg::R10, Mem::Base(Reg::R9, l.ta_buffer));
                self.emit_obj_ptr(Reg::R10, Reg::R10, Reg::R11, slow);
                self.a.cmp_m8_imm8(Mem::Base(Reg::R10, l.obj_kind + l.kind_tag_off), l.kind_tag_array_buffer);
                self.a.jcc(Cond::Ne, slow);
                self.a.mov_rm(Reg::R10, Mem::Base(Reg::R10, l.obj_kind + l.kind_ab_box_off));
                self.a.cmp_m8_imm8(Mem::Base(Reg::R10, l.buf_detached), 0);
                self.a.jcc(Cond::Ne, slow);
                self.a.cmp_m8_imm8(Mem::Base(Reg::R10, l.buf_max_tag), l.buf_max_none_tag);
                self.a.jcc(Cond::Ne, slow);
                self.a.mov_rm(Reg::R11, Mem::Base(Reg::R10, l.buf_bytes + l.vec_ptr));
                self.a.mov_rm(Reg::Rdx, Mem::Base(Reg::R9, l.ta_offset));

                // Float64Array store
                let not_f64 = self.a.label();
                self.a.cmp_m8_imm8(Mem::Base(Reg::R9, l.ta_kind), l.ta_kind_f64);
                self.a.jcc(Cond::Ne, not_f64);
                self.a.lea(Reg::Rax, Mem::Scaled(Reg::Rdx, Reg::R8, 8, 8));
                self.a.cmp_r_m64(Reg::Rax, Mem::Base(Reg::R10, l.buf_bytes + l.vec_len));
                self.a.jcc(Cond::A, slow);
                self.a.add_rr(Reg::R11, Reg::Rdx);
                self.a.movsd_xm(Xmm::Xmm0, Mem::Base(Reg::Rcx, 2 * VALUE_SIZE + VAL_OFF_NUM));
                self.a.movsd_mx(Mem::Scaled(Reg::R11, Reg::R8, 8, 0), Xmm::Xmm0);
                if keep {
                    self.a.movdqu_xm(Xmm::Xmm1, Mem::Base(Reg::Rcx, 2 * VALUE_SIZE));
                    self.a.movdqu_mx(Mem::Base(Reg::Rcx, 0), Xmm::Xmm1);
                    self.a.sub_r_imm32(R_VLEN, 2);
                } else {
                    self.a.sub_r_imm32(R_VLEN, 3);
                }
                self.a.jmp(done);

                // Uint8Array / Uint8ClampedArray store (fast path for exact integer in 0..=255)
                self.a.bind(not_f64);
                let do_u8_store = self.a.label();
                let not_u8 = self.a.label();
                self.a.cmp_m8_imm8(Mem::Base(Reg::R9, l.ta_kind), l.ta_kind_u8);
                self.a.jcc(Cond::E, do_u8_store);
                self.a.cmp_m8_imm8(Mem::Base(Reg::R9, l.ta_kind), l.ta_kind_u8c);
                self.a.jcc(Cond::Ne, not_u8);
                self.a.bind(do_u8_store);
                self.a.lea(Reg::Rax, Mem::Scaled(Reg::Rdx, Reg::R8, 1, 1));
                self.a.cmp_r_m64(Reg::Rax, Mem::Base(Reg::R10, l.buf_bytes + l.vec_len));
                self.a.jcc(Cond::A, slow);
                self.a.movsd_xm(Xmm::Xmm0, Mem::Base(Reg::Rcx, 2 * VALUE_SIZE + VAL_OFF_NUM));
                self.a.cvttsd2si32(Reg::Rax, Xmm::Xmm0);
                self.a.cvtsi2sd32(Xmm::Xmm1, Reg::Rax);
                self.a.ucomisd_xx(Xmm::Xmm0, Xmm::Xmm1);
                self.a.jcc(Cond::P, slow);
                self.a.jcc(Cond::Ne, slow);
                self.a.cmp_r_imm32(Reg::Rax, 255);
                self.a.jcc(Cond::A, slow);
                self.a.add_rr(Reg::R11, Reg::Rdx);
                self.a.mov8_mr(Mem::Scaled(Reg::R11, Reg::R8, 1, 0), Reg::Rax);
                if keep {
                    self.a.movdqu_xm(Xmm::Xmm1, Mem::Base(Reg::Rcx, 2 * VALUE_SIZE));
                    self.a.movdqu_mx(Mem::Base(Reg::Rcx, 0), Xmm::Xmm1);
                    self.a.sub_r_imm32(R_VLEN, 2);
                } else {
                    self.a.sub_r_imm32(R_VLEN, 3);
                }
                self.a.jmp(done);

                // Int32Array store (fast path for exact i32)
                self.a.bind(not_u8);
                self.a.cmp_m8_imm8(Mem::Base(Reg::R9, l.ta_kind), l.ta_kind_i32);
                self.a.jcc(Cond::Ne, slow);
                self.a.lea(Reg::Rax, Mem::Scaled(Reg::Rdx, Reg::R8, 4, 4));
                self.a.cmp_r_m64(Reg::Rax, Mem::Base(Reg::R10, l.buf_bytes + l.vec_len));
                self.a.jcc(Cond::A, slow);
                self.a.movsd_xm(Xmm::Xmm0, Mem::Base(Reg::Rcx, 2 * VALUE_SIZE + VAL_OFF_NUM));
                self.a.cvttsd2si32(Reg::Rax, Xmm::Xmm0);
                self.a.cvtsi2sd32(Xmm::Xmm1, Reg::Rax);
                self.a.ucomisd_xx(Xmm::Xmm0, Xmm::Xmm1);
                self.a.jcc(Cond::P, slow);
                self.a.jcc(Cond::Ne, slow);
                self.a.add_rr(Reg::R11, Reg::Rdx);
                self.a.mov32_mr(Mem::Scaled(Reg::R11, Reg::R8, 4, 0), Reg::Rax);
                if keep {
                    self.a.movdqu_xm(Xmm::Xmm1, Mem::Base(Reg::Rcx, 2 * VALUE_SIZE));
                    self.a.movdqu_mx(Mem::Base(Reg::Rcx, 0), Xmm::Xmm1);
                    self.a.sub_r_imm32(R_VLEN, 2);
                } else {
                    self.a.sub_r_imm32(R_VLEN, 3);
                }
                self.a.jmp(done);

                self.a.bind(slow);
                self.emit_call_helper3(jit_set_elem_slow as *const () as usize, pc as u64, u64::from(keep));
                self.a.bind(done);
            }

            // ---- Object/Array/Closure allocation & Calls ----
            Op::NewObject => {
                self.emit_call_void1(jit_new_object as *const () as usize);
            }
            Op::NewObjectShape(idx) => {
                self.emit_call_void2(jit_new_object_shape as *const () as usize, idx as u64);
            }
            Op::NewArray => {
                // Fuse constant-element array literals (`NewArray; (Const(c); ArrayPush)+`, e.g. `["a", "b"]`)
                // into a single zero-sync helper call with exact pre-allocated capacity.
                let mut count = 0usize;
                while count < 8 {
                    let p_const = pc + 1 + count * 2;
                    let p_push = p_const + 1;
                    if p_push >= self.proto.ops.len()
                        || self.is_jump_target[p_const]
                        || self.is_jump_target[p_push]
                    {
                        break;
                    }
                    if matches!(self.proto.ops[p_const], Op::Const(_))
                        && matches!(self.proto.ops[p_push], Op::ArrayPush)
                    {
                        count += 1;
                    } else {
                        break;
                    }
                }
                if count >= 1 {
                    let packed = ((pc as u64) << 8) | (count as u64);
                    self.emit_call_void2(jit_new_array_consts as *const () as usize, packed);
                    self.a.jmp(self.pc_labels[pc + 1 + count * 2]);
                } else {
                    self.emit_call_void1(jit_new_array as *const () as usize);
                }
            }
            Op::ArrayPush => {
                self.emit_call_void2(jit_array_push as *const () as usize, 0);
            }
            Op::ArrayPushKeep => {
                self.emit_call_void2(jit_array_push as *const () as usize, 1);
            }
            Op::Closure(idx) => {
                self.emit_call_void2(jit_closure as *const () as usize, idx as u64);
            }
            Op::ClosureCap { func, reg } => {
                if (reg as u32) >= self.proto.nregs {
                    self.emit_bailout(pc);
                    return;
                }
                let packed = ((func as u64) << 16) | (reg as u64);
                self.emit_call_void2(jit_closure_cap as *const () as usize, packed);
            }
            Op::GetCaptured(name) => {
                self.emit_call_helper3(jit_get_captured as *const () as usize, pc as u64, name as u64);
            }
            Op::Call(argc) => {
                self.emit_call_helper3(jit_call_op as *const () as usize, pc as u64, argc as u64);
            }
            Op::New(argc) => {
                self.emit_call_helper3(jit_new_op as *const () as usize, pc as u64, argc as u64);
            }

            // ---- Registers ----
            Op::GetReg(slot) => {
                if (slot as u32) >= self.proto.nregs {
                    self.emit_bailout(pc);
                    return;
                }
                self.try_emit_str_append_reg_prefix_num(pc, slot);
                self.ensure_stack(1);
                let off = (slot as i32) * VALUE_SIZE;
                let is_none = self.a.label();
                let done = self.a.label();
                self.a.cmp_m8_imm8(Mem::Base(R_REGS, off + VAL_OFF_TAG), TAG_NONE);
                self.a.jcc(Cond::E, is_none);
                self.a.lea(Reg::R8, Mem::Base(R_REGS, off));
                self.emit_push_clone_from(Reg::R8);
                self.a.jmp(done);

                self.a.bind(is_none);
                self.emit_val_push_addr(Reg::Rcx);
                self.emit_store_const_16(Mem::Base(Reg::Rcx, 0), TAG_UNDEFINED as u64, 0, Xmm::Xmm0);
                self.a.inc_r(R_VLEN);
                self.a.bind(done);
            }

            Op::GetRegChecked { slot, name } => {
                if (slot as u32) >= self.proto.nregs {
                    self.emit_bailout(pc);
                    return;
                }
                self.try_emit_str_append_reg_prefix_num(pc, slot);
                let off = (slot as i32) * VALUE_SIZE;
                let tdz = self.a.label();
                self.a.cmp_m8_imm8(Mem::Base(R_REGS, off + VAL_OFF_TAG), TAG_NONE);
                self.a.jcc(Cond::E, tdz);
                self.cold.push(ColdStub::ThrowTdz { label: tdz, pc: pc + 1, name });
                self.ensure_stack(1);
                self.a.lea(Reg::R8, Mem::Base(R_REGS, off));
                self.emit_push_clone_from(Reg::R8);
            }

            Op::SetReg(slot) => {
                if (slot as u32) >= self.proto.nregs {
                    self.emit_bailout(pc);
                    return;
                }
                let bail = self.bailout_label(pc);
                self.a.cmp_r_m64(R_VLEN, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.jcc(Cond::Be, bail);
                let off = (slot as i32) * VALUE_SIZE;
                self.a.lea(Reg::R8, Mem::Base(R_REGS, off));
                self.emit_drop_if_rc(Reg::R8);
                self.a.dec_r(R_VLEN);
                self.emit_val_push_addr(Reg::Rcx);
                self.a.movdqu_xm(Xmm::Xmm0, Mem::Base(Reg::Rcx, 0));
                self.a.movdqu_mx(Mem::Base(R_REGS, off), Xmm::Xmm0);
            }

            Op::SetRegChecked { slot, name } => {
                if (slot as u32) >= self.proto.nregs {
                    self.emit_bailout(pc);
                    return;
                }
                let bail = self.bailout_label(pc);
                self.a.cmp_r_m64(R_VLEN, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.jcc(Cond::Be, bail);
                let off = (slot as i32) * VALUE_SIZE;
                let tdz = self.a.label();
                self.a.cmp_m8_imm8(Mem::Base(R_REGS, off + VAL_OFF_TAG), TAG_NONE);
                self.a.jcc(Cond::E, tdz);
                self.cold.push(ColdStub::ThrowTdz { label: tdz, pc: pc + 1, name });
                self.a.lea(Reg::R8, Mem::Base(R_REGS, off));
                self.emit_drop_if_rc(Reg::R8);
                self.a.dec_r(R_VLEN);
                self.emit_val_push_addr(Reg::Rcx);
                self.a.movdqu_xm(Xmm::Xmm0, Mem::Base(Reg::Rcx, 0));
                self.a.movdqu_mx(Mem::Base(R_REGS, off), Xmm::Xmm0);
            }

            Op::IncReg { slot, .. } | Op::DecReg { slot, .. } => {
                if (slot as u32) >= self.proto.nregs {
                    self.emit_bailout(pc);
                    return;
                }
                let inc = matches!(op, Op::IncReg { .. });
                let bail = self.bailout_label(pc);
                let off = (slot as i32) * VALUE_SIZE;
                self.a.cmp_m8_imm8(Mem::Base(R_REGS, off + VAL_OFF_TAG), TAG_NUMBER);
                self.a.jcc(Cond::Ne, bail);
                self.a.movsd_xm(Xmm::Xmm0, Mem::Base(R_REGS, off + VAL_OFF_NUM));
                let one = self.const_one();
                if inc {
                    self.a.addsd_x_label(Xmm::Xmm0, one);
                } else {
                    self.a.movsd_x_label(Xmm::Xmm1, one);
                    self.a.subsd_xx(Xmm::Xmm0, Xmm::Xmm1);
                }
                self.emit_store_num_16(Mem::Base(R_REGS, off), Xmm::Xmm0, Xmm::Xmm2);
            }

            Op::ClearRegs { start, count } => {
                if (start as u32 + count as u32) > self.proto.nregs {
                    self.emit_bailout(pc);
                    return;
                }
                for i in 0..count {
                    let off = ((start + i) as i32) * VALUE_SIZE;
                    self.a.lea(Reg::R8, Mem::Base(R_REGS, off));
                    self.emit_drop_if_rc(Reg::R8);
                    self.emit_store_const_16(Mem::Base(R_REGS, off), TAG_NONE as u64, 0, Xmm::Xmm0);
                }
            }

            // ---- Fused register comparison prefixes ----
            Op::CmpRR { a, .. } | Op::CmpRI { a, .. } | Op::CmpRK { a, .. } => {
                if (a as u32) >= self.proto.nregs {
                    return;
                }
                let Some(&Op::JumpIfNotCmp { cmp, target }) = self.proto.ops.get(pc + 3) else {
                    return;
                };
                if (target as usize) > self.proto.ops.len() {
                    return;
                }
                let miss = self.pc_labels[pc + 1];
                self.emit_load_reg_num(a, Xmm::Xmm0, miss);
                if !self.emit_load_fast_right(op, Xmm::Xmm1, miss) {
                    return;
                }
                self.emit_jump_if_not_cmp_xmm(cmp, self.pc_labels[target as usize]);
                self.a.jmp(self.pc_labels[pc + 4]);
            }

            Op::CmpTR { .. } | Op::CmpTI { .. } | Op::CmpTK { .. } => {
                let Some(&Op::JumpIfNotCmp { cmp, target }) = self.proto.ops.get(pc + 2) else {
                    return;
                };
                if (target as usize) > self.proto.ops.len() {
                    return;
                }
                let miss = self.pc_labels[pc + 1];
                self.a.cmp_r_m64(R_VLEN, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.jcc(Cond::Be, miss);
                self.emit_val_slot_addr(Reg::Rcx, 1);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_NUMBER);
                self.a.jcc(Cond::Ne, miss);
                self.a.movsd_xm(Xmm::Xmm0, Mem::Base(Reg::Rcx, VAL_OFF_NUM));
                if !self.emit_load_fast_right(op, Xmm::Xmm1, miss) {
                    return;
                }
                self.a.dec_r(R_VLEN);
                self.emit_jump_if_not_cmp_xmm(cmp, self.pc_labels[target as usize]);
                self.a.jmp(self.pc_labels[pc + 3]);
            }

            // ---- Fused register arithmetic prefixes ----
            Op::ArithRR { a, .. } | Op::ArithRI { a, .. } | Op::ArithRK { a, .. } => {
                if (a as u32) >= self.proto.nregs {
                    return;
                }
                let Some(&arith_op) = self.proto.ops.get(pc + 3) else {
                    return;
                };
                if !is_fast_arith_op(arith_op) {
                    return;
                }
                let miss = self.pc_labels[pc + 1];
                self.emit_load_reg_num(a, Xmm::Xmm0, miss);
                if !self.emit_load_fast_right(op, Xmm::Xmm1, miss) {
                    return;
                }
                let dest = match self.proto.ops.get(pc + 4) {
                    Some(&Op::SetReg(d)) if (d as u32) < self.proto.nregs => Some((d, false)),
                    Some(&Op::SetRegChecked { slot: d, .. }) if (d as u32) < self.proto.nregs => Some((d, true)),
                    _ => None,
                };
                if let Some((d, checked)) = dest {
                    let doff = (d as i32) * VALUE_SIZE;
                    if checked {
                        self.a.cmp_m8_imm8(Mem::Base(R_REGS, doff + VAL_OFF_TAG), TAG_NONE);
                        self.a.jcc(Cond::E, miss);
                    }
                    self.emit_fast_arith_xmm(arith_op);
                    let slow_ow = self.a.label();
                    let after_ow = self.a.label();
                    self.a.cmp_m8_imm8(Mem::Base(R_REGS, doff + VAL_OFF_TAG), TAG_NUMBER);
                    self.a.jcc(Cond::Ne, slow_ow);
                    self.a.bind(after_ow);
                    self.emit_store_num_16(Mem::Base(R_REGS, doff), Xmm::Xmm0, Xmm::Xmm2);
                    self.a.jmp(self.pc_labels[pc + 5]);

                    self.a.bind(slow_ow);
                    self.a.movzx_r_m8(Reg::Rax, Mem::Base(R_REGS, doff + VAL_OFF_TAG));
                    self.a.cmp32_r_imm32(Reg::Rax, TAG_STRING as i32);
                    self.a.jcc(Cond::E, miss);
                    self.a.cmp32_r_imm32(Reg::Rax, TAG_BIGINT as i32);
                    self.a.jcc(Cond::E, miss);
                    self.a.jmp(after_ow);
                } else {
                    self.emit_fast_arith_xmm(arith_op);
                    self.a.cmp_rr(R_VLEN, R_VCAP);
                    self.a.jcc(Cond::Ae, miss);
                    self.emit_val_push_addr(Reg::Rcx);
                    self.emit_store_num_16(Mem::Base(Reg::Rcx, 0), Xmm::Xmm0, Xmm::Xmm2);
                    self.a.inc_r(R_VLEN);
                    self.a.jmp(self.pc_labels[pc + 4]);
                }
            }

            Op::ArithTR { .. } | Op::ArithTI { .. } | Op::ArithTK { .. } => {
                let Some(&arith_op) = self.proto.ops.get(pc + 2) else {
                    return;
                };
                if !is_fast_arith_op(arith_op) {
                    return;
                }
                let miss = self.pc_labels[pc + 1];
                let str_append_fused = match op {
                    Op::ArithTR { b }
                        if matches!(arith_op, Op::Add)
                            && (b as u32) < self.proto.nregs
                            && pc + 5 <= self.proto.ops.len()
                            && !self.is_jump_target[pc + 1]
                            && !self.is_jump_target[pc + 2]
                            && !self.is_jump_target[pc + 3]
                            && !self.is_jump_target[pc + 4]
                            && matches!(self.proto.ops.get(pc + 3), Some(Op::Add)) =>
                    {
                        match self.proto.ops.get(pc + 4) {
                            Some(&Op::SetReg(d)) if (d as u32) < self.proto.nregs => Some((b, d, u32::MAX)),
                            Some(&Op::SetRegChecked { slot: d, name }) if (d as u32) < self.proto.nregs => {
                                Some((b, d, name))
                            }
                            _ => None,
                        }
                    }
                    _ => None,
                };
                self.a.cmp_r_m64(R_VLEN, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.jcc(Cond::Be, miss);
                self.emit_val_slot_addr(Reg::Rcx, 1);
                let str_append_lbl = str_append_fused.map(|_| self.a.label());
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_NUMBER);
                self.a.jcc(Cond::Ne, str_append_lbl.unwrap_or(miss));
                self.a.movsd_xm(Xmm::Xmm0, Mem::Base(Reg::Rcx, VAL_OFF_NUM));
                if !self.emit_load_fast_right(op, Xmm::Xmm1, miss) {
                    if let (Some(lbl), Some((b, d, check_name))) = (str_append_lbl, str_append_fused) {
                        self.a.bind(lbl);
                        self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_STRING);
                        self.a.jcc(Cond::Ne, miss);
                        self.a.mov_mr(Mem::Base(R_CTX, CTX_OFF_VAL_LEN), R_VLEN);
                        self.a.mov_rr(C_ARG_REGS[0], R_CTX);
                        self.a.mov_r_imm64(C_ARG_REGS[1], b as u64);
                        self.a.mov_r_imm64(C_ARG_REGS[2], d as u64);
                        self.a.mov_r_imm64(C_ARG_REGS[3], check_name as u64);
                        self.a.mov_r_imm64(Reg::Rax, jit_str_append_prefix_num as *const () as usize as u64);
                        self.a.call_r(Reg::Rax);
                        self.emit_reload_ptrs();
                        self.a.test32_rr(Reg::Rax, Reg::Rax);
                        self.a.jcc(Cond::E, self.pc_labels[pc + 5]);
                        self.a.jmp(miss);
                    }
                    return;
                }
                let dest = match self.proto.ops.get(pc + 3) {
                    Some(&Op::SetReg(d)) if (d as u32) < self.proto.nregs => Some((d, false)),
                    Some(&Op::SetRegChecked { slot: d, .. }) if (d as u32) < self.proto.nregs => Some((d, true)),
                    _ => None,
                };
                if let Some((d, checked)) = dest {
                    let doff = (d as i32) * VALUE_SIZE;
                    if checked {
                        self.a.cmp_m8_imm8(Mem::Base(R_REGS, doff + VAL_OFF_TAG), TAG_NONE);
                        self.a.jcc(Cond::E, miss);
                    }
                    self.a.movzx_r_m8(Reg::Rax, Mem::Base(R_REGS, doff + VAL_OFF_TAG));
                    self.a.cmp32_r_imm32(Reg::Rax, TAG_STRING as i32);
                    self.a.jcc(Cond::E, miss);
                    self.a.cmp32_r_imm32(Reg::Rax, TAG_BIGINT as i32);
                    self.a.jcc(Cond::E, miss);
                    self.emit_fast_arith_xmm(arith_op);
                    self.emit_store_num_16(Mem::Base(R_REGS, doff), Xmm::Xmm0, Xmm::Xmm2);
                    self.a.dec_r(R_VLEN);
                    self.a.jmp(self.pc_labels[pc + 4]);
                } else {
                    self.emit_fast_arith_xmm(arith_op);
                    self.emit_val_slot_addr(Reg::Rcx, 1);
                    self.emit_store_num_16(Mem::Base(Reg::Rcx, 0), Xmm::Xmm0, Xmm::Xmm2);
                    self.a.jmp(self.pc_labels[pc + 3]);
                }
                if let (Some(lbl), Some((b, d, check_name))) = (str_append_lbl, str_append_fused) {
                    self.a.bind(lbl);
                    self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_STRING);
                    self.a.jcc(Cond::Ne, miss);
                    self.a.mov_mr(Mem::Base(R_CTX, CTX_OFF_VAL_LEN), R_VLEN);
                    self.a.mov_rr(C_ARG_REGS[0], R_CTX);
                    self.a.mov_r_imm64(C_ARG_REGS[1], b as u64);
                    self.a.mov_r_imm64(C_ARG_REGS[2], d as u64);
                    self.a.mov_r_imm64(C_ARG_REGS[3], check_name as u64);
                    self.a.mov_r_imm64(Reg::Rax, jit_str_append_prefix_num as *const () as usize as u64);
                    self.a.call_r(Reg::Rax);
                    self.emit_reload_ptrs();
                    self.a.test32_rr(Reg::Rax, Reg::Rax);
                    self.a.jcc(Cond::E, self.pc_labels[pc + 5]);
                    self.a.jmp(miss);
                }
            }

            // ---- Stack binary arithmetic & bitwise ----
            Op::Add => {
                // Fuse `Op::Add; SetReg(dst)` / `SetRegChecked { slot: dst, name }` when `pc + 1`
                // is not a jump target, enabling O(1) in-place string append (`s += ...`).
                let fused_dst = if !self.is_jump_target[pc + 1] {
                    match self.proto.ops.get(pc + 1) {
                        Some(&Op::SetReg(d)) if (d as u32) < self.proto.nregs => Some((d, u32::MAX)),
                        Some(&Op::SetRegChecked { slot: d, name }) if (d as u32) < self.proto.nregs => Some((d, name)),
                        _ => None,
                    }
                } else {
                    None
                };
                if let Some((dst, check_name)) = fused_dst {
                    let slow = self.a.label();
                    self.a.mov_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                    self.a.add_r_imm32(Reg::Rax, 2);
                    self.a.cmp_rr(R_VLEN, Reg::Rax);
                    self.a.jcc(Cond::B, slow);
                    self.emit_val_slot_addr(Reg::Rcx, 2);
                    self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_NUMBER);
                    self.a.jcc(Cond::Ne, slow);
                    self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VALUE_SIZE + VAL_OFF_TAG), TAG_NUMBER);
                    self.a.jcc(Cond::Ne, slow);
                    let doff = (dst as i32) * VALUE_SIZE;
                    if check_name != u32::MAX {
                        self.a.cmp_m8_imm8(Mem::Base(R_REGS, doff + VAL_OFF_TAG), TAG_NONE);
                        self.a.jcc(Cond::E, slow);
                    }
                    self.a.movzx_r_m8(Reg::Rax, Mem::Base(R_REGS, doff + VAL_OFF_TAG));
                    self.a.cmp32_r_imm32(Reg::Rax, TAG_STRING as i32);
                    self.a.jcc(Cond::E, slow);
                    self.a.cmp32_r_imm32(Reg::Rax, TAG_BIGINT as i32);
                    self.a.jcc(Cond::E, slow);
                    self.a.movsd_xm(Xmm::Xmm0, Mem::Base(Reg::Rcx, VAL_OFF_NUM));
                    self.a.movsd_xm(Xmm::Xmm1, Mem::Base(Reg::Rcx, VALUE_SIZE + VAL_OFF_NUM));
                    self.a.addsd_xx(Xmm::Xmm0, Xmm::Xmm1);
                    self.a.sub_r_imm32(R_VLEN, 2);
                    self.emit_store_num_16(Mem::Base(R_REGS, doff), Xmm::Xmm0, Xmm::Xmm2);
                    self.a.jmp(self.pc_labels[pc + 2]);

                    self.a.bind(slow);
                    self.emit_call_helper4(
                        jit_add_into_reg as *const () as usize,
                        pc as u64,
                        dst as u64,
                        check_name as u64,
                    );
                    self.a.jmp(self.pc_labels[pc + 2]);
                } else {
                    let slow = self.a.label();
                    let done = self.a.label();
                    self.a.mov_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                    self.a.add_r_imm32(Reg::Rax, 2);
                    self.a.cmp_rr(R_VLEN, Reg::Rax);
                    self.a.jcc(Cond::B, slow);
                    self.emit_val_slot_addr(Reg::Rcx, 2);
                    self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_NUMBER);
                    self.a.jcc(Cond::Ne, slow);
                    self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VALUE_SIZE + VAL_OFF_TAG), TAG_NUMBER);
                    self.a.jcc(Cond::Ne, slow);
                    self.a.movsd_xm(Xmm::Xmm0, Mem::Base(Reg::Rcx, VAL_OFF_NUM));
                    self.a.movsd_xm(Xmm::Xmm1, Mem::Base(Reg::Rcx, VALUE_SIZE + VAL_OFF_NUM));
                    self.a.addsd_xx(Xmm::Xmm0, Xmm::Xmm1);
                    self.a.dec_r(R_VLEN);
                    self.emit_store_num_16(Mem::Base(Reg::Rcx, 0), Xmm::Xmm0, Xmm::Xmm2);
                    self.a.jmp(done);

                    self.a.bind(slow);
                    self.emit_call_helper2(jit_add_slow as *const () as usize, pc as u64);
                    self.a.bind(done);
                }
            }

            Op::Sub | Op::Mul | Op::Div | Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr | Op::UShr => {
                let bail = self.bailout_label(pc);
                self.a.mov_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.add_r_imm32(Reg::Rax, 2);
                self.a.cmp_rr(R_VLEN, Reg::Rax);
                self.a.jcc(Cond::B, bail);
                self.emit_val_slot_addr(Reg::Rcx, 2);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_NUMBER);
                self.a.jcc(Cond::Ne, bail);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VALUE_SIZE + VAL_OFF_TAG), TAG_NUMBER);
                self.a.jcc(Cond::Ne, bail);
                self.a.movsd_xm(Xmm::Xmm0, Mem::Base(Reg::Rcx, VAL_OFF_NUM));
                self.a.movsd_xm(Xmm::Xmm1, Mem::Base(Reg::Rcx, VALUE_SIZE + VAL_OFF_NUM));
                self.emit_fast_arith_xmm(op);
                self.a.dec_r(R_VLEN);
                self.emit_val_slot_addr(Reg::Rcx, 1);
                self.emit_store_num_16(Mem::Base(Reg::Rcx, 0), Xmm::Xmm0, Xmm::Xmm2);
            }

            Op::Mod => {
                let bail = self.bailout_label(pc);
                let slow_mod = self.a.label();
                let mod_done = self.a.label();
                self.a.mov_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.add_r_imm32(Reg::Rax, 2);
                self.a.cmp_rr(R_VLEN, Reg::Rax);
                self.a.jcc(Cond::B, bail);
                self.emit_val_slot_addr(Reg::Rcx, 2);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_NUMBER);
                self.a.jcc(Cond::Ne, bail);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VALUE_SIZE + VAL_OFF_TAG), TAG_NUMBER);
                self.a.jcc(Cond::Ne, bail);
                self.a.movsd_xm(Xmm::Xmm0, Mem::Base(Reg::Rcx, VAL_OFF_NUM));
                self.a.movsd_xm(Xmm::Xmm1, Mem::Base(Reg::Rcx, VALUE_SIZE + VAL_OFF_NUM));
                // Fast inline 32-bit unsigned div when a >= 0 and b > 0 are exact i32s.
                self.a.cvttsd2si32(Reg::Rax, Xmm::Xmm0);
                self.a.test32_rr(Reg::Rax, Reg::Rax);
                self.a.jcc(Cond::S, slow_mod);
                self.a.cvttsd2si32(Reg::R8, Xmm::Xmm1);
                self.a.test32_rr(Reg::R8, Reg::R8);
                self.a.jcc(Cond::Le, slow_mod);
                self.a.cvtsi2sd32(Xmm::Xmm2, Reg::Rax);
                self.a.ucomisd_xx(Xmm::Xmm2, Xmm::Xmm0);
                self.a.jcc(Cond::Ne, slow_mod);
                self.a.jcc(Cond::P, slow_mod);
                self.a.cvtsi2sd32(Xmm::Xmm2, Reg::R8);
                self.a.ucomisd_xx(Xmm::Xmm2, Xmm::Xmm1);
                self.a.jcc(Cond::Ne, slow_mod);
                self.a.jcc(Cond::P, slow_mod);
                // Guard against -0.0 (whose sign bit is 1, though a >= 0 passed) — for -0.0 % pos, JS result is -0.0!
                self.a.movq_rx(Reg::Rdx, Xmm::Xmm0);
                self.a.test_rr(Reg::Rdx, Reg::Rdx);
                self.a.jcc(Cond::S, slow_mod);
                self.a.xor32_rr(Reg::Rdx, Reg::Rdx);
                self.a.div32_r(Reg::R8);
                self.a.cvtsi2sd32(Xmm::Xmm0, Reg::Rdx);
                self.a.jmp(mod_done);

                self.a.bind(slow_mod);
                self.a.mov_r_imm64(Reg::Rax, jit_js_mod as *const () as usize as u64);
                self.a.call_r(Reg::Rax);

                self.a.bind(mod_done);
                self.a.dec_r(R_VLEN);
                self.emit_val_slot_addr(Reg::Rcx, 1);
                self.emit_store_num_16(Mem::Base(Reg::Rcx, 0), Xmm::Xmm0, Xmm::Xmm2);
            }

            // ---- Unary ops ----
            Op::Neg => {
                let bail = self.bailout_label(pc);
                self.a.cmp_r_m64(R_VLEN, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.jcc(Cond::Be, bail);
                self.emit_val_slot_addr(Reg::Rcx, 1);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_NUMBER);
                self.a.jcc(Cond::Ne, bail);
                self.a.movsd_xm(Xmm::Xmm0, Mem::Base(Reg::Rcx, VAL_OFF_NUM));
                let mask = self.const_neg_mask();
                self.a.xorpd_x_label(Xmm::Xmm0, mask);
                self.emit_store_num_16(Mem::Base(Reg::Rcx, 0), Xmm::Xmm0, Xmm::Xmm2);
            }

            Op::BitNot => {
                let bail = self.bailout_label(pc);
                self.a.cmp_r_m64(R_VLEN, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.jcc(Cond::Be, bail);
                self.emit_val_slot_addr(Reg::Rcx, 1);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_NUMBER);
                self.a.jcc(Cond::Ne, bail);
                self.a.movsd_xm(Xmm::Xmm0, Mem::Base(Reg::Rcx, VAL_OFF_NUM));
                self.emit_to_int32(Reg::Rax, Xmm::Xmm0);
                self.a.not32_r(Reg::Rax);
                self.a.cvtsi2sd32(Xmm::Xmm0, Reg::Rax);
                self.emit_val_slot_addr(Reg::Rcx, 1);
                self.emit_store_num_16(Mem::Base(Reg::Rcx, 0), Xmm::Xmm0, Xmm::Xmm2);
            }

            Op::Inc | Op::Dec => {
                let bail = self.bailout_label(pc);
                self.a.cmp_r_m64(R_VLEN, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.jcc(Cond::Be, bail);
                self.emit_val_slot_addr(Reg::Rcx, 1);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_NUMBER);
                self.a.jcc(Cond::Ne, bail);
                self.a.movsd_xm(Xmm::Xmm0, Mem::Base(Reg::Rcx, VAL_OFF_NUM));
                let one = self.const_one();
                if matches!(op, Op::Inc) {
                    self.a.addsd_x_label(Xmm::Xmm0, one);
                } else {
                    self.a.movsd_x_label(Xmm::Xmm1, one);
                    self.a.subsd_xx(Xmm::Xmm0, Xmm::Xmm1);
                }
                self.emit_store_num_16(Mem::Base(Reg::Rcx, 0), Xmm::Xmm0, Xmm::Xmm2);
            }

            Op::Not => {
                let bail = self.bailout_label(pc);
                let (truthy, falsy, store) = (self.a.label(), self.a.label(), self.a.label());
                self.a.cmp_r_m64(R_VLEN, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.jcc(Cond::Be, bail);
                self.emit_val_slot_addr(Reg::R8, 1);
                self.emit_truthy_test(Reg::R8, truthy, falsy, bail);
                self.a.bind(truthy);
                self.emit_drop_if_rc(Reg::R8);
                self.a.xor32_rr(Reg::Rdx, Reg::Rdx);
                self.a.jmp(store);
                self.a.bind(falsy);
                self.emit_drop_if_rc(Reg::R8);
                self.a.mov_r_imm32(Reg::Rdx, 1);
                self.a.bind(store);
                self.a.shl_r_imm8(Reg::Rdx, 8);
                self.a.add_r_imm32(Reg::Rdx, TAG_BOOL as i32);
                self.a.movq_xr(Xmm::Xmm0, Reg::Rdx);
                self.emit_val_slot_addr(Reg::Rcx, 1);
                self.a.movdqu_mx(Mem::Base(Reg::Rcx, 0), Xmm::Xmm0);
            }

            // ---- Stack comparisons & type checks ----
            Op::TypeOf => {
                // Fuse `typeof x === "literal"` / `!==` / `JumpIfNotCmp { cmp: 4 | 5 }` into
                // a zero-allocation inline tag check (with fallback to zero-sync `jit_typeof`
                // for `"object"` / `"function"` on `TAG_OBJECT` values).
                let fused = if pc + 2 < self.proto.ops.len()
                    && !self.is_jump_target[pc + 1]
                    && !self.is_jump_target[pc + 2]
                {
                    if let Op::Const(ci) = self.proto.ops[pc + 1] {
                        if let Some(Value::String(s)) = self.proto.consts.get(ci as usize) {
                            match self.proto.ops[pc + 2] {
                                Op::StrictEq => Some((s.to_rust_string(), false, None)),
                                Op::StrictNe => Some((s.to_rust_string(), true, None)),
                                Op::JumpIfNotCmp { cmp: 4, target } if (target as usize) <= self.proto.ops.len() => {
                                    Some((s.to_rust_string(), false, Some(target as usize)))
                                }
                                Op::JumpIfNotCmp { cmp: 5, target } if (target as usize) <= self.proto.ops.len() => {
                                    Some((s.to_rust_string(), true, Some(target as usize)))
                                }
                                _ => None,
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };

                if let Some((lit, negate, jump_target)) = fused {
                    let slow = self.a.label();
                    let is_match = self.a.label();
                    let not_match = self.a.label();
                    self.a.cmp_r_m64(R_VLEN, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                    self.a.jcc(Cond::Be, slow);
                    self.emit_val_slot_addr(Reg::R8, 1);
                    self.a.movzx_r_m8(Reg::Rax, Mem::Base(Reg::R8, VAL_OFF_TAG));
                    match lit.as_str() {
                        "undefined" => {
                            self.a.cmp32_r_imm32(Reg::Rax, TAG_UNDEFINED as i32);
                            self.a.jcc(Cond::E, is_match);
                            self.a.cmp32_r_imm32(Reg::Rax, TAG_OBJECT as i32);
                            self.a.jcc(Cond::Ne, not_match);
                            self.a.mov32_rm(Reg::Rdx, Mem::Base(Reg::R8, VAL_OFF_OBJ));
                            self.a.mov32_rm(Reg::Rcx, Mem::Base(R_CTX, CTX_OFF_HTML_DDA));
                            self.a.cmp32_rr(Reg::Rdx, Reg::Rcx);
                            self.a.jcc(Cond::E, is_match);
                            self.a.jmp(not_match);
                        }
                        "boolean" => {
                            self.a.cmp32_r_imm32(Reg::Rax, TAG_BOOL as i32);
                            self.a.jcc(Cond::E, is_match);
                            self.a.jmp(not_match);
                        }
                        "number" => {
                            self.a.cmp32_r_imm32(Reg::Rax, TAG_NUMBER as i32);
                            self.a.jcc(Cond::E, is_match);
                            self.a.jmp(not_match);
                        }
                        "string" => {
                            self.a.cmp32_r_imm32(Reg::Rax, TAG_STRING as i32);
                            self.a.jcc(Cond::E, is_match);
                            self.a.jmp(not_match);
                        }
                        "symbol" => {
                            self.a.cmp32_r_imm32(Reg::Rax, TAG_SYMBOL as i32);
                            self.a.jcc(Cond::E, is_match);
                            self.a.jmp(not_match);
                        }
                        "bigint" => {
                            self.a.cmp32_r_imm32(Reg::Rax, TAG_BIGINT as i32);
                            self.a.jcc(Cond::E, is_match);
                            self.a.jmp(not_match);
                        }
                        "object" => {
                            self.a.cmp32_r_imm32(Reg::Rax, TAG_NULL as i32);
                            self.a.jcc(Cond::E, is_match);
                            self.a.cmp32_r_imm32(Reg::Rax, TAG_OBJECT as i32);
                            self.a.jcc(Cond::E, slow);
                            self.a.jmp(not_match);
                        }
                        "function" => {
                            self.a.cmp32_r_imm32(Reg::Rax, TAG_OBJECT as i32);
                            self.a.jcc(Cond::E, slow);
                            self.a.jmp(not_match);
                        }
                        _ => {
                            self.a.jmp(not_match);
                        }
                    }

                    self.a.bind(is_match);
                    self.emit_drop_if_rc(Reg::R8);
                    if let Some(target) = jump_target {
                        self.a.dec_r(R_VLEN);
                        self.a.jmp(if negate { self.pc_labels[target] } else { self.pc_labels[pc + 3] });
                    } else {
                        self.emit_val_slot_addr(Reg::Rcx, 1);
                        self.emit_store_const_16(
                            Mem::Base(Reg::Rcx, 0),
                            (TAG_BOOL as u64) | (u64::from(!negate) << 8),
                            0,
                            Xmm::Xmm0,
                        );
                        self.a.jmp(self.pc_labels[pc + 3]);
                    }

                    self.a.bind(not_match);
                    self.emit_drop_if_rc(Reg::R8);
                    if let Some(target) = jump_target {
                        self.a.dec_r(R_VLEN);
                        self.a.jmp(if negate { self.pc_labels[pc + 3] } else { self.pc_labels[target] });
                    } else {
                        self.emit_val_slot_addr(Reg::Rcx, 1);
                        self.emit_store_const_16(
                            Mem::Base(Reg::Rcx, 0),
                            (TAG_BOOL as u64) | (u64::from(negate) << 8),
                            0,
                            Xmm::Xmm0,
                        );
                        self.a.jmp(self.pc_labels[pc + 3]);
                    }

                    self.a.bind(slow);
                    self.emit_call_void1(jit_typeof as *const () as usize);
                } else {
                    self.emit_call_void1(jit_typeof as *const () as usize);
                }
            }
            Op::InstanceOf => {
                self.emit_call_helper2(jit_instanceof as *const () as usize, pc as u64);
            }
            Op::In => {
                self.emit_call_helper2(jit_in_op as *const () as usize, pc as u64);
            }
            Op::StrictEq | Op::StrictNe => {
                let negate = u64::from(matches!(op, Op::StrictNe));
                let cmp = if negate == 0 { 4 } else { 5 };
                let bail = self.bailout_label(pc);
                let slow = self.a.label();
                let diff_tags = self.a.label();
                let not_num = self.a.label();
                let not_bool = self.a.label();
                let cmp_u32 = self.a.label();
                let ret_eq = self.a.label();
                let ret_ne = self.a.label();
                let done = self.a.label();
                self.a.mov_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.add_r_imm32(Reg::Rax, 2);
                self.a.cmp_rr(R_VLEN, Reg::Rax);
                self.a.jcc(Cond::B, bail);
                self.emit_val_slot_addr(Reg::Rcx, 2);
                self.a.movzx_r_m8(Reg::R8, Mem::Base(Reg::Rcx, VAL_OFF_TAG));
                self.a.movzx_r_m8(Reg::R9, Mem::Base(Reg::Rcx, VALUE_SIZE + VAL_OFF_TAG));
                self.a.cmp32_rr(Reg::R8, Reg::R9);
                self.a.jcc(Cond::Ne, diff_tags);

                // Same tag: Number, Undefined/Null, Bool, Object/Symbol inline; String/BigInt -> slow.
                self.a.cmp32_r_imm32(Reg::R8, TAG_NUMBER as i32);
                self.a.jcc(Cond::Ne, not_num);
                self.a.movsd_xm(Xmm::Xmm0, Mem::Base(Reg::Rcx, VAL_OFF_NUM));
                self.a.movsd_xm(Xmm::Xmm1, Mem::Base(Reg::Rcx, VALUE_SIZE + VAL_OFF_NUM));
                self.a.dec_r(R_VLEN);
                self.emit_cmp_bool_xmm(cmp, Mem::Base(Reg::Rcx, 0));
                self.a.jmp(done);

                self.a.bind(not_num);
                self.a.cmp32_r_imm32(Reg::R8, TAG_NULL as i32);
                self.a.jcc(Cond::Be, ret_eq);
                self.a.cmp32_r_imm32(Reg::R8, TAG_BOOL as i32);
                self.a.jcc(Cond::Ne, not_bool);
                self.a.movzx_r_m8(Reg::Rax, Mem::Base(Reg::Rcx, VAL_OFF_BOOL));
                self.a.movzx_r_m8(Reg::Rdx, Mem::Base(Reg::Rcx, VALUE_SIZE + VAL_OFF_BOOL));
                self.a.cmp32_rr(Reg::Rax, Reg::Rdx);
                self.a.jcc(Cond::E, ret_eq);
                self.a.jmp(ret_ne);

                self.a.bind(not_bool);
                self.a.cmp32_r_imm32(Reg::R8, TAG_OBJECT as i32);
                self.a.jcc(Cond::E, cmp_u32);
                self.a.cmp32_r_imm32(Reg::R8, TAG_SYMBOL as i32);
                self.a.jcc(Cond::Ne, slow);

                self.a.bind(cmp_u32);
                self.a.mov32_rm(Reg::Rax, Mem::Base(Reg::Rcx, VAL_OFF_OBJ));
                self.a.mov32_rm(Reg::Rdx, Mem::Base(Reg::Rcx, VALUE_SIZE + VAL_OFF_OBJ));
                self.a.cmp32_rr(Reg::Rax, Reg::Rdx);
                self.a.jcc(Cond::E, ret_eq);
                self.a.jmp(ret_ne);

                // Different tags: always unequal (if neither is String/BigInt, zero Rc drop needed).
                self.a.bind(diff_tags);
                self.a.cmp32_r_imm32(Reg::R8, TAG_STRING as i32);
                self.a.jcc(Cond::E, slow);
                self.a.cmp32_r_imm32(Reg::R8, TAG_BIGINT as i32);
                self.a.jcc(Cond::E, slow);
                self.a.cmp32_r_imm32(Reg::R9, TAG_STRING as i32);
                self.a.jcc(Cond::E, slow);
                self.a.cmp32_r_imm32(Reg::R9, TAG_BIGINT as i32);
                self.a.jcc(Cond::E, slow);

                self.a.bind(ret_ne);
                self.a.dec_r(R_VLEN);
                self.emit_store_const_16(Mem::Base(Reg::Rcx, 0), (TAG_BOOL as u64) | (negate << 8), 0, Xmm::Xmm2);
                self.a.jmp(done);

                self.a.bind(ret_eq);
                self.a.dec_r(R_VLEN);
                self.emit_store_const_16(Mem::Base(Reg::Rcx, 0), (TAG_BOOL as u64) | ((1 - negate) << 8), 0, Xmm::Xmm2);

                self.a.bind(done);
                self.cold.push(ColdStub::CallVoid2 {
                    label: slow,
                    resume: done,
                    func: jit_strict_eq as *const () as usize,
                    arg1: negate,
                });
            }
            Op::Eq | Op::Ne => {
                let negate = u64::from(matches!(op, Op::Ne));
                let cmp = if negate == 0 { 4 } else { 5 };
                let bail = self.bailout_label(pc);
                let slow = self.a.label();
                let done = self.a.label();
                self.a.mov_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.add_r_imm32(Reg::Rax, 2);
                self.a.cmp_rr(R_VLEN, Reg::Rax);
                self.a.jcc(Cond::B, bail);
                self.emit_val_slot_addr(Reg::Rcx, 2);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_NUMBER);
                self.a.jcc(Cond::Ne, slow);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VALUE_SIZE + VAL_OFF_TAG), TAG_NUMBER);
                self.a.jcc(Cond::Ne, slow);
                self.a.movsd_xm(Xmm::Xmm0, Mem::Base(Reg::Rcx, VAL_OFF_NUM));
                self.a.movsd_xm(Xmm::Xmm1, Mem::Base(Reg::Rcx, VALUE_SIZE + VAL_OFF_NUM));
                self.a.dec_r(R_VLEN);
                self.emit_cmp_bool_xmm(cmp, Mem::Base(Reg::Rcx, 0));
                self.a.bind(done);
                self.cold.push(ColdStub::CallHelper3 {
                    label: slow,
                    resume: done,
                    func: jit_abstract_eq as *const () as usize,
                    arg1: pc as u64,
                    arg2: negate,
                });
            }
            Op::Lt | Op::Gt | Op::Le | Op::Ge => {
                let cmp = match op {
                    Op::Lt => 0,
                    Op::Gt => 1,
                    Op::Le => 2,
                    _ => 3,
                };
                let bail = self.bailout_label(pc);
                self.a.mov_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.add_r_imm32(Reg::Rax, 2);
                self.a.cmp_rr(R_VLEN, Reg::Rax);
                self.a.jcc(Cond::B, bail);
                self.emit_val_slot_addr(Reg::Rcx, 2);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_NUMBER);
                self.a.jcc(Cond::Ne, bail);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VALUE_SIZE + VAL_OFF_TAG), TAG_NUMBER);
                self.a.jcc(Cond::Ne, bail);
                self.a.movsd_xm(Xmm::Xmm0, Mem::Base(Reg::Rcx, VAL_OFF_NUM));
                self.a.movsd_xm(Xmm::Xmm1, Mem::Base(Reg::Rcx, VALUE_SIZE + VAL_OFF_NUM));
                self.a.dec_r(R_VLEN);
                self.emit_cmp_bool_xmm(cmp, Mem::Base(Reg::Rcx, 0));
            }

            // ---- Control flow ----
            Op::Jump(t) => {
                if (t as usize) <= self.proto.ops.len() {
                    self.a.jmp(self.pc_labels[t as usize]);
                } else {
                    self.emit_bailout(pc);
                }
            }

            Op::Loop(t) => {
                if (t as usize) > self.proto.ops.len() {
                    self.emit_bailout(pc);
                    return;
                }
                // If `t` has a Tier-2 wrapper, Tier-1's own back-edge jumps to the Tier-1 body
                // once Tier-2 has already missed its pre-header. For outer loops (containing an
                // inner `Op::Loop`), OSR may have entered inside the inner loop without ever
                // trying the outer Tier-2 wrapper, so check `fail_bit` first and promote once!
                let t2_info = self
                    .tier1_loop_headers
                    .iter()
                    .find(|&&(hp, _, _)| hp == t as usize)
                    .copied();
                let has_inner = (t as usize) < pc
                    && self.proto.ops[t as usize..pc].iter().any(|o| matches!(o, Op::Loop(_)));
                let target = t2_info.map(|(_, l, _)| l).unwrap_or(self.pc_labels[t as usize]);
                let sp_lbl = self.a.label();
                self.a.mov32_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_TICK));
                self.a.sub_r_imm32(Reg::Rax, 1);
                self.a.mov32_mr(Mem::Base(R_CTX, CTX_OFF_TICK), Reg::Rax);
                self.a.jcc(Cond::Le, sp_lbl);
                if let Some((_, _, Some(bit))) = t2_info.filter(|_| has_inner) {
                    let promote_chk = self.a.label();
                    self.a.bind(promote_chk);
                    self.a.mov_rm(Reg::Rcx, Mem::Base(Reg::Rsp, T2_FAIL_MASK_OFF));
                    self.a.mov_r_imm64(Reg::Rdx, 1u64 << bit);
                    self.a.test_rr(Reg::Rcx, Reg::Rdx);
                    self.a.jcc(Cond::E, self.pc_labels[t as usize]);
                    self.a.jmp(target);
                    self.cold.push(ColdStub::Safepoint { label: sp_lbl, target: promote_chk, pc: t as usize });
                } else {
                    self.a.jmp(target);
                    self.cold.push(ColdStub::Safepoint { label: sp_lbl, target, pc: t as usize });
                }
            }

            Op::JumpIfFalse(t) | Op::JumpIfTrue(t) => {
                if (t as usize) > self.proto.ops.len() {
                    self.emit_bailout(pc);
                    return;
                }
                let jump_if_true = matches!(op, Op::JumpIfTrue(_));
                let target = self.pc_labels[t as usize];
                let bail = self.bailout_label(pc);
                let (truthy, falsy, done) = (self.a.label(), self.a.label(), self.a.label());
                self.a.cmp_r_m64(R_VLEN, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.jcc(Cond::Be, bail);
                self.emit_val_slot_addr(Reg::R8, 1);
                // Booleans first and without a drop: the common case.
                let not_bool = self.a.label();
                self.a.cmp_m8_imm8(Mem::Base(Reg::R8, VAL_OFF_TAG), TAG_BOOL);
                self.a.jcc(Cond::Ne, not_bool);
                self.a.movzx_r_m8(Reg::Rdx, Mem::Base(Reg::R8, VAL_OFF_BOOL));
                self.a.dec_r(R_VLEN);
                self.a.test32_rr(Reg::Rdx, Reg::Rdx);
                self.a.jcc(if jump_if_true { Cond::Ne } else { Cond::E }, target);
                self.a.jmp(done);
                self.a.bind(not_bool);
                self.emit_truthy_test(Reg::R8, truthy, falsy, bail);
                self.a.bind(truthy);
                self.emit_pop_slot(Reg::R8);
                if jump_if_true {
                    self.a.jmp(target);
                } else {
                    self.a.jmp(done);
                }
                self.a.bind(falsy);
                self.emit_pop_slot(Reg::R8);
                if !jump_if_true {
                    self.a.jmp(target);
                }
                self.a.bind(done);
            }

            // `a || b` / `a && b`: the value stays when the jump is taken.
            Op::JumpIfTrueKeep(t) | Op::JumpIfFalseKeep(t) => {
                if (t as usize) > self.proto.ops.len() {
                    self.emit_bailout(pc);
                    return;
                }
                let jump_if_true = matches!(op, Op::JumpIfTrueKeep(_));
                let target = self.pc_labels[t as usize];
                let bail = self.bailout_label(pc);
                let (truthy, falsy, done) = (self.a.label(), self.a.label(), self.a.label());
                self.a.cmp_r_m64(R_VLEN, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.jcc(Cond::Be, bail);
                self.emit_val_slot_addr(Reg::R8, 1);
                self.emit_truthy_test(Reg::R8, truthy, falsy, bail);
                self.a.bind(truthy);
                if jump_if_true {
                    self.a.jmp(target);
                } else {
                    self.emit_pop_slot(Reg::R8);
                    self.a.jmp(done);
                }
                self.a.bind(falsy);
                if jump_if_true {
                    self.emit_pop_slot(Reg::R8);
                } else {
                    self.a.jmp(target);
                }
                self.a.bind(done);
            }

            Op::JumpIfNotCmp { cmp, target } => {
                if (target as usize) > self.proto.ops.len() {
                    self.emit_bailout(pc);
                    return;
                }
                let bail = self.bailout_label(pc);
                let slow = self.a.label();
                let resume = self.a.label();
                let done = self.a.label();
                let target_lbl = self.pc_labels[target as usize];
                self.a.mov_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.add_r_imm32(Reg::Rax, 2);
                self.a.cmp_rr(R_VLEN, Reg::Rax);
                self.a.jcc(Cond::B, bail);
                self.emit_val_slot_addr(Reg::Rcx, 2);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_NUMBER);
                self.a.jcc(Cond::Ne, slow);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VALUE_SIZE + VAL_OFF_TAG), TAG_NUMBER);
                self.a.jcc(Cond::Ne, slow);
                self.a.movsd_xm(Xmm::Xmm0, Mem::Base(Reg::Rcx, VAL_OFF_NUM));
                self.a.movsd_xm(Xmm::Xmm1, Mem::Base(Reg::Rcx, VALUE_SIZE + VAL_OFF_NUM));
                self.a.sub_r_imm32(R_VLEN, 2);
                self.emit_jump_if_not_cmp_xmm(cmp, target_lbl);
                self.a.jmp(done);
                self.a.bind(resume);
                self.a.dec_r(R_VLEN);
                self.emit_val_slot_addr(Reg::Rcx, 0);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_BOOL), 0);
                self.a.jcc(Cond::E, target_lbl);
                self.a.bind(done);
                self.cold.push(ColdStub::CallHelper3 {
                    label: slow,
                    resume,
                    func: jit_jump_if_not_cmp as *const () as usize,
                    arg1: pc as u64,
                    arg2: cmp as u64,
                });
            }

            Op::GetLocalProp { hops: 0, slot, name: ic }
            | Op::GetLocalCheckedProp { hops: 0, slot, aux: ic } => {
                let (checked_var, ic) = match op {
                    Op::GetLocalCheckedProp { aux, .. } => {
                        if (aux as usize + 1) >= self.proto.aux.len() {
                            self.emit_bailout(pc);
                            return;
                        }
                        (Some(self.proto.aux[aux as usize]), self.proto.aux[aux as usize + 1])
                    }
                    _ => (None, ic),
                };
                let l = self.layout;
                let is_length = self.proto.ics.get(ic as usize).is_some_and(|e| e.name == atoms::LENGTH);
                let slow = self.a.label();
                let hit = self.a.label();
                let done = self.a.label();
                self.ensure_stack(1);
                self.a.mov32_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_CUR_ENV));
                self.a.cmp_r_m64(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_ENVS_LEN));
                self.a.jcc(Cond::Ae, slow);
                self.a.imul_r_imm32(Reg::Rdx, Reg::Rax, l.env_size);
                self.a.mov_rm(Reg::R11, Mem::Base(R_CTX, CTX_OFF_ENVS_PTR));
                self.a.add_rr(Reg::Rdx, Reg::R11);
                if slot == 0 {
                    let use_vec = self.a.label();
                    let have_ptr = self.a.label();
                    self.a.cmp_m8_imm8(Mem::Base(Reg::Rdx, l.env_inline_one), 0);
                    self.a.jcc(Cond::E, use_vec);
                    self.a.lea(Reg::R8, Mem::Base(Reg::Rdx, l.env_inline));
                    self.a.jmp(have_ptr);
                    self.a.bind(use_vec);
                    self.a.mov_r_imm32(Reg::R9, 0);
                    self.a.cmp_r_m64(Reg::R9, Mem::Base(Reg::Rdx, l.env_slots + l.vec_len));
                    self.a.jcc(Cond::Ae, slow);
                    self.a.mov_rm(Reg::R8, Mem::Base(Reg::Rdx, l.env_slots + l.vec_ptr));
                    self.a.bind(have_ptr);
                } else {
                    self.a.mov_r_imm32(Reg::R9, slot as u32);
                    self.a.cmp_r_m64(Reg::R9, Mem::Base(Reg::Rdx, l.env_slots + l.vec_len));
                    self.a.jcc(Cond::Ae, slow);
                    self.a.mov_rm(Reg::R8, Mem::Base(Reg::Rdx, l.env_slots + l.vec_ptr));
                    let soff = (slot as i32) * VALUE_SIZE;
                    self.a.add_r_imm32(Reg::R8, soff);
                }
                if is_length {
                    let not_str = self.a.label();
                    self.a.cmp_m8_imm8(Mem::Base(Reg::R8, VAL_OFF_TAG), TAG_STRING);
                    self.a.jcc(Cond::Ne, not_str);
                    self.a.mov_rm(Reg::Rax, Mem::Base(Reg::R8, VAL_OFF_NUM));
                    self.a.mov_rm(Reg::R9, Mem::Base(Reg::Rax, l.str_rc_len_off));
                    self.a.cvtsi2sd64(Xmm::Xmm1, Reg::R9);
                    let tag_l = self.const_tag_num();
                    self.a.movsd_x_label(Xmm::Xmm0, tag_l);
                    self.a.punpcklqdq(Xmm::Xmm0, Xmm::Xmm1);
                    self.a.jmp(hit);
                    self.a.bind(not_str);
                }
                self.a.cmp_m8_imm8(Mem::Base(Reg::R8, VAL_OFF_TAG), TAG_OBJECT);
                self.a.jcc(Cond::Ne, slow);
                self.a.mov32_rm(Reg::Rax, Mem::Base(Reg::R8, VAL_OFF_OBJ));
                self.emit_inline_prop_read_v2(ic, hit, slow);

                self.a.bind(hit);
                self.emit_val_push_addr(Reg::Rcx);
                self.a.movdqu_mx(Mem::Base(Reg::Rcx, 0), Xmm::Xmm0);
                self.a.inc_r(R_VLEN);
                self.a.jmp(done);

                self.a.bind(slow);
                if let Some(var) = checked_var {
                    let packed = ((slot as u64) << 16) | ((var as u64) << 32);
                    self.emit_call_helper4(
                        jit_get_local_checked_prop as *const () as usize,
                        pc as u64,
                        packed,
                        ic as u64,
                    );
                } else {
                    let packed = (slot as u64) << 16;
                    self.emit_call_helper4(
                        jit_get_local_prop as *const () as usize,
                        pc as u64,
                        packed,
                        ic as u64,
                    );
                }
                self.a.bind(done);
            }
            Op::GetLocalProp { hops, slot, name: ic } => {
                let packed = (hops as u64) | ((slot as u64) << 16);
                self.emit_call_helper4(
                    jit_get_local_prop as *const () as usize,
                    pc as u64,
                    packed,
                    ic as u64,
                );
            }
            Op::GetLocalCheckedProp { hops, slot, aux } => {
                if (aux as usize + 1) >= self.proto.aux.len() {
                    self.emit_bailout(pc);
                    return;
                }
                let var = self.proto.aux[aux as usize];
                let ic = self.proto.aux[aux as usize + 1];
                let packed = (hops as u64) | ((slot as u64) << 16) | ((var as u64) << 32);
                self.emit_call_helper4(
                    jit_get_local_checked_prop as *const () as usize,
                    pc as u64,
                    packed,
                    ic as u64,
                );
            }
            Op::PushEnv(n) => {
                self.emit_call_void2(jit_push_env as *const () as usize, n as u64);
            }
            Op::PopEnv => {
                self.emit_call_void1(jit_pop_env as *const () as usize);
            }
            Op::LoadArg(i) => {
                self.emit_call_void2(jit_load_arg as *const () as usize, i as u64);
            }
            Op::LoadCallee => {
                self.emit_call_void1(jit_load_callee as *const () as usize);
            }
            Op::NewObjectCap(n) => {
                self.emit_call_void2(jit_new_object_cap as *const () as usize, n as u64);
            }
            Op::ToPropKey => {
                self.emit_call_helper2(jit_to_prop_key as *const () as usize, pc as u64);
            }
            Op::RequireObjCoercibleAt(depth) => {
                let bail = self.bailout_label(pc);
                let needed = (depth as i32) + 1;
                self.a.mov_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.add_r_imm32(Reg::Rax, needed);
                self.a.cmp_rr(R_VLEN, Reg::Rax);
                self.a.jcc(Cond::B, bail);
                self.emit_val_slot_addr(Reg::Rcx, needed);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_UNDEFINED);
                self.a.jcc(Cond::E, bail);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_NULL);
                self.a.jcc(Cond::E, bail);
            }
            Op::IterValue => {
                self.emit_call_helper2(jit_iter_value as *const () as usize, pc as u64);
            }
            Op::RestArgs(i) => {
                self.emit_call_void2(jit_rest_args as *const () as usize, i as u64);
            }
            Op::ArraySpread => {
                self.emit_call_helper2(jit_array_spread as *const () as usize, pc as u64);
            }
            Op::CallSpread => {
                self.emit_call_helper2(jit_call_spread as *const () as usize, pc as u64);
            }
            Op::JumpIfNullish(t) => {
                if (t as usize) > self.proto.ops.len() {
                    self.emit_bailout(pc);
                    return;
                }
                let bail = self.bailout_label(pc);
                let is_nullish = self.a.label();
                let done = self.a.label();
                self.a.cmp_r_m64(R_VLEN, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.jcc(Cond::Be, bail);
                self.emit_val_slot_addr(Reg::Rcx, 1);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_UNDEFINED);
                self.a.jcc(Cond::E, is_nullish);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_NULL);
                self.a.jcc(Cond::Ne, done);
                self.a.bind(is_nullish);
                self.a.dec_r(R_VLEN);
                self.a.jmp(self.pc_labels[t as usize]);
                self.a.bind(done);
            }
            Op::JumpIfNotNullishKeep(t) => {
                if (t as usize) > self.proto.ops.len() {
                    self.emit_bailout(pc);
                    return;
                }
                let bail = self.bailout_label(pc);
                let is_nullish = self.a.label();
                self.a.cmp_r_m64(R_VLEN, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.jcc(Cond::Be, bail);
                self.emit_val_slot_addr(Reg::Rcx, 1);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_UNDEFINED);
                self.a.jcc(Cond::E, is_nullish);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_NULL);
                self.a.jcc(Cond::Ne, self.pc_labels[t as usize]);
                self.a.bind(is_nullish);
                self.a.dec_r(R_VLEN);
            }
            Op::JumpIfNotUndef(t) => {
                if (t as usize) > self.proto.ops.len() {
                    self.emit_bailout(pc);
                    return;
                }
                let bail = self.bailout_label(pc);
                self.a.cmp_r_m64(R_VLEN, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.jcc(Cond::Be, bail);
                self.emit_val_slot_addr(Reg::Rcx, 1);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_UNDEFINED);
                self.a.jcc(Cond::Ne, self.pc_labels[t as usize]);
                self.a.dec_r(R_VLEN);
            }

            Op::JumpIfNullish2(t) => {
                if (t as usize) > self.proto.ops.len() {
                    self.emit_bailout(pc);
                    return;
                }
                let bail = self.bailout_label(pc);
                let is_nullish = self.a.label();
                let done = self.a.label();
                self.a.mov_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.add_r_imm32(Reg::Rax, 2);
                self.a.cmp_rr(R_VLEN, Reg::Rax);
                self.a.jcc(Cond::B, bail);
                self.emit_val_slot_addr(Reg::Rcx, 2);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_UNDEFINED);
                self.a.jcc(Cond::E, is_nullish);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_NULL);
                self.a.jcc(Cond::Ne, done);
                self.a.bind(is_nullish);
                // `[f, this]` where `f` is nullish: drop `this` if Rc, pop both, jump to `t`.
                self.a.lea(Reg::R8, Mem::Base(Reg::Rcx, VALUE_SIZE));
                self.emit_drop_if_rc(Reg::R8);
                self.a.sub_r_imm32(R_VLEN, 2);
                self.a.jmp(self.pc_labels[t as usize]);
                self.a.bind(done);
            }
            Op::Case(t) => {
                if (t as usize) > self.proto.ops.len() {
                    self.emit_bailout(pc);
                    return;
                }
                let target = self.pc_labels[t as usize];
                let slow = self.a.label();
                let diff_tags = self.a.label();
                let not_num = self.a.label();
                let not_bool = self.a.label();
                let cmp_u32 = self.a.label();
                let matched = self.a.label();
                let not_matched = self.a.label();
                let done = self.a.label();
                self.a.mov_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.add_r_imm32(Reg::Rax, 2);
                self.a.cmp_rr(R_VLEN, Reg::Rax);
                self.a.jcc(Cond::B, slow);
                self.emit_val_slot_addr(Reg::Rcx, 2);
                self.a.movzx_r_m8(Reg::R8, Mem::Base(Reg::Rcx, VAL_OFF_TAG));
                self.a.movzx_r_m8(Reg::R9, Mem::Base(Reg::Rcx, VALUE_SIZE + VAL_OFF_TAG));
                self.a.cmp32_rr(Reg::R8, Reg::R9);
                self.a.jcc(Cond::Ne, diff_tags);

                // Same tag: Number, Undefined/Null, Bool, Object/Symbol inline; String/BigInt -> slow.
                self.a.cmp32_r_imm32(Reg::R8, TAG_NUMBER as i32);
                self.a.jcc(Cond::Ne, not_num);
                self.a.movsd_xm(Xmm::Xmm0, Mem::Base(Reg::Rcx, VAL_OFF_NUM));
                self.a.movsd_xm(Xmm::Xmm1, Mem::Base(Reg::Rcx, VALUE_SIZE + VAL_OFF_NUM));
                self.a.ucomisd_xx(Xmm::Xmm0, Xmm::Xmm1);
                self.a.jcc(Cond::P, not_matched);
                self.a.jcc(Cond::E, matched);
                self.a.jmp(not_matched);

                self.a.bind(not_num);
                self.a.cmp32_r_imm32(Reg::R8, TAG_NULL as i32);
                self.a.jcc(Cond::Be, matched);
                self.a.cmp32_r_imm32(Reg::R8, TAG_BOOL as i32);
                self.a.jcc(Cond::Ne, not_bool);
                self.a.movzx_r_m8(Reg::Rax, Mem::Base(Reg::Rcx, VAL_OFF_BOOL));
                self.a.movzx_r_m8(Reg::Rdx, Mem::Base(Reg::Rcx, VALUE_SIZE + VAL_OFF_BOOL));
                self.a.cmp32_rr(Reg::Rax, Reg::Rdx);
                self.a.jcc(Cond::E, matched);
                self.a.jmp(not_matched);

                self.a.bind(not_bool);
                self.a.cmp32_r_imm32(Reg::R8, TAG_OBJECT as i32);
                self.a.jcc(Cond::E, cmp_u32);
                self.a.cmp32_r_imm32(Reg::R8, TAG_SYMBOL as i32);
                self.a.jcc(Cond::Ne, slow);

                self.a.bind(cmp_u32);
                self.a.mov32_rm(Reg::Rax, Mem::Base(Reg::Rcx, VAL_OFF_OBJ));
                self.a.mov32_rm(Reg::Rdx, Mem::Base(Reg::Rcx, VALUE_SIZE + VAL_OFF_OBJ));
                self.a.cmp32_rr(Reg::Rax, Reg::Rdx);
                self.a.jcc(Cond::E, matched);
                self.a.jmp(not_matched);

                // Different tags: never equal (if `test` is Rc, jump to `slow` to drop it cleanly).
                self.a.bind(diff_tags);
                self.a.cmp32_r_imm32(Reg::R9, TAG_STRING as i32);
                self.a.jcc(Cond::E, slow);
                self.a.cmp32_r_imm32(Reg::R9, TAG_BIGINT as i32);
                self.a.jcc(Cond::E, slow);

                self.a.bind(not_matched);
                self.a.dec_r(R_VLEN);
                self.a.jmp(done);

                self.a.bind(matched);
                self.a.sub_r_imm32(R_VLEN, 2);
                self.a.jmp(target);

                self.a.bind(done);
                self.cold.push(ColdStub::CallCase { label: slow, resume: done, target });
            }
            Op::Throw => {
                self.emit_call_helper2(jit_throw as *const () as usize, pc as u64);
            }
            Op::SetRet => {
                self.emit_call_void1(jit_set_ret as *const () as usize);
            }
            Op::GetRet => {
                self.emit_call_void1(jit_get_ret as *const () as usize);
            }
            Op::ReturnRet => {
                self.emit_call_void1(jit_return_ret as *const () as usize);
                self.a.mov_m32_imm32(Mem::Base(R_CTX, CTX_OFF_EXIT_KIND), EXIT_RETURN);
                self.a.jmp(self.epilogue);
            }
            Op::IfKind { k, target } => {
                if (target as usize) > self.proto.ops.len() {
                    self.emit_bailout(pc);
                    return;
                }
                let target_lbl = self.pc_labels[target as usize];
                let bail = self.bailout_label(pc);
                self.a.mov_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.add_r_imm32(Reg::Rax, 2);
                self.a.cmp_rr(R_VLEN, Reg::Rax);
                self.a.jcc(Cond::B, bail);
                self.emit_val_slot_addr(Reg::Rcx, 1);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_NUMBER);
                self.a.jcc(Cond::Ne, target_lbl);
                self.a.movsd_xm(Xmm::Xmm0, Mem::Base(Reg::Rcx, VAL_OFF_NUM));
                let kl = self.a.const_f64(k as f64);
                self.a.movsd_x_label(Xmm::Xmm1, kl);
                self.a.ucomisd_xx(Xmm::Xmm0, Xmm::Xmm1);
                self.a.jcc(Cond::P, target_lbl);
                self.a.jcc(Cond::Ne, target_lbl);
                // Matched: drop `payload` at `[rcx - VALUE_SIZE]` if Rc, then pop both.
                self.a.lea(Reg::R8, Mem::Base(Reg::Rcx, -VALUE_SIZE));
                self.emit_drop_if_rc(Reg::R8);
                self.a.sub_r_imm32(R_VLEN, 2);
            }
            Op::ForInStart => {
                self.emit_call_helper2(jit_for_in_start as *const () as usize, pc as u64);
            }
            Op::ForInNext(t) => {
                if (t as usize) <= self.proto.ops.len() {
                    let stub = self.a.label();
                    let resume = self.a.label();
                    self.cold.push(ColdStub::CallForInNext {
                        label: stub,
                        resume,
                        done_target: self.pc_labels[t as usize],
                        pc,
                    });
                    self.a.jmp(stub);
                    self.a.bind(resume);
                } else {
                    self.emit_bailout(pc);
                }
            }
            Op::Plus => {
                let slow = self.a.label();
                let done = self.a.label();
                self.a.cmp_r_m64(R_VLEN, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.jcc(Cond::Be, slow);
                self.emit_val_slot_addr(Reg::Rcx, 1);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_NUMBER);
                self.a.jcc(Cond::E, done);
                self.a.jmp(slow);
                self.a.bind(done);
                self.cold.push(ColdStub::CallHelper2 {
                    label: slow,
                    resume: done,
                    func: jit_to_number as *const () as usize,
                    arg1: pc as u64,
                });
            }
            Op::Exp => {
                self.emit_call_helper2(jit_exp as *const () as usize, pc as u64);
            }
            Op::ToStr => {
                let slow = self.a.label();
                let done = self.a.label();
                self.a.cmp_r_m64(R_VLEN, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.jcc(Cond::Be, slow);
                self.emit_val_slot_addr(Reg::Rcx, 1);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_STRING);
                self.a.jcc(Cond::E, done);
                self.a.jmp(slow);
                self.a.bind(done);
                self.cold.push(ColdStub::CallHelper2 {
                    label: slow,
                    resume: done,
                    func: jit_to_str as *const () as usize,
                    arg1: pc as u64,
                });
            }
            Op::ToNumeric => {
                let slow = self.a.label();
                let done = self.a.label();
                self.a.cmp_r_m64(R_VLEN, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.jcc(Cond::Be, slow);
                self.emit_val_slot_addr(Reg::Rcx, 1);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_NUMBER);
                self.a.jcc(Cond::E, done);
                self.a.jmp(slow);
                self.a.bind(done);
                self.cold.push(ColdStub::CallHelper2 {
                    label: slow,
                    resume: done,
                    func: jit_to_numeric as *const () as usize,
                    arg1: pc as u64,
                });
            }
            Op::RequireCoercible => {
                let slow = self.a.label();
                let done = self.a.label();
                self.a.cmp_r_m64(R_VLEN, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.jcc(Cond::Be, slow);
                self.emit_val_slot_addr(Reg::Rcx, 1);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_NULL);
                self.a.jcc(Cond::Be, slow);
                self.a.bind(done);
                self.cold.push(ColdStub::CallHelper2 {
                    label: slow,
                    resume: done,
                    func: jit_require_coercible as *const () as usize,
                    arg1: pc as u64,
                });
            }
            Op::DeleteProp(name) => {
                self.emit_call_helper3(jit_delete_prop as *const () as usize, pc as u64, name as u64);
            }
            Op::DeleteElem => {
                self.emit_call_helper2(jit_delete_elem as *const () as usize, pc as u64);
            }
            Op::DefField => {
                self.emit_call_helper2(jit_def_field as *const () as usize, pc as u64);
            }
            Op::DefFieldKey(ic) => {
                self.emit_call_helper3(jit_def_field_key as *const () as usize, pc as u64, ic as u64);
            }
            Op::ObjSpread => {
                self.emit_call_helper2(jit_obj_spread as *const () as usize, pc as u64);
            }
            Op::ObjRest => {
                self.emit_call_helper2(jit_obj_rest as *const () as usize, pc as u64);
            }
            Op::ArrayHole => {
                self.emit_call_void1(jit_array_hole as *const () as usize);
            }
            Op::RegExp(idx) => {
                self.try_emit_regexp_lit_fused(pc, idx);
                self.emit_call_helper3(jit_regexp as *const () as usize, pc as u64, idx as u64);
            }
            Op::TemplateObject(idx) => {
                self.emit_call_void2(jit_template_object as *const () as usize, idx as u64);
            }
            Op::GetPrivate => {
                self.emit_call_helper2(jit_get_private as *const () as usize, pc as u64);
            }
            Op::SetPrivate => {
                self.emit_call_helper2(jit_set_private as *const () as usize, pc as u64);
            }
            Op::PrivateIn => {
                self.emit_call_helper2(jit_private_in as *const () as usize, pc as u64);
            }
            Op::LoadNewTarget => {
                self.emit_call_void1(jit_load_new_target as *const () as usize);
            }
            Op::NewSpread => {
                self.emit_call_helper2(jit_new_spread as *const () as usize, pc as u64);
            }

            Op::Return => {
                self.a.mov_m32_imm32(Mem::Base(R_CTX, CTX_OFF_EXIT_KIND), EXIT_RETURN);
                self.a.jmp(self.epilogue);
            }

            _ => {
                self.emit_bailout(pc);
            }
        }
    }

    /// Fuses `GetReg(s); Const(prefix); ArithTR { b }; <GetReg(b)>; Add; Add; SetReg(s)`
    /// into a single zero-stack, zero-refcount in-place append call.
    fn try_emit_str_append_reg_prefix_num(&mut self, pc: usize, slot: u16) {
        if pc + 7 >= self.pc_labels.len()
            || pc + 7 > self.proto.ops.len()
            || self.is_jump_target[pc + 1]
            || self.is_jump_target[pc + 2]
            || self.is_jump_target[pc + 3]
            || self.is_jump_target[pc + 4]
            || self.is_jump_target[pc + 5]
            || self.is_jump_target[pc + 6]
        {
            return;
        }
        let (
            Some(&Op::Const(ci)),
            Some(&Op::ArithTR { b }),
            Some(&Op::Add),
            Some(&Op::Add),
            Some(Op::SetReg(d) | Op::SetRegChecked { slot: d, .. }),
        ) = (
            self.proto.ops.get(pc + 1),
            self.proto.ops.get(pc + 2),
            self.proto.ops.get(pc + 4),
            self.proto.ops.get(pc + 5),
            self.proto.ops.get(pc + 6),
        )
        else {
            return;
        };
        if *d != slot
            || (b as u32) >= self.proto.nregs
            || !matches!(self.proto.consts.get(ci as usize), Some(Value::String(_)))
        {
            return;
        }
        let fallback = self.a.label();
        let s_off = (slot as i32) * VALUE_SIZE;
        let b_off = (b as i32) * VALUE_SIZE;
        self.a.cmp_m8_imm8(Mem::Base(R_REGS, s_off + VAL_OFF_TAG), TAG_STRING);
        self.a.jcc(Cond::Ne, fallback);
        self.a.cmp_m8_imm8(Mem::Base(R_REGS, b_off + VAL_OFF_TAG), TAG_NUMBER);
        self.a.jcc(Cond::Ne, fallback);
        self.a.mov_rr(C_ARG_REGS[0], R_CTX);
        self.a.mov_r_imm64(C_ARG_REGS[1], slot as u64);
        self.a.mov_r_imm64(C_ARG_REGS[2], ci as u64);
        self.a.mov_r_imm64(C_ARG_REGS[3], b as u64);
        self.a.mov_r_imm64(Reg::Rax, jit_str_append_reg_prefix_num as *const () as usize as u64);
        self.a.call_r(Reg::Rax);
        self.a.test32_rr(Reg::Rax, Reg::Rax);
        self.a.jcc(Cond::E, self.pc_labels[pc + 7]);
        self.a.bind(fallback);
    }

    /// Escape-free literal RegExp fusion for `/lit/.flags` and `/lit/.test(reg)`.
    fn try_emit_regexp_lit_fused(&mut self, pc: usize, idx: u32) {
        // Pattern 1: `/lit/.flags` -> `RegExp(idx); GetProp(ic[flags])`
        if pc + 2 < self.pc_labels.len()
            && pc + 2 <= self.proto.ops.len()
            && !self.is_jump_target[pc + 1]
        {
            if let Some(&Op::GetProp(ic)) = self.proto.ops.get(pc + 1) {
                if self.proto.ics.get(ic as usize).is_some_and(|e| e.name == atoms::FLAGS) {
                    // Pattern 1b: `/lit/.flags.length` -> zero-alloc length push.
                    if pc + 3 < self.pc_labels.len()
                        && pc + 3 <= self.proto.ops.len()
                        && !self.is_jump_target[pc + 2]
                    {
                        if let Some(&Op::GetProp(len_ic)) = self.proto.ops.get(pc + 2) {
                            if self.proto.ics.get(len_ic as usize).is_some_and(|e| e.name == atoms::LENGTH) {
                                self.ensure_stack(1);
                                self.a.mov_mr(Mem::Base(R_CTX, CTX_OFF_VAL_LEN), R_VLEN);
                                self.a.mov_rr(C_ARG_REGS[0], R_CTX);
                                self.a.mov_r_imm64(C_ARG_REGS[1], idx as u64);
                                self.a.mov_r_imm64(Reg::Rax, jit_regexp_lit_flags_len as *const () as usize as u64);
                                self.a.call_r(Reg::Rax);
                                self.emit_reload_ptrs();
                                self.a.test32_rr(Reg::Rax, Reg::Rax);
                                self.a.jcc(Cond::E, self.pc_labels[pc + 3]);
                                return;
                            }
                        }
                    }
                    self.ensure_stack(1);
                    self.a.mov_mr(Mem::Base(R_CTX, CTX_OFF_VAL_LEN), R_VLEN);
                    self.a.mov_rr(C_ARG_REGS[0], R_CTX);
                    self.a.mov_r_imm64(C_ARG_REGS[1], idx as u64);
                    self.a.mov_r_imm64(Reg::Rax, jit_regexp_lit_flags as *const () as usize as u64);
                    self.a.call_r(Reg::Rax);
                    self.emit_reload_ptrs();
                    self.a.test32_rr(Reg::Rax, Reg::Rax);
                    self.a.jcc(Cond::E, self.pc_labels[pc + 2]);
                    return;
                }
            }
        }
        // Pattern 2: `/lit/.test(s_reg)` -> `RegExp(idx); GetMethod(ic[test]); GetReg(s); Call(1)`
        if pc + 4 < self.pc_labels.len()
            && pc + 4 <= self.proto.ops.len()
            && !self.is_jump_target[pc + 1]
            && !self.is_jump_target[pc + 2]
            && !self.is_jump_target[pc + 3]
        {
            if let (
                Some(&Op::GetMethod(ic)),
                Some(&(Op::GetReg(s_slot) | Op::GetRegChecked { slot: s_slot, .. })),
                Some(&Op::Call(1)),
            ) = (
                self.proto.ops.get(pc + 1),
                self.proto.ops.get(pc + 2),
                self.proto.ops.get(pc + 3),
            ) {
                if (s_slot as u32) < self.proto.nregs
                    && self.proto.ics.get(ic as usize).is_some_and(|e| e.name == atoms::TEST)
                {
                    let fallback = self.a.label();
                    let s_off = (s_slot as i32) * VALUE_SIZE;
                    self.a.cmp_m8_imm8(Mem::Base(R_REGS, s_off + VAL_OFF_TAG), TAG_STRING);
                    self.a.jcc(Cond::Ne, fallback);
                    self.ensure_stack(1);
                    self.a.mov_mr(Mem::Base(R_CTX, CTX_OFF_VAL_LEN), R_VLEN);
                    self.a.mov_rr(C_ARG_REGS[0], R_CTX);
                    self.a.mov_r_imm64(C_ARG_REGS[1], pc as u64);
                    self.a.mov_r_imm64(C_ARG_REGS[2], idx as u64);
                    self.a.mov_r_imm64(C_ARG_REGS[3], s_slot as u64);
                    self.a.mov_r_imm64(Reg::Rax, jit_regexp_lit_test as *const () as usize as u64);
                    self.a.call_r(Reg::Rax);
                    self.emit_reload_ptrs();
                    self.a.test32_rr(Reg::Rax, Reg::Rax);
                    self.a.jcc(Cond::E, self.pc_labels[pc + 4]);
                    self.a.cmp32_r_imm32(Reg::Rax, 1);
                    self.a.jcc(Cond::E, self.epilogue);
                    self.a.bind(fallback);
                }
            }
        }
    }

    /// Escape-free literal RegExp fusion for `s.match(/lit/g)` and `s.replace(/lit/, const_str | fn)`.
    fn try_emit_str_regexp_method_fused(&mut self, pc: usize, ic: u32) {
        let Some(ic_name) = self.proto.ics.get(ic as usize).map(|e| e.name) else {
            return;
        };
        if ic_name == atoms::MATCH
            && pc + 3 < self.pc_labels.len()
            && pc + 3 <= self.proto.ops.len()
            && !self.is_jump_target[pc + 1]
            && !self.is_jump_target[pc + 2]
        {
            if let (Some(&Op::RegExp(idx)), Some(&Op::Call(1))) =
                (self.proto.ops.get(pc + 1), self.proto.ops.get(pc + 2))
            {
                let is_len_ic = |ic_idx: u32| -> bool {
                    self.proto.ics.get(ic_idx as usize).is_some_and(|e| e.name == atoms::LENGTH)
                };
                // Pattern 1: `var m = s.match(/c/g); if (m) n += m.length;` where `m` never escapes.
                let fused_count_add: Option<(u16, usize)> = (|| {
                    let &Op::SetReg(m_reg) = self.proto.ops.get(pc + 3)? else { return None };
                    let &Op::GetReg(m_reg2) = self.proto.ops.get(pc + 4)? else { return None };
                    if m_reg != m_reg2 {
                        return None;
                    }
                    let &Op::JumpIfFalse(end_u32) = self.proto.ops.get(pc + 5)? else { return None };
                    let end_pc = end_u32 as usize;
                    let &Op::GetReg(n_reg) = self.proto.ops.get(pc + 6)? else { return None };
                    if n_reg == m_reg || (n_reg as u32) >= self.proto.nregs {
                        return None;
                    }
                    let body_end = match (self.proto.ops.get(pc + 7), self.proto.ops.get(pc + 8), self.proto.ops.get(pc + 9), self.proto.ops.get(pc + 10)) {
                        (Some(&Op::GetRegProp { slot, name }), Some(&Op::Add), Some(&Op::SetReg(n2)), _)
                            if slot == m_reg && is_len_ic(name) && n2 == n_reg =>
                        {
                            pc + 10
                        }
                        (Some(&Op::GetReg(m3)), Some(&Op::GetProp(name)), Some(&Op::Add), Some(&Op::SetReg(n2)))
                            if m3 == m_reg && is_len_ic(name) && n2 == n_reg =>
                        {
                            pc + 11
                        }
                        _ => return None,
                    };
                    if end_pc != body_end || end_pc >= self.pc_labels.len() {
                        return None;
                    }
                    for j in (pc + 3)..end_pc {
                        if self.is_jump_target[j] {
                            return None;
                        }
                    }
                    // Verify `m_reg` is never read anywhere outside `(pc + 3)..end_pc`.
                    let op_uses_reg = |op: &Op, r: u16| -> bool {
                        match *op {
                            Op::GetReg(s)
                            | Op::GetRegChecked { slot: s, .. }
                            | Op::GetRegProp { slot: s, .. }
                            | Op::IncReg { slot: s, .. }
                            | Op::DecReg { slot: s, .. } => s == r,
                            Op::GetRegCheckedProp { .. } => true,
                            Op::ArithRR { a, b } | Op::CmpRR { a, b } => a == r || b == r,
                            Op::ArithRI { a, .. }
                            | Op::ArithRK { a, .. }
                            | Op::CmpRI { a, .. }
                            | Op::CmpRK { a, .. } => a == r,
                            Op::ArithTR { b } | Op::CmpTR { b } => b == r,
                            _ => false,
                        }
                    };
                    for (opc, op) in self.proto.ops.iter().enumerate() {
                        if (pc + 3..end_pc).contains(&opc) {
                            continue;
                        }
                        if op_uses_reg(op, m_reg) {
                            return None;
                        }
                    }
                    Some((n_reg, end_pc))
                })();
                // Pattern 2: direct `s.match(/c/g).length`.
                let fused_len = fused_count_add.is_none()
                    && pc + 4 < self.pc_labels.len()
                    && pc + 4 <= self.proto.ops.len()
                    && !self.is_jump_target[pc + 3]
                    && matches!(self.proto.ops.get(pc + 3), Some(&Op::GetProp(len_ic)) if is_len_ic(len_ic));

                let fallback = self.a.label();
                self.a.cmp_r_m64(R_VLEN, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                self.a.jcc(Cond::Be, fallback);
                self.emit_val_slot_addr(Reg::Rcx, 1);
                self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_STRING);
                self.a.jcc(Cond::Ne, fallback);
                self.a.mov_mr(Mem::Base(R_CTX, CTX_OFF_VAL_LEN), R_VLEN);
                if let Some((n_reg, end_pc)) = fused_count_add {
                    let try_normal = self.a.label();
                    self.a.mov_rr(C_ARG_REGS[0], R_CTX);
                    self.a.mov_r_imm64(C_ARG_REGS[1], idx as u64);
                    self.a.mov_r_imm64(C_ARG_REGS[2], n_reg as u64);
                    self.a.mov_r_imm64(Reg::Rax, jit_str_match_regexp_lit_count_add as *const () as usize as u64);
                    self.a.call_r(Reg::Rax);
                    self.emit_reload_ptrs();
                    self.a.test32_rr(Reg::Rax, Reg::Rax);
                    self.a.jcc(Cond::E, self.pc_labels[end_pc]);
                    self.a.bind(try_normal);
                } else if fused_len {
                    self.a.mov_rr(C_ARG_REGS[0], R_CTX);
                    self.a.mov_r_imm64(C_ARG_REGS[1], idx as u64);
                    self.a.mov_r_imm64(Reg::Rax, jit_str_match_regexp_lit_len as *const () as usize as u64);
                    self.a.call_r(Reg::Rax);
                    self.emit_reload_ptrs();
                    self.a.test32_rr(Reg::Rax, Reg::Rax);
                    self.a.jcc(Cond::E, self.pc_labels[pc + 4]);
                }
                self.a.mov_rr(C_ARG_REGS[0], R_CTX);
                self.a.mov_r_imm64(C_ARG_REGS[1], pc as u64);
                self.a.mov_r_imm64(C_ARG_REGS[2], idx as u64);
                self.a.mov_r_imm64(Reg::Rax, jit_str_match_regexp_lit as *const () as usize as u64);
                self.a.call_r(Reg::Rax);
                self.emit_reload_ptrs();
                self.a.test32_rr(Reg::Rax, Reg::Rax);
                self.a.jcc(Cond::E, self.pc_labels[pc + 3]);
                self.a.cmp32_r_imm32(Reg::Rax, 1);
                self.a.jcc(Cond::E, self.epilogue);
                self.a.bind(fallback);
                return;
            }
        }
        if ic_name == atoms::REPLACE
            && pc + 4 < self.pc_labels.len()
            && pc + 4 <= self.proto.ops.len()
            && !self.is_jump_target[pc + 1]
            && !self.is_jump_target[pc + 2]
            && !self.is_jump_target[pc + 3]
        {
            let (Some(&Op::RegExp(idx)), Some(&Op::Call(2))) =
                (self.proto.ops.get(pc + 1), self.proto.ops.get(pc + 3))
            else {
                return;
            };
            match self.proto.ops.get(pc + 2) {
                Some(&Op::Const(rep_ci))
                    if matches!(self.proto.consts.get(rep_ci as usize), Some(Value::String(_))) =>
                {
                    let fuse_len = pc + 5 < self.pc_labels.len()
                        && pc + 5 <= self.proto.ops.len()
                        && !self.is_jump_target[pc + 4]
                        && matches!(
                            self.proto.ops.get(pc + 4),
                            Some(&Op::GetProp(len_ic))
                                if self.proto.ics.get(len_ic as usize).is_some_and(|e| e.name == atoms::LENGTH)
                        );
                    let fallback = self.a.label();
                    self.a.cmp_r_m64(R_VLEN, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                    self.a.jcc(Cond::Be, fallback);
                    self.emit_val_slot_addr(Reg::Rcx, 1);
                    self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_STRING);
                    self.a.jcc(Cond::Ne, fallback);
                    self.a.mov_mr(Mem::Base(R_CTX, CTX_OFF_VAL_LEN), R_VLEN);
                    self.a.mov_rr(C_ARG_REGS[0], R_CTX);
                    self.a.mov_r_imm64(C_ARG_REGS[1], pc as u64);
                    self.a.mov_r_imm64(C_ARG_REGS[2], idx as u64);
                    self.a.mov_r_imm64(C_ARG_REGS[3], rep_ci as u64);
                    let fptr = if fuse_len {
                        jit_str_replace_regexp_lit_str_len as *const () as usize as u64
                    } else {
                        jit_str_replace_regexp_lit_str as *const () as usize as u64
                    };
                    self.a.mov_r_imm64(Reg::Rax, fptr);
                    self.a.call_r(Reg::Rax);
                    self.emit_reload_ptrs();
                    self.a.test32_rr(Reg::Rax, Reg::Rax);
                    self.a.jcc(Cond::E, self.pc_labels[if fuse_len { pc + 5 } else { pc + 4 }]);
                    self.a.cmp32_r_imm32(Reg::Rax, 1);
                    self.a.jcc(Cond::E, self.epilogue);
                    self.a.bind(fallback);
                }
                Some(&Op::Closure(fn_idx)) => {
                    let fallback = self.a.label();
                    self.a.cmp_r_m64(R_VLEN, Mem::Base(R_CTX, CTX_OFF_STACK_BASE));
                    self.a.jcc(Cond::Be, fallback);
                    self.emit_val_slot_addr(Reg::Rcx, 1);
                    self.a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_STRING);
                    self.a.jcc(Cond::Ne, fallback);
                    self.a.mov_mr(Mem::Base(R_CTX, CTX_OFF_VAL_LEN), R_VLEN);
                    self.a.mov_rr(C_ARG_REGS[0], R_CTX);
                    self.a.mov_r_imm64(C_ARG_REGS[1], pc as u64);
                    self.a.mov_r_imm64(C_ARG_REGS[2], idx as u64);
                    self.a.mov_r_imm64(C_ARG_REGS[3], fn_idx as u64);
                    self.a.mov_r_imm64(Reg::Rax, jit_str_replace_regexp_lit_fn as *const () as usize as u64);
                    self.a.call_r(Reg::Rax);
                    self.emit_reload_ptrs();
                    self.a.test32_rr(Reg::Rax, Reg::Rax);
                    self.a.jcc(Cond::E, self.pc_labels[pc + 4]);
                    self.a.cmp32_r_imm32(Reg::Rax, 1);
                    self.a.jcc(Cond::E, self.epilogue);
                    self.a.bind(fallback);
                }
                _ => {}
            }
        }
    }

    fn emit_reload_ptrs(&mut self) {
        self.a.mov_rm(R_REGS, Mem::Base(R_CTX, CTX_OFF_REGS_PTR));
        self.a.mov_rm(R_VPTR, Mem::Base(R_CTX, CTX_OFF_VAL_PTR));
        self.a.mov_rm(R_VLEN, Mem::Base(R_CTX, CTX_OFF_VAL_LEN));
        self.a.mov_rm(R_VCAP, Mem::Base(R_CTX, CTX_OFF_VAL_CAP));
    }

    fn emit_cold_stubs(&mut self) {
        let stubs = std::mem::take(&mut self.cold);
        for stub in stubs {
            match stub {
                ColdStub::Bailout { label, pc } => {
                    self.a.bind(label);
                    self.a.mov_m32_imm32(Mem::Base(R_CTX, CTX_OFF_EXIT_KIND), EXIT_BAILOUT);
                    self.a.mov_r_imm64(Reg::Rax, pc as u64);
                    self.a.mov_mr(Mem::Base(R_CTX, CTX_OFF_EXIT_PC), Reg::Rax);
                    self.a.jmp(self.epilogue);
                }
                ColdStub::GrowStack { label, resume, needed } => {
                    self.a.bind(label);
                    self.a.mov_mr(Mem::Base(R_CTX, CTX_OFF_VAL_LEN), R_VLEN);
                    self.a.mov_rr(C_ARG_REGS[0], R_CTX);
                    self.a.mov_r_imm64(C_ARG_REGS[1], needed as u64);
                    self.a.mov_r_imm64(Reg::Rax, jit_grow_val_stack as *const () as usize as u64);
                    self.a.call_r(Reg::Rax);
                    self.emit_reload_ptrs();
                    self.a.jmp(resume);
                }
                ColdStub::PushClone { label, resume } => {
                    self.a.bind(label);
                    self.a.mov_mr(Mem::Base(R_CTX, CTX_OFF_VAL_LEN), R_VLEN);
                    self.a.mov_rr(C_ARG_REGS[1], Reg::Rax);
                    self.a.mov_rr(C_ARG_REGS[0], R_CTX);
                    self.a.mov_r_imm64(Reg::Rax, jit_push_clone as *const () as usize as u64);
                    self.a.call_r(Reg::Rax);
                    self.emit_reload_ptrs();
                    self.a.jmp(resume);
                }
                ColdStub::DropSlot { label, resume } => {
                    self.a.bind(label);
                    self.a.mov_rr(C_ARG_REGS[0], Reg::Rax);
                    self.a.mov_r_imm64(Reg::Rax, jit_drop_slot as *const () as usize as u64);
                    self.a.call_r(Reg::Rax);
                    self.a.jmp(resume);
                }
                ColdStub::Safepoint { label, target, pc } => {
                    self.a.bind(label);
                    self.a.mov_mr(Mem::Base(R_CTX, CTX_OFF_VAL_LEN), R_VLEN);
                    self.a.mov_rr(C_ARG_REGS[0], R_CTX);
                    self.a.mov_r_imm64(C_ARG_REGS[1], pc as u64);
                    self.a.mov_r_imm64(Reg::Rax, jit_safepoint as *const () as usize as u64);
                    self.a.call_r(Reg::Rax);
                    self.emit_reload_ptrs();
                    self.a.test32_rr(Reg::Rax, Reg::Rax);
                    self.a.jcc(Cond::Ne, self.epilogue);
                    self.a.jmp(target);
                }
                ColdStub::ThrowTdz { label, pc, name } => {
                    self.a.bind(label);
                    self.a.mov_mr(Mem::Base(R_CTX, CTX_OFF_VAL_LEN), R_VLEN);
                    self.a.mov_rr(C_ARG_REGS[0], R_CTX);
                    self.a.mov_r_imm64(C_ARG_REGS[1], pc as u64);
                    self.a.mov_r_imm32(C_ARG_REGS[2], name);
                    self.a.mov_r_imm64(Reg::Rax, jit_throw_tdz as *const () as usize as u64);
                    self.a.call_r(Reg::Rax);
                    self.emit_reload_ptrs();
                    self.a.jmp(self.epilogue);
                }
                ColdStub::ToInt32 { label, resume, src, dst } => {
                    self.a.bind(label);
                    self.a.push(Reg::R8);
                    self.a.push(Reg::R9);
                    self.a.sub_r_imm32(Reg::Rsp, 32);
                    if src != Xmm::Xmm0 {
                        self.a.movsd_xx(Xmm::Xmm0, src);
                    }
                    self.a.mov_r_imm64(Reg::Rax, jit_to_int32 as *const () as usize as u64);
                    self.a.call_r(Reg::Rax);
                    self.a.add_r_imm32(Reg::Rsp, 32);
                    self.a.pop(Reg::R9);
                    self.a.pop(Reg::R8);
                    if dst != Reg::Rax {
                        self.a.mov32_rr(dst, Reg::Rax);
                    }
                    self.a.jmp(resume);
                }
                ColdStub::ToUint32 { label, resume, src, dst } => {
                    self.a.bind(label);
                    self.a.push(Reg::R8);
                    self.a.push(Reg::R9);
                    self.a.sub_r_imm32(Reg::Rsp, 32);
                    if src != Xmm::Xmm0 {
                        self.a.movsd_xx(Xmm::Xmm0, src);
                    }
                    self.a.mov_r_imm64(Reg::Rax, jit_to_uint32 as *const () as usize as u64);
                    self.a.call_r(Reg::Rax);
                    self.a.add_r_imm32(Reg::Rsp, 32);
                    self.a.pop(Reg::R9);
                    self.a.pop(Reg::R8);
                    if dst != Reg::Rax {
                        self.a.mov32_rr(dst, Reg::Rax);
                    }
                    self.a.jmp(resume);
                }
                ColdStub::CallHelper2 { label, resume, func, arg1 } => {
                    self.a.bind(label);
                    self.a.mov_mr(Mem::Base(R_CTX, CTX_OFF_VAL_LEN), R_VLEN);
                    self.a.mov_rr(C_ARG_REGS[0], R_CTX);
                    self.a.mov_r_imm64(C_ARG_REGS[1], arg1);
                    self.a.mov_r_imm64(Reg::Rax, func as u64);
                    self.a.call_r(Reg::Rax);
                    self.emit_reload_ptrs();
                    self.a.test32_rr(Reg::Rax, Reg::Rax);
                    self.a.jcc(Cond::Ne, self.epilogue);
                    self.a.jmp(resume);
                }
                ColdStub::CallHelper3 { label, resume, func, arg1, arg2 } => {
                    self.a.bind(label);
                    self.a.mov_mr(Mem::Base(R_CTX, CTX_OFF_VAL_LEN), R_VLEN);
                    self.a.mov_rr(C_ARG_REGS[0], R_CTX);
                    self.a.mov_r_imm64(C_ARG_REGS[1], arg1);
                    self.a.mov_r_imm64(C_ARG_REGS[2], arg2);
                    self.a.mov_r_imm64(Reg::Rax, func as u64);
                    self.a.call_r(Reg::Rax);
                    self.emit_reload_ptrs();
                    self.a.test32_rr(Reg::Rax, Reg::Rax);
                    self.a.jcc(Cond::Ne, self.epilogue);
                    self.a.jmp(resume);
                }
                ColdStub::CallHelper4 { label, resume, func, arg1, arg2, arg3 } => {
                    self.a.bind(label);
                    self.a.mov_mr(Mem::Base(R_CTX, CTX_OFF_VAL_LEN), R_VLEN);
                    self.a.mov_rr(C_ARG_REGS[0], R_CTX);
                    self.a.mov_r_imm64(C_ARG_REGS[1], arg1);
                    self.a.mov_r_imm64(C_ARG_REGS[2], arg2);
                    self.a.mov_r_imm64(C_ARG_REGS[3], arg3);
                    self.a.mov_r_imm64(Reg::Rax, func as u64);
                    self.a.call_r(Reg::Rax);
                    self.emit_reload_ptrs();
                    self.a.test32_rr(Reg::Rax, Reg::Rax);
                    self.a.jcc(Cond::Ne, self.epilogue);
                    self.a.jmp(resume);
                }
                ColdStub::CallIterNext { label, resume, done_target, pc, matchall_sum } => {
                    self.a.bind(label);
                    self.a.mov_mr(Mem::Base(R_CTX, CTX_OFF_VAL_LEN), R_VLEN);
                    if let Some((acc_reg, cap_idx)) = matchall_sum {
                        let normal_next = self.a.label();
                        let packed = (acc_reg as u64) | ((cap_idx as u64) << 16);
                        self.a.mov_rr(C_ARG_REGS[0], R_CTX);
                        self.a.mov_r_imm64(C_ARG_REGS[1], pc as u64);
                        self.a.mov_r_imm64(C_ARG_REGS[2], packed);
                        self.a.mov_r_imm64(Reg::Rax, jit_matchall_sum_cap_len as *const () as usize as u64);
                        self.a.call_r(Reg::Rax);
                        self.a.test32_rr(Reg::Rax, Reg::Rax);
                        self.a.jcc(Cond::E, normal_next);
                        self.emit_reload_ptrs();
                        self.a.cmp32_r_imm32(Reg::Rax, 2);
                        self.a.jcc(Cond::E, done_target);
                        self.a.jmp(self.epilogue);
                        self.a.bind(normal_next);
                    }
                    self.a.mov_rr(C_ARG_REGS[0], R_CTX);
                    self.a.mov_r_imm64(C_ARG_REGS[1], pc as u64);
                    self.a.mov_r_imm64(Reg::Rax, jit_iter_next as *const () as usize as u64);
                    self.a.call_r(Reg::Rax);
                    self.emit_reload_ptrs();
                    self.a.test32_rr(Reg::Rax, Reg::Rax);
                    self.a.jcc(Cond::E, resume);
                    self.a.cmp32_r_imm32(Reg::Rax, 2);
                    self.a.jcc(Cond::E, done_target);
                    self.a.jmp(self.epilogue);
                }
                ColdStub::CallForInNext { label, resume, done_target, pc } => {
                    self.a.bind(label);
                    self.a.mov_mr(Mem::Base(R_CTX, CTX_OFF_VAL_LEN), R_VLEN);
                    self.a.mov_rr(C_ARG_REGS[0], R_CTX);
                    self.a.mov_r_imm64(C_ARG_REGS[1], pc as u64);
                    self.a.mov_r_imm64(Reg::Rax, jit_for_in_next as *const () as usize as u64);
                    self.a.call_r(Reg::Rax);
                    self.emit_reload_ptrs();
                    self.a.test32_rr(Reg::Rax, Reg::Rax);
                    self.a.jcc(Cond::E, resume);
                    self.a.cmp32_r_imm32(Reg::Rax, 2);
                    self.a.jcc(Cond::E, done_target);
                    self.a.jmp(self.epilogue);
                }
                ColdStub::CallCase { label, resume, target } => {
                    self.a.bind(label);
                    self.a.mov_mr(Mem::Base(R_CTX, CTX_OFF_VAL_LEN), R_VLEN);
                    self.a.mov_rr(C_ARG_REGS[0], R_CTX);
                    self.a.mov_r_imm64(Reg::Rax, jit_case as *const () as usize as u64);
                    self.a.call_r(Reg::Rax);
                    self.emit_reload_ptrs();
                    self.a.test32_rr(Reg::Rax, Reg::Rax);
                    self.a.jcc(Cond::Ne, target);
                    self.a.jmp(resume);
                }
                ColdStub::CallVoid1 { label, resume, func } => {
                    self.a.bind(label);
                    self.a.mov_mr(Mem::Base(R_CTX, CTX_OFF_VAL_LEN), R_VLEN);
                    self.a.mov_rr(C_ARG_REGS[0], R_CTX);
                    self.a.mov_r_imm64(Reg::Rax, func as u64);
                    self.a.call_r(Reg::Rax);
                    self.emit_reload_ptrs();
                    self.a.jmp(resume);
                }
                ColdStub::CallVoid2 { label, resume, func, arg1 } => {
                    self.a.bind(label);
                    self.a.mov_mr(Mem::Base(R_CTX, CTX_OFF_VAL_LEN), R_VLEN);
                    self.a.mov_rr(C_ARG_REGS[0], R_CTX);
                    self.a.mov_r_imm64(C_ARG_REGS[1], arg1);
                    self.a.mov_r_imm64(Reg::Rax, func as u64);
                    self.a.call_r(Reg::Rax);
                    self.emit_reload_ptrs();
                    self.a.jmp(resume);
                }
            }
        }
    }

    /// Detects a simple non-escaping `for (const m of iter) { acc += m[k].length; }` loop
    /// rooted at `Op::IterNext` at `pc`, returning `Some((acc_reg, cap_idx))`.
    fn detect_matchall_sum_cap_len(&self, pc: usize) -> Option<(u16, u16)> {
        let ops = &self.proto.ops;
        let mut p = pc + 1;
        // Skip block-scope `ClearRegs` / `Nop` emitted by `for (const m of ...)` before binding `m`.
        while matches!(ops.get(p), Some(Op::ClearRegs { .. } | Op::Nop)) {
            p += 1;
        }
        let has_dup_m = matches!(ops.get(p), Some(Op::Dup));
        if has_dup_m {
            p += 1;
        }
        let m_reg = match *ops.get(p)? {
            Op::SetReg(r) | Op::SetRegChecked { slot: r, .. } => r,
            _ => return None,
        };
        p += 1;
        if has_dup_m {
            if !matches!(ops.get(p), Some(Op::Pop)) {
                return None;
            }
            p += 1;
        }
        while matches!(ops.get(p), Some(Op::Nop)) {
            p += 1;
        }
        let acc_reg = match *ops.get(p)? {
            Op::GetReg(r) | Op::GetRegChecked { slot: r, .. } if r != m_reg => r,
            _ => return None,
        };
        if (acc_reg as u32) >= self.proto.nregs || (m_reg as u32) >= self.proto.nregs {
            return None;
        }
        p += 1;
        match *ops.get(p)? {
            Op::GetReg(r) | Op::GetRegChecked { slot: r, .. } if r == m_reg => {}
            _ => return None,
        }
        p += 1;
        let cap_idx = match *ops.get(p)? {
            Op::Int(k) if (0..16).contains(&k) => k as u16,
            Op::Const(ci) => match self.proto.consts.get(ci as usize) {
                Some(Value::Number(f)) if *f >= 0.0 && *f < 16.0 && f.fract() == 0.0 => *f as u16,
                _ => return None,
            },
            _ => return None,
        };
        p += 1;
        if !matches!(ops.get(p), Some(Op::GetElem)) {
            return None;
        }
        p += 1;
        let ic = match *ops.get(p)? {
            Op::GetProp(ic) => ic as usize,
            _ => return None,
        };
        if self.proto.ics.get(ic).map(|e| e.name) != Some(atoms::LENGTH) {
            return None;
        }
        p += 1;
        if !matches!(ops.get(p), Some(Op::Add)) {
            return None;
        }
        p += 1;
        let has_dup_acc = matches!(ops.get(p), Some(Op::Dup));
        if has_dup_acc {
            p += 1;
        }
        match *ops.get(p)? {
            Op::SetReg(r) | Op::SetRegChecked { slot: r, .. } if r == acc_reg => {}
            _ => return None,
        }
        p += 1;
        if has_dup_acc {
            if !matches!(ops.get(p), Some(Op::Pop)) {
                return None;
            }
            p += 1;
        }
        while matches!(ops.get(p), Some(Op::ClearRegs { .. } | Op::Nop)) {
            p += 1;
        }
        match *ops.get(p)? {
            Op::Loop(target) if target as usize == pc => {}
            _ => return None,
        }
        // Ensure no jump enters mid-body.
        for i in (pc + 1)..=p {
            if *self.is_jump_target.get(i).unwrap_or(&true) {
                return None;
            }
        }
        Some((acc_reg, cap_idx))
    }
}

/// Jumps to `fail` unless typed array `obj` (pointer to its `Object`) answers `.length` with the
/// intrinsic getter: it has no own properties, and its prototype is one the runtime verified
/// (`Heap::ta_len_protos`) at the current `proto_epoch`, which any prototype change, any
/// structural change of a prototype object and every GC sweep bump. Clobbers `s1` and `s2`.
pub(crate) fn emit_ta_length_guard(a: &mut Asm, l: &HeapLayout, obj: Reg, s1: Reg, s2: Reg, fail: Label) {
    let heap = std::mem::offset_of!(crate::interp::Runtime, heap) as i32;
    let epoch = heap + std::mem::offset_of!(crate::heap::Heap, proto_epoch) as i32;
    let ta_epoch = heap + std::mem::offset_of!(crate::heap::Heap, ta_len_epoch) as i32;
    let ta_protos = heap + std::mem::offset_of!(crate::heap::Heap, ta_len_protos) as i32;
    a.cmp_m64_imm32(Mem::Base(obj, l.obj_props + l.pmap_dict), 0);
    a.jcc(Cond::Ne, fail);
    a.cmp_m64_imm32(Mem::Base(obj, l.obj_props + l.pmap_shape), 0);
    a.jcc(Cond::Ne, fail);
    a.cmp_m8_imm8(Mem::Base(obj, l.obj_proto + l.opt_obj_tag_off), l.opt_obj_tag_some);
    a.jcc(Cond::Ne, fail);
    a.mov_rm(s2, Mem::Base(R_CTX, CTX_OFF_RT));
    a.mov_rm(s1, Mem::Base(s2, epoch));
    a.cmp_r_m64(s1, Mem::Base(s2, ta_epoch));
    a.jcc(Cond::Ne, fail);
    // The prototype id, zero-extended, against each remembered one.
    a.mov32_rm(s1, Mem::Base(obj, l.obj_proto + l.opt_obj_val_off));
    let ok = a.label();
    for i in 0..4 {
        a.cmp_m64_r(Mem::Base(s2, ta_protos + i * 8), s1);
        a.jcc(Cond::E, ok);
    }
    a.jmp(fail);
    a.bind(ok);
}

#[inline(always)]
fn is_fast_arith_op(op: Op) -> bool {
    matches!(op, Op::Add | Op::Sub | Op::Mul | Op::Div | Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr | Op::UShr)
}
