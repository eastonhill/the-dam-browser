//! Tier-2A Escape Analysis, Scalar Replacement & Pure Class/Getter Inlining for `slop_js`.
//!
//! Compiles innermost natural loops containing non-escaping allocations (`NewObjectShape`,
//! `NewArray`/`ArrayPush`, `New` on pure field-initializing class constructors) and
//! non-throwing `try { ... } catch (e) {}` blocks into zero-allocation native x86-64 code.
//!
//! Soundness invariants:
//! - Every virtual object/array register is proven dead outside `header_pc..=back_pc` and
//!   never read before being written in the same loop iteration.
//! - Zero mid-loop deopts are permitted inside the loop body (all guards live in the
//!   pre-header), so virtual objects never need mid-loop materialization and `PushCatch`..
//!   `PopHandler` is provably unreachable.
//! - Every inlined class constructor and prototype getter is guarded in the pre-header by
//!   exact `ObjId`, `Shape` tokens (ctor, prototype, and prototype's prototype), and exact
//!   `Slot::Accessor { get: Some(getter_id) }` verification.

use crate::ast::FuncKind;
use crate::bytecode::{FuncProto, Op};
use crate::heap::{Kind, PropMap, Slot};
use crate::interner::atoms;
use crate::interp::Runtime;
use crate::jit::abi::*;
use crate::jit::helpers::{jit_safepoint, jit_to_int32, jit_to_uint32};
use crate::jit::opt::OptLoop;
use crate::jit::x64::{Asm, C_ARG_REGS, Cond, Label, Mem, Reg, Xmm};
use crate::value::{Atom, ObjId, PropKey, Value};
use std::rc::Rc;

const NUM_REG_POOL: [Xmm; 10] = [
    Xmm::Xmm6,
    Xmm::Xmm7,
    Xmm::Xmm8,
    Xmm::Xmm9,
    Xmm::Xmm10,
    Xmm::Xmm11,
    Xmm::Xmm12,
    Xmm::Xmm13,
    Xmm::Xmm14,
    Xmm::Xmm15,
];

const VSTACK_XMMS: [Xmm; 4] = [Xmm::Xmm0, Xmm::Xmm1, Xmm::Xmm2, Xmm::Xmm3];
const XMM_TMP1: Xmm = Xmm::Xmm4;
const XMM_TMP2: Xmm = Xmm::Xmm5;

#[cfg(windows)]
const OPT_SAVED_GPRS: &[Reg] = &[Reg::Rbx, Reg::Rbp, Reg::Rdi, Reg::Rsi, Reg::R12, Reg::R13, Reg::R14, Reg::R15];
#[cfg(not(windows))]
const OPT_SAVED_GPRS: &[Reg] = &[Reg::Rbx, Reg::Rbp, Reg::R12, Reg::R13, Reg::R14, Reg::R15];

const FREE_GPRS: [Reg; 5] = [Reg::R12, Reg::R13, Reg::R14, Reg::R15, Reg::Rbp];
const VSTACK_GPRS: [Reg; 2] = [Reg::R11, Reg::Rdx];
const R_CTX: Reg = Reg::Rbx;
const XMM_SAVE_OFF: i32 = 32;
const OPT_FRAME_BYTES: i32 = 200;
const OPT_TICK_BATCH: u32 = 4096;

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum CtorSource {
    Reg(u16),
    Local0(u16),
}

#[derive(Copy, Clone, Debug)]
enum CtorFieldExpr {
    Arg(u32),
    ConstInt(i32),
    ConstF64(f64),
}

#[derive(Clone)]
struct PureFactoryInfo {
    source: CtorSource,
    factory_id: ObjId,
    argc: u32,
    init_expr: CtorFieldExpr,
    inner_proto: Rc<FuncProto>,
    inner_argc: u32,
}

#[derive(Copy, Clone, Debug)]
enum ParentProtoGuard {
    Shaped(ObjId, usize),
    Dict(ObjId, usize),
}

#[derive(Clone)]
struct PureCtorInfo {
    source: CtorSource,
    ctor_id: ObjId,
    ctor_shape: usize,
    ctor_proto_slot: u32,
    proto_id: ObjId,
    proto_shape: usize,
    parent_proto: Option<ParentProtoGuard>,
    argc: u32,
    fields: Vec<(Atom, CtorFieldExpr)>,
    getters: Vec<PureGetterInfo>,
}

#[derive(Clone)]
struct PureGetterInfo {
    name: Atom,
    proto_slot: u32,
    getter_id: ObjId,
    proto: Rc<FuncProto>,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum IntRange {
    I32,
    Safe48,
    Safe50,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum EaSlot {
    Num(Xmm),
    Gpr(Reg, IntRange),
    ConstInt(i32),
    Undef,
    Ctor(usize),
    Factory(usize),
    VArr(usize),
    VObj(usize),
    VClosure(usize),
}

#[derive(Clone, Debug)]
struct VirtObj {
    ctor_idx: Option<usize>,
    fields: Vec<(Atom, EaSlot)>,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum IntRegKind {
    Counter,
    BitwiseI32,
}

#[derive(Copy, Clone, Debug)]
struct IntReg {
    reg_slot: u16,
    gpr: Reg,
    kind: IntRegKind,
}

enum EaCold {
    Exit {
        label: Label,
        pc: usize,
    },
    Safepoint {
        label: Label,
        header: Label,
        pc: usize,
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
}

/// Attempts to compile an innermost loop using Escape Analysis + Pure Class/Getter Inlining.
pub fn try_compile_ea_loop(
    proto: &FuncProto,
    rt: &Runtime,
    reg_base: usize,
    header_pc: usize,
    back_pc: usize,
) -> Option<OptLoop> {
    // 1. Collect active (post-fusion) pcs, eliding provably unreachable catch blocks.
    let Some(active) = collect_ea_active_pcs(proto, header_pc, back_pc) else {
        if crate::jit::config().debug {
            eprintln!("[jit-opt-ea] reject collect_ea_active_pcs {}..={}: {:?}", header_pc, back_pc, &proto.ops[header_pc..=back_pc]);
        }
        return None;
    };

    // Must actually use at least one EA feature (otherwise `opt.rs` already handles it or it's unsupported).
    let uses_ea = active.iter().any(|&p| {
        matches!(
            proto.ops[p],
            Op::NewObjectShape(_) | Op::NewArray | Op::New(_) | Op::Call(_) | Op::PushCatch(_) | Op::ClearRegs { .. }
        )
    });
    if !uses_ea {
        return None;
    }

    // 2. Discover candidate pure class constructors and pure 1-upvalue closure factories referenced in the loop.
    let cur_env = rt.frames.last().map(|f| f.env);
    let mut ctors: Vec<PureCtorInfo> = Vec::new();
    let mut factories: Vec<PureFactoryInfo> = Vec::new();
    for &pc in &active {
        let src_opt = match proto.ops[pc] {
            Op::GetReg(s) | Op::GetRegChecked { slot: s, .. } => Some(CtorSource::Reg(s)),
            Op::GetLocal { hops: 0, slot } | Op::GetLocalChecked { hops: 0, slot, .. } => Some(CtorSource::Local0(slot)),
            _ => None,
        };
        let Some(src) = src_opt else { continue };
        if ctors.iter().any(|c| c.source == src) || factories.iter().any(|f| f.source == src) {
            continue;
        }
        let live_val = match src {
            CtorSource::Reg(s) => rt.heap.reg_stack.get(reg_base + s as usize).and_then(|o| o.as_ref()),
            CtorSource::Local0(s) => cur_env.and_then(|eid| rt.heap.envs.get(eid.0 as usize)).and_then(|e| e.slot(s as usize)).and_then(|o| o.as_ref()),
        };
        if let Some(Value::Object(oid)) = live_val {
            // Check it isn't written inside the loop!
            let written = match src {
                CtorSource::Reg(s) => active.iter().any(|&p| matches!(proto.ops[p], Op::SetReg(d) | Op::SetRegChecked { slot: d, .. } | Op::IncReg { slot: d, .. } | Op::DecReg { slot: d, .. } if d == s)),
                CtorSource::Local0(s) => active.iter().any(|&p| matches!(proto.ops[p], Op::SetLocal { hops: 0, slot: d } | Op::SetLocalChecked { hops: 0, slot: d, .. } if d == s)),
            };
            if !written {
                if let Some(info) = analyze_pure_ctor(rt, src, *oid) {
                    ctors.push(info);
                } else if let Some(finfo) = analyze_pure_closure_factory(rt, src, *oid) {
                    factories.push(finfo);
                }
            }
        }
    }

    // 3. Classify frame registers: numeric regs vs virtual (non-escaping object/array/closure) regs.
    // Run an abstract stack simulation to classify `SetReg` targets cleanly!
    let mut virt_reg_slots: Vec<u16> = Vec::new();
    let mut num_regs: Vec<u16> = Vec::new();
    let add_uniq = |v: &mut Vec<u16>, r: u16| {
        if !v.contains(&r) {
            v.push(r);
        }
    };

    // Quick symbolic pass to identify which registers receive VObj/VArr/VClosure values and verify no escaping!
    #[derive(Copy, Clone, PartialEq, Eq)]
    enum AbsSlot {
        Num,
        Undef,
        Ctor(usize),
        Factory(usize),
        VObj,
        VArr,
        VClosure(usize),
    }
    let mut abs_stack: Vec<AbsSlot> = Vec::new();
    let mut abs_virt_regs: Vec<(u16, AbsSlot)> = Vec::new();
    for (idx, &pc) in active.iter().enumerate() {
        let op = proto.ops[pc];
        match op {
            Op::Nop | Op::PushCatch(_) | Op::PopHandler => {}
            Op::ClearRegs { start, count } => {
                for r in start..start.saturating_add(count) {
                    abs_virt_regs.retain(|&(s, _)| s != r);
                    add_uniq(&mut virt_reg_slots, r);
                }
            }
            Op::Int(_) => abs_stack.push(AbsSlot::Num),
            Op::Undef => abs_stack.push(AbsSlot::Undef),
            Op::Const(k) => {
                if !matches!(proto.consts.get(k as usize), Some(Value::Number(_))) {
                    return None;
                }
                abs_stack.push(AbsSlot::Num);
            }
            Op::Pop => {
                abs_stack.pop()?;
            }
            Op::Dup => {
                let top = *abs_stack.last()?;
                abs_stack.push(top);
            }
            Op::GetLocal { hops: 0, slot } | Op::GetLocalChecked { hops: 0, slot, .. } => {
                if let Some(ci) = ctors.iter().position(|c| c.source == CtorSource::Local0(slot)) {
                    abs_stack.push(AbsSlot::Ctor(ci));
                } else if let Some(fi) = factories.iter().position(|f| f.source == CtorSource::Local0(slot)) {
                    abs_stack.push(AbsSlot::Factory(fi));
                } else {
                    return None;
                }
            }
            Op::GetReg(s) | Op::GetRegChecked { slot: s, .. } => {
                if (s as u32) >= proto.nregs {
                    return None;
                }
                if let Some(ci) = ctors.iter().position(|c| c.source == CtorSource::Reg(s)) {
                    abs_stack.push(AbsSlot::Ctor(ci));
                } else if let Some(fi) = factories.iter().position(|f| f.source == CtorSource::Reg(s)) {
                    abs_stack.push(AbsSlot::Factory(fi));
                } else if let Some(&(_, kind)) = abs_virt_regs.iter().find(|&&(r, _)| r == s) {
                    abs_stack.push(kind);
                } else {
                    if virt_reg_slots.contains(&s) {
                        return None; // read before write in this iteration!
                    }
                    add_uniq(&mut num_regs, s);
                    abs_stack.push(AbsSlot::Num);
                }
            }
            Op::SetReg(s) | Op::SetRegChecked { slot: s, .. } => {
                let v = abs_stack.pop()?;
                match v {
                    AbsSlot::Num => {
                        if virt_reg_slots.contains(&s) {
                            return None;
                        }
                        add_uniq(&mut num_regs, s);
                    }
                    AbsSlot::VObj | AbsSlot::VArr | AbsSlot::VClosure(_) => {
                        if num_regs.contains(&s) {
                            return None;
                        }
                        add_uniq(&mut virt_reg_slots, s);
                        abs_virt_regs.retain(|&(r, _)| r != s);
                        abs_virt_regs.push((s, v));
                    }
                    AbsSlot::Ctor(_) | AbsSlot::Factory(_) | AbsSlot::Undef => return None,
                }
            }
            Op::IncReg { slot, .. } | Op::DecReg { slot, .. } => {
                add_uniq(&mut num_regs, slot);
            }
            Op::NewArray => {
                abs_stack.push(AbsSlot::VArr);
            }
            Op::ArrayPush => {
                let _val = abs_stack.pop()?;
                if !matches!(abs_stack.last(), Some(AbsSlot::VArr)) {
                    return None;
                }
            }
            Op::NewObjectShape(shape_idx) => {
                let shape = proto.obj_shapes.get(shape_idx as usize)?;
                let n = shape.len();
                if n > 16 || abs_stack.len() < n {
                    return None;
                }
                for _ in 0..n {
                    let v = abs_stack.pop()?;
                    if matches!(v, AbsSlot::Ctor(_) | AbsSlot::Factory(_) | AbsSlot::VClosure(_) | AbsSlot::Undef) {
                        return None;
                    }
                }
                abs_stack.push(AbsSlot::VObj);
            }
            Op::New(argc) => {
                if abs_stack.len() < (argc as usize) + 1 {
                    return None;
                }
                for _ in 0..argc {
                    if !matches!(abs_stack.pop()?, AbsSlot::Num) {
                        return None;
                    }
                }
                let AbsSlot::Ctor(ci) = abs_stack.pop()? else { return None };
                if ctors[ci].argc != argc {
                    return None;
                }
                abs_stack.push(AbsSlot::VObj);
            }
            Op::Call(argc) => {
                if abs_stack.len() < (argc as usize) + 2 {
                    return None;
                }
                for _ in 0..argc {
                    if !matches!(abs_stack.pop()?, AbsSlot::Num) {
                        return None;
                    }
                }
                if !matches!(abs_stack.pop()?, AbsSlot::Undef) {
                    return None;
                }
                match abs_stack.pop()? {
                    AbsSlot::Factory(fi) if factories[fi].argc == argc => {
                        abs_stack.push(AbsSlot::VClosure(fi));
                    }
                    AbsSlot::VClosure(fi) if factories[fi].inner_argc == argc => {
                        abs_stack.push(AbsSlot::Num);
                    }
                    _ => return None,
                }
            }
            Op::GetRegProp { slot, .. } | Op::GetRegCheckedProp { slot, .. } => {
                if !matches!(abs_virt_regs.iter().find(|&&(r, _)| r == slot), Some(&(_, AbsSlot::VObj))) {
                    return None;
                }
                // Field could be VArr or Num (determined precisely during codegen).
                // Use a quick check: if next op is `Int(_)`, `GetElem`, it's VArr, else Num; we refine in codegen!
                let next_is_elem = active
                    .get(idx + 1)
                    .zip(active.get(idx + 2))
                    .is_some_and(|(&p1, &p2)| matches!((proto.ops[p1], proto.ops[p2]), (Op::Int(_), Op::GetElem)));
                abs_stack.push(if next_is_elem { AbsSlot::VArr } else { AbsSlot::Num });
            }
            Op::GetProp(_) => {
                let AbsSlot::VObj = abs_stack.pop()? else { return None };
                let next_is_elem = active
                    .get(idx + 1)
                    .zip(active.get(idx + 2))
                    .is_some_and(|(&p1, &p2)| matches!((proto.ops[p1], proto.ops[p2]), (Op::Int(_), Op::GetElem)));
                abs_stack.push(if next_is_elem { AbsSlot::VArr } else { AbsSlot::Num });
            }
            Op::GetElem => {
                if !matches!(abs_stack.pop()?, AbsSlot::Num) {
                    return None;
                }
                if !matches!(abs_stack.pop()?, AbsSlot::VArr) {
                    return None;
                }
                abs_stack.push(AbsSlot::Num);
            }
            Op::CmpRR { a, b } => {
                add_uniq(&mut num_regs, a);
                add_uniq(&mut num_regs, b);
                // Exit jump must leave the loop (straight-line EA loop!).
                let Op::JumpIfNotCmp { target, .. } = proto.ops[pc + 3] else { return None };
                if (target as usize) >= header_pc && (target as usize) <= back_pc {
                    return None;
                }
                if !abs_stack.is_empty() {
                    return None;
                }
            }
            Op::CmpRI { a, .. } | Op::CmpRK { a, .. } => {
                add_uniq(&mut num_regs, a);
                let Op::JumpIfNotCmp { target, .. } = proto.ops[pc + 3] else { return None };
                if (target as usize) >= header_pc && (target as usize) <= back_pc {
                    return None;
                }
                if !abs_stack.is_empty() {
                    return None;
                }
            }
            Op::CmpTR { b } => {
                add_uniq(&mut num_regs, b);
                if !matches!(abs_stack.pop()?, AbsSlot::Num) {
                    return None;
                }
                let Op::JumpIfNotCmp { target, .. } = proto.ops[pc + 2] else { return None };
                if (target as usize) >= header_pc && (target as usize) <= back_pc {
                    return None;
                }
                if !abs_stack.is_empty() {
                    return None;
                }
            }
            Op::CmpTI { .. } | Op::CmpTK { .. } => {
                if !matches!(abs_stack.pop()?, AbsSlot::Num) {
                    return None;
                }
                let Op::JumpIfNotCmp { target, .. } = proto.ops[pc + 2] else { return None };
                if (target as usize) >= header_pc && (target as usize) <= back_pc {
                    return None;
                }
                if !abs_stack.is_empty() {
                    return None;
                }
            }
            Op::JumpIfNotCmp { target, .. } => {
                if !matches!(abs_stack.pop()?, AbsSlot::Num) || !matches!(abs_stack.pop()?, AbsSlot::Num) {
                    return None;
                }
                if (target as usize) >= header_pc && (target as usize) <= back_pc {
                    return None;
                }
                if !abs_stack.is_empty() {
                    return None;
                }
            }
            Op::ArithRR { a, b } => {
                add_uniq(&mut num_regs, a);
                add_uniq(&mut num_regs, b);
                if let Some(&Op::SetReg(d) | &Op::SetRegChecked { slot: d, .. }) = proto.ops.get(pc + 4) {
                    add_uniq(&mut num_regs, d);
                } else {
                    abs_stack.push(AbsSlot::Num);
                }
            }
            Op::ArithRI { a, .. } | Op::ArithRK { a, .. } => {
                add_uniq(&mut num_regs, a);
                if let Some(&Op::SetReg(d) | &Op::SetRegChecked { slot: d, .. }) = proto.ops.get(pc + 4) {
                    add_uniq(&mut num_regs, d);
                } else {
                    abs_stack.push(AbsSlot::Num);
                }
            }
            Op::ArithTR { b } => {
                add_uniq(&mut num_regs, b);
                if !matches!(abs_stack.last(), Some(AbsSlot::Num)) {
                    return None;
                }
                if let Some(&Op::SetReg(d) | &Op::SetRegChecked { slot: d, .. }) = proto.ops.get(pc + 3) {
                    abs_stack.pop()?;
                    add_uniq(&mut num_regs, d);
                }
            }
            Op::ArithTI { .. } | Op::ArithTK { .. } => {
                if !matches!(abs_stack.last(), Some(AbsSlot::Num)) {
                    return None;
                }
                if let Some(&Op::SetReg(d) | &Op::SetRegChecked { slot: d, .. }) = proto.ops.get(pc + 3) {
                    abs_stack.pop()?;
                    add_uniq(&mut num_regs, d);
                }
            }
            Op::Add | Op::Sub | Op::Mul | Op::Div | Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr | Op::UShr => {
                if !matches!(abs_stack.pop()?, AbsSlot::Num) || !matches!(abs_stack.pop()?, AbsSlot::Num) {
                    return None;
                }
                abs_stack.push(AbsSlot::Num);
            }
            Op::Neg | Op::BitNot | Op::Inc | Op::Dec => {
                if !matches!(abs_stack.last(), Some(AbsSlot::Num)) {
                    return None;
                }
            }
            Op::Jump(t) => {
                // Only allowed right after PopHandler to skip the dead catch block!
                if idx == 0 || !matches!(proto.ops[active[idx - 1]], Op::PopHandler) {
                    return None;
                }
                if active.get(idx + 1).copied() != Some(t as usize) {
                    return None;
                }
            }
            Op::Loop(t) => {
                if t as usize != header_pc || !abs_stack.is_empty() {
                    return None;
                }
            }
            _ => return None,
        }
    }
    if !abs_stack.is_empty() {
        return None;
    }

    // Verify every virtual register is strictly DEAD outside `header_pc..=back_pc`!
    for &vr in &virt_reg_slots {
        if num_regs.contains(&vr) || reg_is_read_outside_loop(proto, vr, header_pc, back_pc) {
            return None;
        }
    }

    // Check numeric regs fit in registers & promote Counters / BitwiseI32 to GPRs!
    if num_regs.len() > NUM_REG_POOL.len() {
        return None;
    }
    let mut next_gpr = 0usize;
    let mut int_regs: Vec<IntReg> = Vec::new();
    for &r in &num_regs {
        let mut inc_dec = 0u32;
        let mut bw_writes = 0u32;
        let mut other_writes = 0u32;
        for (idx, &pc) in active.iter().enumerate() {
            let op = proto.ops[pc];
            match op {
                Op::IncReg { slot, .. } | Op::DecReg { slot, .. } if slot == r => inc_dec += 1,
                Op::SetReg(s) | Op::SetRegChecked { slot: s, .. } if s == r => {
                    if idx > 0 && is_i32_bitwise(proto.ops[active[idx - 1]]) {
                        bw_writes += 1;
                    } else {
                        other_writes += 1;
                    }
                }
                Op::ArithRR { .. } | Op::ArithRI { .. } | Op::ArithRK { .. } => {
                    if matches!(proto.ops.get(pc + 4), Some(&Op::SetReg(d) | &Op::SetRegChecked { slot: d, .. }) if d == r) {
                        if is_i32_bitwise(proto.ops[pc + 3]) {
                            bw_writes += 1;
                        } else {
                            other_writes += 1;
                        }
                    }
                }
                Op::ArithTR { .. } | Op::ArithTI { .. } | Op::ArithTK { .. } => {
                    if matches!(proto.ops.get(pc + 3), Some(&Op::SetReg(d) | &Op::SetRegChecked { slot: d, .. }) if d == r) {
                        if is_i32_bitwise(proto.ops[pc + 2]) {
                            bw_writes += 1;
                        } else {
                            other_writes += 1;
                        }
                    }
                }
                _ => {}
            }
        }
        if next_gpr < FREE_GPRS.len() {
            if other_writes == 0 && inc_dec > 0 && inc_dec <= 64 && bw_writes == 0 {
                int_regs.push(IntReg { reg_slot: r, gpr: FREE_GPRS[next_gpr], kind: IntRegKind::Counter });
                next_gpr += 1;
            } else if other_writes == 0 && inc_dec == 0 && bw_writes > 0 {
                int_regs.push(IntReg { reg_slot: r, gpr: FREE_GPRS[next_gpr], kind: IntRegKind::BitwiseI32 });
                next_gpr += 1;
            }
        }
    }

    #[cfg(windows)]
    let tick_reg: Option<Reg> = Some(Reg::Rsi);
    #[cfg(not(windows))]
    let tick_reg: Option<Reg> = FREE_GPRS.get(next_gpr).copied();

    let num_map: Vec<(u16, Xmm)> = num_regs
        .iter()
        .copied()
        .filter(|r| !int_regs.iter().any(|ir| ir.reg_slot == *r))
        .enumerate()
        .map(|(i, r)| (r, NUM_REG_POOL[i]))
        .collect();

    // ---- Code Generation ----
    let layout = heap_layout();
    let mut a = Asm::new();
    let epilogue = a.label();
    let pre_miss = a.label();
    let header_lbl = a.label();
    let mut cold: Vec<EaCold> = Vec::new();
    let mut exit_labels: Vec<(usize, Label)> = Vec::new();
    let c_one = a.const_f64(1.0);
    let c_tag_num = a.const_u64(TAG_NUMBER as u64);
    let c_neg_mask = a.const_u128(0x8000_0000_0000_0000, 0);

    // 1. Prologue
    for &r in OPT_SAVED_GPRS {
        a.push(r);
    }
    a.sub_r_imm32(Reg::Rsp, OPT_FRAME_BYTES);
    for (i, &x) in NUM_REG_POOL.iter().enumerate() {
        a.movdqu_mx(Mem::Base(Reg::Rsp, XMM_SAVE_OFF + (i as i32) * 16), x);
    }
    a.mov_rr(R_CTX, C_ARG_REGS[0]);

    // 2. Pre-header guards: numeric regs, integer regs, and pure constructors!
    a.mov_rm(Reg::Rcx, Mem::Base(R_CTX, CTX_OFF_REGS_PTR));
    for &(r, xmm) in &num_map {
        let off = (r as i32) * VALUE_SIZE;
        a.cmp_m8_imm8(Mem::Base(Reg::Rcx, off + VAL_OFF_TAG), TAG_NUMBER);
        a.jcc(Cond::Ne, pre_miss);
        a.movsd_xm(xmm, Mem::Base(Reg::Rcx, off + VAL_OFF_NUM));
    }

    if int_regs.iter().any(|ir| ir.kind == IntRegKind::Counter) {
        a.cmp_m32_imm32(Mem::Base(R_CTX, CTX_OFF_TICK), OPT_TICK_BATCH);
        a.jcc(Cond::G, pre_miss);
    }
    for ir in &int_regs {
        let off = (ir.reg_slot as i32) * VALUE_SIZE;
        a.cmp_m8_imm8(Mem::Base(Reg::Rcx, off + VAL_OFF_TAG), TAG_NUMBER);
        a.jcc(Cond::Ne, pre_miss);
        a.movsd_xm(XMM_TMP1, Mem::Base(Reg::Rcx, off + VAL_OFF_NUM));
        a.movq_rx(Reg::Rax, XMM_TMP1);
        a.mov_r_imm64(Reg::R10, 0x8000_0000_0000_0000u64);
        a.cmp_rr(Reg::Rax, Reg::R10);
        a.jcc(Cond::E, pre_miss);
        a.cvttsd2si64(ir.gpr, XMM_TMP1);
        a.cvtsi2sd64(XMM_TMP2, ir.gpr);
        a.ucomisd_xx(XMM_TMP1, XMM_TMP2);
        a.jcc(Cond::P, pre_miss);
        a.jcc(Cond::Ne, pre_miss);
        match ir.kind {
            IntRegKind::Counter => {
                a.mov_rr(Reg::Rax, ir.gpr);
                a.add_r_imm32(Reg::Rax, 1 << 30);
                a.shr_r_imm8(Reg::Rax, 31);
                a.test_rr(Reg::Rax, Reg::Rax);
                a.jcc(Cond::Ne, pre_miss);
            }
            IntRegKind::BitwiseI32 => {
                a.movsxd_rr(Reg::Rax, ir.gpr);
                a.cmp_rr(Reg::Rax, ir.gpr);
                a.jcc(Cond::Ne, pre_miss);
            }
        }
    }

    // Pre-header guards for every PureCtor (exact ctor ObjId, ctor shape, .prototype slot,
    // prototype shape + host==None, exact getter ObjIds, and parent prototype shape!).
    for ci in &ctors {
        match ci.source {
            CtorSource::Reg(s) => {
                let off = (s as i32) * VALUE_SIZE;
                a.mov_rm(Reg::Rcx, Mem::Base(R_CTX, CTX_OFF_REGS_PTR));
                a.cmp_m8_imm8(Mem::Base(Reg::Rcx, off + VAL_OFF_TAG), TAG_OBJECT);
                a.jcc(Cond::Ne, pre_miss);
                a.cmp_m32_imm32(Mem::Base(Reg::Rcx, off + VAL_OFF_OBJ), ci.ctor_id.0);
                a.jcc(Cond::Ne, pre_miss);
            }
            CtorSource::Local0(s) => {
                a.mov32_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_CUR_ENV));
                a.cmp_r_m64(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_ENVS_LEN));
                a.jcc(Cond::Ae, pre_miss);
                a.imul_r_imm32(Reg::Rax, Reg::Rax, layout.env_size);
                a.mov_rm(Reg::Rdx, Mem::Base(R_CTX, CTX_OFF_ENVS_PTR));
                a.add_rr(Reg::Rax, Reg::Rdx);
                if s == 0 {
                    let use_vec = a.label();
                    let have_ptr = a.label();
                    a.cmp_m8_imm8(Mem::Base(Reg::Rax, layout.env_inline_one), 0);
                    a.jcc(Cond::E, use_vec);
                    a.lea(Reg::Rcx, Mem::Base(Reg::Rax, layout.env_inline));
                    a.jmp(have_ptr);
                    a.bind(use_vec);
                    a.mov_r_imm64(Reg::R10, 1);
                    a.cmp_r_m64(Reg::R10, Mem::Base(Reg::Rax, layout.env_slots + layout.vec_len));
                    a.jcc(Cond::A, pre_miss);
                    a.mov_rm(Reg::Rcx, Mem::Base(Reg::Rax, layout.env_slots + layout.vec_ptr));
                    a.bind(have_ptr);
                    a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_OBJECT);
                    a.jcc(Cond::Ne, pre_miss);
                    a.cmp_m32_imm32(Mem::Base(Reg::Rcx, VAL_OFF_OBJ), ci.ctor_id.0);
                    a.jcc(Cond::Ne, pre_miss);
                } else {
                    a.mov_r_imm64(Reg::R10, (s as u64) + 1);
                    a.cmp_r_m64(Reg::R10, Mem::Base(Reg::Rax, layout.env_slots + layout.vec_len));
                    a.jcc(Cond::A, pre_miss);
                    a.mov_rm(Reg::Rcx, Mem::Base(Reg::Rax, layout.env_slots + layout.vec_ptr));
                    let off = (s as i32) * VALUE_SIZE;
                    a.cmp_m8_imm8(Mem::Base(Reg::Rcx, off + VAL_OFF_TAG), TAG_OBJECT);
                    a.jcc(Cond::Ne, pre_miss);
                    a.cmp_m32_imm32(Mem::Base(Reg::Rcx, off + VAL_OFF_OBJ), ci.ctor_id.0);
                    a.jcc(Cond::Ne, pre_miss);
                }
            }
        }
        // Guard ctor object shape & `.prototype` slot == `ci.proto_id`!
        a.mov_r_imm64(Reg::Rax, ci.ctor_id.0 as u64);
        a.cmp_r_m64(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_OBJS_LEN));
        a.jcc(Cond::Ae, pre_miss);
        a.imul_r_imm32(Reg::Rdx, Reg::Rax, layout.obj_size);
        a.mov_rm(Reg::R11, Mem::Base(R_CTX, CTX_OFF_OBJS_PTR));
        a.add_rr(Reg::Rdx, Reg::R11);
        a.cmp_m8_imm8(Mem::Base(Reg::Rdx, layout.obj_has_host_hooks), 0);
        a.jcc(Cond::Ne, pre_miss);
        a.cmp_m64_imm32(Mem::Base(Reg::Rdx, layout.obj_props + layout.pmap_dict), 0);
        a.jcc(Cond::Ne, pre_miss);
        a.mov_rm(Reg::R9, Mem::Base(Reg::Rdx, layout.obj_props + layout.pmap_shape));
        a.test_rr(Reg::R9, Reg::R9);
        a.jcc(Cond::E, pre_miss);
        a.add_r_imm32(Reg::R9, layout.rc_data_off);
        a.mov_r_imm64(Reg::R10, ci.ctor_shape as u64);
        a.cmp_rr(Reg::R9, Reg::R10);
        a.jcc(Cond::Ne, pre_miss);
        a.mov_rm(Reg::R9, Mem::Base(Reg::Rdx, layout.obj_props + layout.pmap_vals_ptr));
        let pslot_off = (ci.ctor_proto_slot as i32) * layout.prop_size + layout.prop_slot;
        a.cmp_m8_imm8(Mem::Base(Reg::R9, pslot_off + layout.slot_tag_off), layout.slot_tag_data);
        a.jcc(Cond::Ne, pre_miss);
        a.cmp_m8_imm8(Mem::Base(Reg::R9, pslot_off + layout.slot_data_val_off + VAL_OFF_TAG), TAG_OBJECT);
        a.jcc(Cond::Ne, pre_miss);
        a.cmp_m32_imm32(Mem::Base(Reg::R9, pslot_off + layout.slot_data_val_off + VAL_OFF_OBJ), ci.proto_id.0);
        a.jcc(Cond::Ne, pre_miss);

        // Guard `P.prototype` shape, host==None, and every inlined getter ObjId!
        a.mov_r_imm64(Reg::Rax, ci.proto_id.0 as u64);
        a.cmp_r_m64(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_OBJS_LEN));
        a.jcc(Cond::Ae, pre_miss);
        a.imul_r_imm32(Reg::Rdx, Reg::Rax, layout.obj_size);
        a.add_rr(Reg::Rdx, Reg::R11);
        a.cmp_m8_imm8(Mem::Base(Reg::Rdx, layout.obj_has_host_hooks), 0);
        a.jcc(Cond::Ne, pre_miss);
        a.cmp_m64_imm32(Mem::Base(Reg::Rdx, layout.obj_props + layout.pmap_dict), 0);
        a.jcc(Cond::Ne, pre_miss);
        a.mov_rm(Reg::R9, Mem::Base(Reg::Rdx, layout.obj_props + layout.pmap_shape));
        a.test_rr(Reg::R9, Reg::R9);
        a.jcc(Cond::E, pre_miss);
        a.add_r_imm32(Reg::R9, layout.rc_data_off);
        a.mov_r_imm64(Reg::R10, ci.proto_shape as u64);
        a.cmp_rr(Reg::R9, Reg::R10);
        a.jcc(Cond::Ne, pre_miss);
        a.mov_rm(Reg::R9, Mem::Base(Reg::Rdx, layout.obj_props + layout.pmap_vals_ptr));
        for g in &ci.getters {
            let goff = (g.proto_slot as i32) * layout.prop_size + layout.prop_slot;
            a.cmp_m8_imm8(Mem::Base(Reg::R9, goff + layout.slot_tag_off), layout.slot_tag_accessor);
            a.jcc(Cond::Ne, pre_miss);
            a.cmp_m8_imm8(Mem::Base(Reg::R9, goff + layout.slot_acc_get_off + layout.opt_obj_tag_off), layout.opt_obj_tag_some);
            a.jcc(Cond::Ne, pre_miss);
            a.cmp_m32_imm32(Mem::Base(Reg::R9, goff + layout.slot_acc_get_off + layout.opt_obj_val_off), g.getter_id.0);
            a.jcc(Cond::Ne, pre_miss);
        }
        // Guard `P.prototype`'s prototype (`Object.prototype`) hasn't changed shape/dict token!
        if let Some(pg) = ci.parent_proto {
            let parent_id = match pg {
                ParentProtoGuard::Shaped(id, _) | ParentProtoGuard::Dict(id, _) => id,
            };
            a.cmp_m8_imm8(Mem::Base(Reg::Rdx, layout.obj_proto + layout.opt_obj_tag_off), layout.opt_obj_tag_some);
            a.jcc(Cond::Ne, pre_miss);
            a.cmp_m32_imm32(Mem::Base(Reg::Rdx, layout.obj_proto + layout.opt_obj_val_off), parent_id.0);
            a.jcc(Cond::Ne, pre_miss);
            a.mov_r_imm64(Reg::Rax, parent_id.0 as u64);
            a.cmp_r_m64(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_OBJS_LEN));
            a.jcc(Cond::Ae, pre_miss);
            a.imul_r_imm32(Reg::Rdx, Reg::Rax, layout.obj_size);
            a.add_rr(Reg::Rdx, Reg::R11);
            match pg {
                ParentProtoGuard::Shaped(_, parent_shape) => {
                    a.cmp_m64_imm32(Mem::Base(Reg::Rdx, layout.obj_props + layout.pmap_dict), 0);
                    a.jcc(Cond::Ne, pre_miss);
                    a.mov_rm(Reg::R9, Mem::Base(Reg::Rdx, layout.obj_props + layout.pmap_shape));
                    a.test_rr(Reg::R9, Reg::R9);
                    a.jcc(Cond::E, pre_miss);
                    a.add_r_imm32(Reg::R9, layout.rc_data_off);
                    a.mov_r_imm64(Reg::R10, parent_shape as u64);
                    a.cmp_rr(Reg::R9, Reg::R10);
                    a.jcc(Cond::Ne, pre_miss);
                }
                ParentProtoGuard::Dict(_, parent_token) => {
                    a.mov_rm(Reg::R9, Mem::Base(Reg::Rdx, layout.obj_props + layout.pmap_dict));
                    a.test_rr(Reg::R9, Reg::R9);
                    a.jcc(Cond::E, pre_miss);
                    a.mov_r_imm64(Reg::R10, parent_token as u64);
                    a.cmp_r_m64(Reg::R10, Mem::Base(Reg::R9, layout.dict_token));
                    a.jcc(Cond::Ne, pre_miss);
                }
            }
        }
    }

    // Guard every inlined pure 1-upvalue closure factory by exact ObjId.
    for fi in &factories {
        match fi.source {
            CtorSource::Reg(s) => {
                let off = (s as i32) * VALUE_SIZE;
                a.mov_rm(Reg::Rcx, Mem::Base(R_CTX, CTX_OFF_REGS_PTR));
                a.cmp_m8_imm8(Mem::Base(Reg::Rcx, off + VAL_OFF_TAG), TAG_OBJECT);
                a.jcc(Cond::Ne, pre_miss);
                a.cmp_m32_imm32(Mem::Base(Reg::Rcx, off + VAL_OFF_OBJ), fi.factory_id.0);
                a.jcc(Cond::Ne, pre_miss);
            }
            CtorSource::Local0(s) => {
                a.mov32_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_CUR_ENV));
                a.cmp_r_m64(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_ENVS_LEN));
                a.jcc(Cond::Ae, pre_miss);
                a.imul_r_imm32(Reg::Rax, Reg::Rax, layout.env_size);
                a.mov_rm(Reg::Rdx, Mem::Base(R_CTX, CTX_OFF_ENVS_PTR));
                a.add_rr(Reg::Rax, Reg::Rdx);
                if s == 0 {
                    let use_vec = a.label();
                    let have_ptr = a.label();
                    a.cmp_m8_imm8(Mem::Base(Reg::Rax, layout.env_inline_one), 0);
                    a.jcc(Cond::E, use_vec);
                    a.lea(Reg::Rcx, Mem::Base(Reg::Rax, layout.env_inline));
                    a.jmp(have_ptr);
                    a.bind(use_vec);
                    a.mov_r_imm64(Reg::R10, 1);
                    a.cmp_r_m64(Reg::R10, Mem::Base(Reg::Rax, layout.env_slots + layout.vec_len));
                    a.jcc(Cond::A, pre_miss);
                    a.mov_rm(Reg::Rcx, Mem::Base(Reg::Rax, layout.env_slots + layout.vec_ptr));
                    a.bind(have_ptr);
                    a.cmp_m8_imm8(Mem::Base(Reg::Rcx, VAL_OFF_TAG), TAG_OBJECT);
                    a.jcc(Cond::Ne, pre_miss);
                    a.cmp_m32_imm32(Mem::Base(Reg::Rcx, VAL_OFF_OBJ), fi.factory_id.0);
                    a.jcc(Cond::Ne, pre_miss);
                } else {
                    a.mov_r_imm64(Reg::R10, (s as u64) + 1);
                    a.cmp_r_m64(Reg::R10, Mem::Base(Reg::Rax, layout.env_slots + layout.vec_len));
                    a.jcc(Cond::A, pre_miss);
                    a.mov_rm(Reg::Rcx, Mem::Base(Reg::Rax, layout.env_slots + layout.vec_ptr));
                    let off = (s as i32) * VALUE_SIZE;
                    a.cmp_m8_imm8(Mem::Base(Reg::Rcx, off + VAL_OFF_TAG), TAG_OBJECT);
                    a.jcc(Cond::Ne, pre_miss);
                    a.cmp_m32_imm32(Mem::Base(Reg::Rcx, off + VAL_OFF_OBJ), fi.factory_id.0);
                    a.jcc(Cond::Ne, pre_miss);
                }
            }
        }
    }

    // Load `tick` into `tick_reg` after all pre-header guards succeed!
    if let Some(rtick) = tick_reg {
        a.movsxd_rm(rtick, Mem::Base(R_CTX, CTX_OFF_TICK));
    }

    // 3. Emit loop body (straight-line, zero heap allocations, zero mid-loop deopts!).
    a.bind(header_lbl);
    let mut vstack: Vec<EaSlot> = Vec::new();
    let mut varrs: Vec<Vec<EaSlot>> = Vec::new();
    let mut vobjs: Vec<VirtObj> = Vec::new();
    let mut virt_regs: Vec<(u16, EaSlot)> = Vec::new();

    // Precompute last use `pc` of each `virt_reg` inside the loop so dead virtual objects free scratch regs early!
    let mut virt_last_use: Vec<(u16, usize)> = Vec::new();
    for &vr in &virt_reg_slots {
        let mut last = header_pc;
        for &p in &active {
            let reads = match proto.ops[p] {
                Op::GetReg(s) | Op::GetRegChecked { slot: s, .. } | Op::GetRegProp { slot: s, .. } | Op::GetRegCheckedProp { slot: s, .. } => s == vr,
                _ => false,
            };
            if reads {
                last = p;
            }
        }
        virt_last_use.push((vr, last));
    }

    let num_xmm = |slot: u16| -> Option<Xmm> {
        num_map.iter().find(|&&(r, _)| r == slot).map(|&(_, x)| x)
    };
    let int_reg_gpr = |slot: u16| -> Option<Reg> {
        int_regs.iter().find(|ir| ir.reg_slot == slot).map(|ir| ir.gpr)
    };
    let get_exit_label = |a: &mut Asm, cold: &mut Vec<EaCold>, exits: &mut Vec<(usize, Label)>, target: usize| -> Label {
        if let Some(&(_, l)) = exits.iter().find(|&&(t, _)| t == target) {
            l
        } else {
            let l = a.label();
            cold.push(EaCold::Exit { label: l, pc: target });
            exits.push((target, l));
            l
        }
    };

    for &pc in &active {
        // Reclaim dead `virt_regs` whose last use in this iteration has already passed!
        virt_regs.retain(|&(r, _)| virt_last_use.iter().any(|&(vr, last)| vr == r && pc <= last));

        let op = proto.ops[pc];
        match op {
            Op::Nop | Op::PushCatch(_) | Op::PopHandler | Op::Jump(_) => {}

            Op::ClearRegs { start, count } => {
                for r in start..start.saturating_add(count) {
                    virt_regs.retain(|&(s, _)| s != r);
                }
            }

            Op::Int(i) => {
                vstack.push(EaSlot::ConstInt(i));
            }

            Op::Const(k) => {
                let Some(Value::Number(v)) = proto.consts.get(k as usize) else { return None };
                if let Some(imm) = exact_i32_from_f64(*v) {
                    vstack.push(EaSlot::ConstInt(imm));
                } else {
                    let dst = next_ea_xmm(&vstack, &virt_regs, &varrs, &vobjs)?;
                    let c = a.const_f64(*v);
                    a.movsd_x_label(dst, c);
                    vstack.push(EaSlot::Num(dst));
                }
            }

            Op::Pop => {
                vstack.pop()?;
            }

            Op::Dup => {
                let top = *vstack.last()?;
                match top {
                    EaSlot::Num(x) => {
                        let dst = next_ea_xmm(&vstack, &virt_regs, &varrs, &vobjs)?;
                        a.movsd_xx(dst, x);
                        vstack.push(EaSlot::Num(dst));
                    }
                    EaSlot::Gpr(g, range) if VSTACK_GPRS.contains(&g) => {
                        if let Some(dg) = next_ea_gpr(&vstack, &virt_regs, &varrs, &vobjs) {
                            a.mov_rr(dg, g);
                            vstack.push(EaSlot::Gpr(dg, range));
                        } else {
                            let dx = next_ea_xmm(&vstack, &virt_regs, &varrs, &vobjs)?;
                            a.cvtsi2sd64(dx, g);
                            vstack.push(EaSlot::Num(dx));
                        }
                    }
                    other => vstack.push(other),
                }
            }

            Op::Undef => {
                vstack.push(EaSlot::Undef);
            }

            Op::GetLocal { hops: 0, slot } | Op::GetLocalChecked { hops: 0, slot, .. } => {
                if let Some(ci) = ctors.iter().position(|c| c.source == CtorSource::Local0(slot)) {
                    vstack.push(EaSlot::Ctor(ci));
                } else if let Some(fi) = factories.iter().position(|f| f.source == CtorSource::Local0(slot)) {
                    vstack.push(EaSlot::Factory(fi));
                } else {
                    return None;
                }
            }

            Op::GetReg(s) | Op::GetRegChecked { slot: s, .. } => {
                if let Some(ci) = ctors.iter().position(|c| c.source == CtorSource::Reg(s)) {
                    vstack.push(EaSlot::Ctor(ci));
                } else if let Some(fi) = factories.iter().position(|f| f.source == CtorSource::Reg(s)) {
                    vstack.push(EaSlot::Factory(fi));
                } else if let Some(&(_, v)) = virt_regs.iter().find(|&&(r, _)| r == s) {
                    vstack.push(v);
                } else if let Some(g) = int_reg_gpr(s) {
                    vstack.push(EaSlot::Gpr(g, IntRange::I32));
                } else {
                    let src = num_xmm(s)?;
                    let dst = next_ea_xmm(&vstack, &virt_regs, &varrs, &vobjs)?;
                    a.movsd_xx(dst, src);
                    vstack.push(EaSlot::Num(dst));
                }
            }

            Op::SetReg(s) | Op::SetRegChecked { slot: s, .. } => {
                let src = vstack.pop()?;
                if virt_reg_slots.contains(&s) {
                    virt_regs.retain(|&(r, _)| r != s);
                    virt_regs.push((s, src));
                } else if let Some(dst_g) = int_reg_gpr(s) {
                    unalias_ea_gpr(&mut a, &mut vstack, &mut virt_regs, &mut varrs, &mut vobjs, dst_g)?;
                    match src {
                        EaSlot::Gpr(g, IntRange::I32) => {
                            if g != dst_g {
                                a.mov_rr(dst_g, g);
                            }
                        }
                        EaSlot::Gpr(g, _) => a.movsxd_rr(dst_g, g),
                        EaSlot::ConstInt(imm) => a.mov_r_imm64(dst_g, (imm as i64) as u64),
                        EaSlot::Num(x) => {
                            a.cvttsd2si32(dst_g, x);
                            a.movsxd_rr(dst_g, dst_g);
                        }
                        _ => return None,
                    }
                } else {
                    let dst = num_xmm(s)?;
                    match src {
                        EaSlot::Num(x) => {
                            if x != dst {
                                a.movsd_xx(dst, x);
                            }
                        }
                        EaSlot::Gpr(g, _) => a.cvtsi2sd64(dst, g),
                        EaSlot::ConstInt(imm) => {
                            let c = a.const_f64(imm as f64);
                            a.movsd_x_label(dst, c);
                        }
                        _ => return None,
                    }
                }
            }

            Op::IncReg { slot, .. } | Op::DecReg { slot, .. } => {
                if let Some(dst_g) = int_reg_gpr(slot) {
                    unalias_ea_gpr(&mut a, &mut vstack, &mut virt_regs, &mut varrs, &mut vobjs, dst_g)?;
                    if matches!(op, Op::IncReg { .. }) {
                        a.add_r_imm32(dst_g, 1);
                    } else {
                        a.sub_r_imm32(dst_g, 1);
                    }
                } else {
                    let dst = num_xmm(slot)?;
                    if matches!(op, Op::IncReg { .. }) {
                        a.addsd_x_label(dst, c_one);
                    } else {
                        a.movsd_x_label(XMM_TMP1, c_one);
                        a.subsd_xx(dst, XMM_TMP1);
                    }
                }
            }

            // ---- Virtual allocations & inlined class constructors ----
            Op::NewArray => {
                let id = varrs.len();
                varrs.push(Vec::new());
                vstack.push(EaSlot::VArr(id));
            }

            Op::ArrayPush => {
                let val = vstack.pop()?;
                let EaSlot::VArr(id) = *vstack.last()? else { return None };
                varrs[id].push(val);
            }

            Op::NewObjectShape(shape_idx) => {
                let shape = proto.obj_shapes.get(shape_idx as usize)?;
                let n = shape.len();
                if vstack.len() < n {
                    return None;
                }
                let start = vstack.len() - n;
                let vals: Vec<EaSlot> = vstack.drain(start..).collect();
                let mut fields = Vec::with_capacity(n);
                for (k, v) in shape.keys().iter().zip(vals.into_iter()) {
                    let PropKey::Atom(atom) = *k else { return None };
                    fields.push((atom, v));
                }
                let id = vobjs.len();
                vobjs.push(VirtObj { ctor_idx: None, fields });
                vstack.push(EaSlot::VObj(id));
            }

            Op::New(argc) => {
                if vstack.len() < (argc as usize) + 1 {
                    return None;
                }
                let start = vstack.len() - (argc as usize);
                let args: Vec<EaSlot> = vstack.drain(start..).collect();
                let EaSlot::Ctor(ci) = vstack.pop()? else { return None };
                let info = &ctors[ci];
                if info.argc != argc {
                    return None;
                }
                let mut fields = Vec::with_capacity(info.fields.len());
                for (name, expr) in &info.fields {
                    let val = match *expr {
                        CtorFieldExpr::Arg(k) => args[k as usize],
                        CtorFieldExpr::ConstInt(imm) => EaSlot::ConstInt(imm),
                        CtorFieldExpr::ConstF64(v) => {
                            let dst = next_ea_xmm(&vstack, &virt_regs, &varrs, &vobjs)?;
                            let c = a.const_f64(v);
                            a.movsd_x_label(dst, c);
                            EaSlot::Num(dst)
                        }
                    };
                    fields.push((*name, val));
                }
                let id = vobjs.len();
                vobjs.push(VirtObj { ctor_idx: Some(ci), fields });
                vstack.push(EaSlot::VObj(id));
            }

            Op::Call(argc) => {
                if vstack.len() < (argc as usize) + 2 {
                    return None;
                }
                let start = vstack.len() - (argc as usize);
                let args: Vec<EaSlot> = vstack.drain(start..).collect();
                let EaSlot::Undef = vstack.pop()? else { return None };
                match vstack.pop()? {
                    EaSlot::Factory(fi) => {
                        let info = &factories[fi];
                        if info.argc != argc {
                            return None;
                        }
                        let cell_xmm = next_ea_xmm(&vstack, &virt_regs, &varrs, &vobjs)?;
                        match info.init_expr {
                            CtorFieldExpr::ConstInt(imm) => {
                                let c = a.const_f64(imm as f64);
                                a.movsd_x_label(cell_xmm, c);
                            }
                            CtorFieldExpr::ConstF64(v) => {
                                let c = a.const_f64(v);
                                a.movsd_x_label(cell_xmm, c);
                            }
                            CtorFieldExpr::Arg(k) => match args[k as usize] {
                                EaSlot::Num(x) => a.movsd_xx(cell_xmm, x),
                                EaSlot::Gpr(g, _) => a.cvtsi2sd64(cell_xmm, g),
                                EaSlot::ConstInt(imm) => {
                                    let c = a.const_f64(imm as f64);
                                    a.movsd_x_label(cell_xmm, c);
                                }
                                _ => return None,
                            },
                        }
                        let id = vobjs.len();
                        vobjs.push(VirtObj {
                            ctor_idx: Some(fi),
                            fields: vec![(atoms::EMPTY, EaSlot::Num(cell_xmm))],
                        });
                        vstack.push(EaSlot::VClosure(id));
                    }
                    EaSlot::VClosure(vid) => {
                        let fi = vobjs[vid].ctor_idx?;
                        if factories[fi].inner_argc != argc {
                            return None;
                        }
                        emit_vclosure_call(
                            &mut a,
                            &mut cold,
                            &mut vstack,
                            &virt_regs,
                            &varrs,
                            &vobjs,
                            &factories,
                            vid,
                            &args,
                            c_one,
                            c_neg_mask,
                        )?;
                    }
                    _ => return None,
                }
            }

            Op::GetRegProp { slot, name: ic } | Op::GetRegCheckedProp { slot, aux: ic } => {
                let real_ic = if matches!(op, Op::GetRegCheckedProp { .. }) {
                    proto.aux[ic as usize + 1]
                } else {
                    ic
                };
                let name = proto.ics.get(real_ic as usize)?.name;
                let &(_, EaSlot::VObj(vid)) = virt_regs.iter().find(|&&(r, _)| r == slot)? else { return None };
                emit_vobj_get_prop(
                    &mut a,
                    &mut cold,
                    &mut vstack,
                    &virt_regs,
                    &varrs,
                    &vobjs,
                    &ctors,
                    vid,
                    name,
                    c_neg_mask,
                )?;
            }

            Op::GetProp(ic) => {
                let name = proto.ics.get(ic as usize)?.name;
                let EaSlot::VObj(vid) = vstack.pop()? else { return None };
                emit_vobj_get_prop(
                    &mut a,
                    &mut cold,
                    &mut vstack,
                    &virt_regs,
                    &varrs,
                    &vobjs,
                    &ctors,
                    vid,
                    name,
                    c_neg_mask,
                )?;
            }

            Op::GetElem => {
                let EaSlot::ConstInt(idx) = vstack.pop()? else { return None };
                let EaSlot::VArr(aid) = vstack.pop()? else { return None };
                if idx < 0 || (idx as usize) >= varrs[aid].len() {
                    return None;
                }
                let elem = varrs[aid][idx as usize];
                vstack.push(elem);
            }

            // ---- Fused comparisons (exit loop) ----
            Op::CmpRR { a: ra, b: rb } => {
                let Op::JumpIfNotCmp { cmp, target } = proto.ops[pc + 3] else { return None };
                let tgt = get_exit_label(&mut a, &mut cold, &mut exit_labels, target as usize);
                match (int_reg_gpr(ra), int_reg_gpr(rb)) {
                    (Some(ga), Some(gb)) => {
                        a.cmp_rr(ga, gb);
                        emit_int_jncmp(&mut a, cmp, tgt);
                    }
                    (Some(ga), None) => {
                        a.cvtsi2sd64(XMM_TMP1, ga);
                        emit_opt_jncmp(&mut a, cmp, XMM_TMP1, num_xmm(rb)?, tgt);
                    }
                    (None, Some(gb)) => {
                        a.cvtsi2sd64(XMM_TMP1, gb);
                        emit_opt_jncmp(&mut a, cmp, num_xmm(ra)?, XMM_TMP1, tgt);
                    }
                    (None, None) => emit_opt_jncmp(&mut a, cmp, num_xmm(ra)?, num_xmm(rb)?, tgt),
                }
            }
            Op::CmpRI { a: ra, imm } => {
                let Op::JumpIfNotCmp { cmp, target } = proto.ops[pc + 3] else { return None };
                let tgt = get_exit_label(&mut a, &mut cold, &mut exit_labels, target as usize);
                if let Some(ga) = int_reg_gpr(ra) {
                    a.cmp_r_imm32(ga, imm);
                    emit_int_jncmp(&mut a, cmp, tgt);
                } else {
                    let c = a.const_f64(imm as f64);
                    a.movsd_x_label(XMM_TMP1, c);
                    emit_opt_jncmp(&mut a, cmp, num_xmm(ra)?, XMM_TMP1, tgt);
                }
            }
            Op::CmpRK { a: ra, k } => {
                let Op::JumpIfNotCmp { cmp, target } = proto.ops[pc + 3] else { return None };
                let Some(Value::Number(v)) = proto.consts.get(k as usize) else { return None };
                let tgt = get_exit_label(&mut a, &mut cold, &mut exit_labels, target as usize);
                if let Some(ga) = int_reg_gpr(ra) {
                    if let Some(imm32) = exact_i32_from_f64(*v) {
                        a.cmp_r_imm32(ga, imm32);
                        emit_int_jncmp(&mut a, cmp, tgt);
                        continue;
                    }
                    a.cvtsi2sd64(XMM_TMP2, ga);
                    let c = a.const_f64(*v);
                    a.movsd_x_label(XMM_TMP1, c);
                    emit_opt_jncmp(&mut a, cmp, XMM_TMP2, XMM_TMP1, tgt);
                } else {
                    let c = a.const_f64(*v);
                    a.movsd_x_label(XMM_TMP1, c);
                    emit_opt_jncmp(&mut a, cmp, num_xmm(ra)?, XMM_TMP1, tgt);
                }
            }
            Op::CmpTR { b: rb } => {
                let Op::JumpIfNotCmp { cmp, target } = proto.ops[pc + 2] else { return None };
                let sa = vstack.pop()?;
                let tgt = get_exit_label(&mut a, &mut cold, &mut exit_labels, target as usize);
                match (sa, int_reg_gpr(rb)) {
                    (EaSlot::Gpr(ga, _), Some(gb)) => {
                        a.cmp_rr(ga, gb);
                        emit_int_jncmp(&mut a, cmp, tgt);
                    }
                    _ => {
                        let xa = ea_slot_to_xmm(&mut a, sa, XMM_TMP1)?;
                        let xb = if let Some(gb) = int_reg_gpr(rb) {
                            a.cvtsi2sd64(XMM_TMP2, gb);
                            XMM_TMP2
                        } else {
                            num_xmm(rb)?
                        };
                        emit_opt_jncmp(&mut a, cmp, xa, xb, tgt);
                    }
                }
            }
            Op::CmpTI { imm } => {
                let Op::JumpIfNotCmp { cmp, target } = proto.ops[pc + 2] else { return None };
                let sa = vstack.pop()?;
                let tgt = get_exit_label(&mut a, &mut cold, &mut exit_labels, target as usize);
                if let EaSlot::Gpr(ga, _) = sa {
                    a.cmp_r_imm32(ga, imm);
                    emit_int_jncmp(&mut a, cmp, tgt);
                } else {
                    let xa = ea_slot_to_xmm(&mut a, sa, XMM_TMP2)?;
                    let c = a.const_f64(imm as f64);
                    a.movsd_x_label(XMM_TMP1, c);
                    emit_opt_jncmp(&mut a, cmp, xa, XMM_TMP1, tgt);
                }
            }
            Op::CmpTK { k } => {
                let Op::JumpIfNotCmp { cmp, target } = proto.ops[pc + 2] else { return None };
                let Some(Value::Number(v)) = proto.consts.get(k as usize) else { return None };
                let sa = vstack.pop()?;
                let tgt = get_exit_label(&mut a, &mut cold, &mut exit_labels, target as usize);
                if let EaSlot::Gpr(ga, _) = sa {
                    if let Some(imm32) = exact_i32_from_f64(*v) {
                        a.cmp_r_imm32(ga, imm32);
                        emit_int_jncmp(&mut a, cmp, tgt);
                        continue;
                    }
                }
                let xa = ea_slot_to_xmm(&mut a, sa, XMM_TMP2)?;
                let c = a.const_f64(*v);
                a.movsd_x_label(XMM_TMP1, c);
                emit_opt_jncmp(&mut a, cmp, xa, XMM_TMP1, tgt);
            }
            Op::JumpIfNotCmp { cmp, target } => {
                let sb = vstack.pop()?;
                let sa = vstack.pop()?;
                let tgt = get_exit_label(&mut a, &mut cold, &mut exit_labels, target as usize);
                match (sa, sb) {
                    (EaSlot::Gpr(ga, _), EaSlot::Gpr(gb, _)) => {
                        a.cmp_rr(ga, gb);
                        emit_int_jncmp(&mut a, cmp, tgt);
                    }
                    (EaSlot::Gpr(ga, _), EaSlot::ConstInt(imm)) => {
                        a.cmp_r_imm32(ga, imm);
                        emit_int_jncmp(&mut a, cmp, tgt);
                    }
                    _ => {
                        let xa = ea_slot_to_xmm(&mut a, sa, XMM_TMP1)?;
                        let xb = ea_slot_to_xmm(&mut a, sb, XMM_TMP2)?;
                        emit_opt_jncmp(&mut a, cmp, xa, xb, tgt);
                    }
                }
            }

            // ---- Fused & stack arithmetic ----
            Op::ArithRR { a: ra, .. } | Op::ArithRI { a: ra, .. } | Op::ArithRK { a: ra, .. } => {
                let arith_op = proto.ops[pc + 3];
                let lhs = if let Some(ga) = int_reg_gpr(ra) {
                    EaOp::Gpr(ga, IntRange::I32)
                } else {
                    EaOp::Xmm(num_xmm(ra)?)
                };
                let rhs = match op {
                    Op::ArithRR { b, .. } => {
                        if let Some(gb) = int_reg_gpr(b) {
                            EaOp::Gpr(gb, IntRange::I32)
                        } else {
                            EaOp::Xmm(num_xmm(b)?)
                        }
                    }
                    Op::ArithRI { imm, .. } => EaOp::Imm(imm),
                    Op::ArithRK { k, .. } => {
                        let Some(Value::Number(v)) = proto.consts.get(k as usize) else { return None };
                        if let Some(imm) = exact_i32_from_f64(*v) {
                            EaOp::Imm(imm)
                        } else {
                            EaOp::F64(*v)
                        }
                    }
                    _ => unreachable!(),
                };
                let store_slot = match proto.ops.get(pc + 4) {
                    Some(&Op::SetReg(d) | &Op::SetRegChecked { slot: d, .. }) => Some(d),
                    _ => None,
                };
                emit_ea_arith(&mut a, &mut cold, &mut vstack, &mut virt_regs, &mut varrs, &mut vobjs, arith_op, lhs, rhs, store_slot, &num_map, &int_regs)?;
            }

            Op::ArithTR { .. } | Op::ArithTI { .. } | Op::ArithTK { .. } => {
                let arith_op = proto.ops[pc + 2];
                let sa = vstack.pop()?;
                let lhs = ea_slot_to_op(sa)?;
                let rhs = match op {
                    Op::ArithTR { b } => {
                        if let Some(gb) = int_reg_gpr(b) {
                            EaOp::Gpr(gb, IntRange::I32)
                        } else {
                            EaOp::Xmm(num_xmm(b)?)
                        }
                    }
                    Op::ArithTI { imm } => EaOp::Imm(imm),
                    Op::ArithTK { k } => {
                        let Some(Value::Number(v)) = proto.consts.get(k as usize) else { return None };
                        if let Some(imm) = exact_i32_from_f64(*v) {
                            EaOp::Imm(imm)
                        } else {
                            EaOp::F64(*v)
                        }
                    }
                    _ => unreachable!(),
                };
                let store_slot = match proto.ops.get(pc + 3) {
                    Some(&Op::SetReg(d) | &Op::SetRegChecked { slot: d, .. }) => Some(d),
                    _ => None,
                };
                emit_ea_arith(&mut a, &mut cold, &mut vstack, &mut virt_regs, &mut varrs, &mut vobjs, arith_op, lhs, rhs, store_slot, &num_map, &int_regs)?;
            }

            Op::Add | Op::Sub | Op::Mul | Op::Div | Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr | Op::UShr => {
                let sb = vstack.pop()?;
                let sa = vstack.pop()?;
                let lhs = ea_slot_to_op(sa)?;
                let rhs = ea_slot_to_op(sb)?;
                emit_ea_arith(&mut a, &mut cold, &mut vstack, &mut virt_regs, &mut varrs, &mut vobjs, op, lhs, rhs, None, &num_map, &int_regs)?;
            }

            Op::Neg => {
                let top = vstack.pop()?;
                let dst = next_ea_xmm(&vstack, &virt_regs, &varrs, &vobjs)?;
                let x = ea_slot_to_xmm(&mut a, top, dst)?;
                a.movsd_xx(dst, x);
                a.xorpd_x_label(dst, c_neg_mask);
                vstack.push(EaSlot::Num(dst));
            }
            Op::Inc => {
                let top = vstack.pop()?;
                emit_ea_arith(&mut a, &mut cold, &mut vstack, &mut virt_regs, &mut varrs, &mut vobjs, Op::Add, ea_slot_to_op(top)?, EaOp::Imm(1), None, &num_map, &int_regs)?;
            }
            Op::Dec => {
                let top = vstack.pop()?;
                emit_ea_arith(&mut a, &mut cold, &mut vstack, &mut virt_regs, &mut varrs, &mut vobjs, Op::Sub, ea_slot_to_op(top)?, EaOp::Imm(1), None, &num_map, &int_regs)?;
            }
            Op::BitNot => {
                let top = vstack.pop()?;
                let dst_g = next_ea_gpr(&vstack, &virt_regs, &varrs, &vobjs);
                match top {
                    EaSlot::Gpr(g, _) => {
                        a.mov32_rr(Reg::Rax, g);
                        a.not32_r(Reg::Rax);
                    }
                    EaSlot::ConstInt(imm) => {
                        vstack.push(EaSlot::ConstInt(!imm));
                        continue;
                    }
                    EaSlot::Num(x) => {
                        emit_ea_to_int32(&mut a, &mut cold, Reg::Rax, x);
                        a.not32_r(Reg::Rax);
                    }
                    _ => return None,
                }
                if let Some(dg) = dst_g {
                    a.movsxd_rr(dg, Reg::Rax);
                    vstack.push(EaSlot::Gpr(dg, IntRange::I32));
                } else {
                    let dx = next_ea_xmm(&vstack, &virt_regs, &varrs, &vobjs)?;
                    a.cvtsi2sd32(dx, Reg::Rax);
                    vstack.push(EaSlot::Num(dx));
                }
            }

            Op::Loop(t) => {
                if t as usize != header_pc || !vstack.is_empty() {
                    return None;
                }
                let sp = a.label();
                if let Some(rtick) = tick_reg {
                    a.sub_r_imm32(rtick, 1);
                    a.jcc(Cond::Le, sp);
                } else {
                    a.mov32_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_TICK));
                    a.sub_r_imm32(Reg::Rax, 1);
                    a.mov32_mr(Mem::Base(R_CTX, CTX_OFF_TICK), Reg::Rax);
                    a.jcc(Cond::Le, sp);
                }
                a.jmp(header_lbl);
                cold.push(EaCold::Safepoint { label: sp, header: header_lbl, pc: header_pc });
            }

            _ => return None,
        }
    }

    // 4. Shared epilogue & pre-header miss
    a.bind(epilogue);
    for (i, &x) in NUM_REG_POOL.iter().enumerate() {
        a.movdqu_xm(x, Mem::Base(Reg::Rsp, XMM_SAVE_OFF + (i as i32) * 16));
    }
    a.add_r_imm32(Reg::Rsp, OPT_FRAME_BYTES);
    for &r in OPT_SAVED_GPRS.iter().rev() {
        a.pop(r);
    }
    a.ret();

    a.bind(pre_miss);
    a.mov_m32_imm32(Mem::Base(R_CTX, CTX_OFF_EXIT_KIND), EXIT_BAILOUT);
    a.mov_r_imm64(Reg::Rax, header_pc as u64);
    a.mov_mr(Mem::Base(R_CTX, CTX_OFF_EXIT_PC), Reg::Rax);
    a.jmp(epilogue);

    // 5. Cold Exit / Safepoint / ToInt32 stubs
    let emit_box_regs = |a: &mut Asm| {
        if let Some(rtick) = tick_reg {
            a.mov32_mr(Mem::Base(R_CTX, CTX_OFF_TICK), rtick);
        }
        a.mov_rm(Reg::Rcx, Mem::Base(R_CTX, CTX_OFF_REGS_PTR));
        for &(r, xmm) in &num_map {
            let off = (r as i32) * VALUE_SIZE;
            a.movsd_x_label(XMM_TMP1, c_tag_num);
            a.punpcklqdq(XMM_TMP1, xmm);
            a.movdqu_mx(Mem::Base(Reg::Rcx, off), XMM_TMP1);
        }
        for ir in &int_regs {
            let off = (ir.reg_slot as i32) * VALUE_SIZE;
            a.cvtsi2sd64(XMM_TMP2, ir.gpr);
            a.movsd_x_label(XMM_TMP1, c_tag_num);
            a.punpcklqdq(XMM_TMP1, XMM_TMP2);
            a.movdqu_mx(Mem::Base(Reg::Rcx, off), XMM_TMP1);
        }
    };

    for stub in cold {
        match stub {
            EaCold::Exit { label, pc } => {
                a.bind(label);
                emit_box_regs(&mut a);
                a.mov_m32_imm32(Mem::Base(R_CTX, CTX_OFF_EXIT_KIND), EXIT_BAILOUT);
                a.mov_r_imm64(Reg::Rax, pc as u64);
                a.mov_mr(Mem::Base(R_CTX, CTX_OFF_EXIT_PC), Reg::Rax);
                a.jmp(epilogue);
            }
            EaCold::Safepoint { label, header, pc } => {
                a.bind(label);
                emit_box_regs(&mut a);
                a.mov_rr(C_ARG_REGS[0], R_CTX);
                a.mov_r_imm64(C_ARG_REGS[1], pc as u64);
                a.mov_r_imm64(Reg::Rax, jit_safepoint as *const () as usize as u64);
                a.call_r(Reg::Rax);
                a.test32_rr(Reg::Rax, Reg::Rax);
                a.jcc(Cond::Ne, epilogue);
                let counter_oob = a.label();
                let mut has_counters = false;
                for ir in &int_regs {
                    if ir.kind == IntRegKind::Counter {
                        has_counters = true;
                        a.mov_rr(Reg::Rax, ir.gpr);
                        a.add_r_imm32(Reg::Rax, 1 << 30);
                        a.shr_r_imm8(Reg::Rax, 31);
                        a.test_rr(Reg::Rax, Reg::Rax);
                        a.jcc(Cond::Ne, counter_oob);
                    }
                }
                let keep_tick = a.label();
                a.cmp_m32_imm32(Mem::Base(R_CTX, CTX_OFF_HAS_STEPS), 0);
                a.jcc(Cond::Ne, keep_tick);
                a.mov_m32_imm32(Mem::Base(R_CTX, CTX_OFF_TICK), OPT_TICK_BATCH);
                a.bind(keep_tick);
                if has_counters {
                    a.cmp_m32_imm32(Mem::Base(R_CTX, CTX_OFF_TICK), OPT_TICK_BATCH);
                    a.jcc(Cond::G, counter_oob);
                }
                if let Some(rtick) = tick_reg {
                    a.movsxd_rm(rtick, Mem::Base(R_CTX, CTX_OFF_TICK));
                }
                a.mov_rm(Reg::Rcx, Mem::Base(R_CTX, CTX_OFF_REGS_PTR));
                for &(r, xmm) in &num_map {
                    let off = (r as i32) * VALUE_SIZE;
                    a.movsd_xm(xmm, Mem::Base(Reg::Rcx, off + VAL_OFF_NUM));
                }
                a.jmp(header);
                if has_counters {
                    a.bind(counter_oob);
                    a.mov_m32_imm32(Mem::Base(R_CTX, CTX_OFF_EXIT_KIND), EXIT_BAILOUT);
                    a.mov_r_imm64(Reg::Rax, pc as u64);
                    a.mov_mr(Mem::Base(R_CTX, CTX_OFF_EXIT_PC), Reg::Rax);
                    a.jmp(epilogue);
                }
            }
            EaCold::ToInt32 { label, resume, src, dst } => {
                a.bind(label);
                a.push(Reg::R8);
                a.push(Reg::R9);
                a.push(Reg::R11);
                a.push(Reg::Rdx);
                a.sub_r_imm32(Reg::Rsp, 128);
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
                a.add_r_imm32(Reg::Rsp, 128);
                a.pop(Reg::Rdx);
                a.pop(Reg::R11);
                a.pop(Reg::R9);
                a.pop(Reg::R8);
                if dst != Reg::Rax {
                    a.mov32_rr(dst, Reg::Rax);
                }
                a.jmp(resume);
            }
            EaCold::ToUint32 { label, resume, src, dst } => {
                a.bind(label);
                a.push(Reg::R8);
                a.push(Reg::R9);
                a.push(Reg::R11);
                a.push(Reg::Rdx);
                a.sub_r_imm32(Reg::Rsp, 128);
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
                a.add_r_imm32(Reg::Rsp, 128);
                a.pop(Reg::Rdx);
                a.pop(Reg::R11);
                a.pop(Reg::R9);
                a.pop(Reg::R8);
                if dst != Reg::Rax {
                    a.mov32_rr(dst, Reg::Rax);
                }
                a.jmp(resume);
            }
        }
    }

    let code = a.finish()?;
    if crate::jit::config().debug {
        eprintln!(
            "[jit-opt-ea] compiled Tier-2A EA loop pc {}..={} ({} ctors) -> {} bytes",
            header_pc,
            back_pc,
            ctors.len(),
            code.len()
        );
    }
    Some(OptLoop { header_pc: header_pc as u32, back_pc: back_pc as u32, code })
}

/// Walks active pcs in `header_pc..=back_pc`, skipping dead `catch` blocks after `PopHandler; Jump(after_catch)`.
fn collect_ea_active_pcs(proto: &FuncProto, header_pc: usize, back_pc: usize) -> Option<Vec<usize>> {
    let mut active = Vec::new();
    let mut pc = header_pc;
    let mut catch_stack: Vec<usize> = Vec::new();
    while pc <= back_pc {
        let op = proto.ops[pc];
        active.push(pc);
        let step = match op {
            Op::PushCatch(catch_u32) => {
                let c = catch_u32 as usize;
                if c <= pc || c > back_pc {
                    return None;
                }
                catch_stack.push(c);
                1
            }
            Op::PopHandler => {
                let catch_pc = catch_stack.pop()?;
                let Some(Op::Jump(after_u32)) = proto.ops.get(pc + 1) else { return None };
                let after = *after_u32 as usize;
                if pc + 2 != catch_pc || after <= catch_pc || after > back_pc {
                    return None;
                }
                active.push(pc + 1);
                pc = after;
                continue;
            }
            Op::CmpRR { .. } | Op::CmpRI { .. } | Op::CmpRK { .. } => {
                if matches!(proto.ops.get(pc + 3), Some(Op::JumpIfNotCmp { .. })) { 4 } else { return None }
            }
            Op::CmpTR { .. } | Op::CmpTI { .. } | Op::CmpTK { .. } => {
                if matches!(proto.ops.get(pc + 2), Some(Op::JumpIfNotCmp { .. })) { 3 } else { return None }
            }
            Op::ArithRR { .. } | Op::ArithRI { .. } | Op::ArithRK { .. } => {
                if !proto.ops.get(pc + 3).is_some_and(|o| is_fast_arith(*o)) {
                    return None;
                }
                if matches!(proto.ops.get(pc + 4), Some(Op::SetReg(_) | Op::SetRegChecked { .. })) { 5 } else { 4 }
            }
            Op::ArithTR { .. } | Op::ArithTI { .. } | Op::ArithTK { .. } => {
                if !proto.ops.get(pc + 2).is_some_and(|o| is_fast_arith(*o)) {
                    return None;
                }
                if matches!(proto.ops.get(pc + 3), Some(Op::SetReg(_) | Op::SetRegChecked { .. })) { 4 } else { 3 }
            }
            Op::Nop
            | Op::Int(_)
            | Op::Const(_)
            | Op::Pop
            | Op::Dup
            | Op::ClearRegs { .. }
            | Op::GetReg(_)
            | Op::GetRegChecked { .. }
            | Op::SetReg(_)
            | Op::SetRegChecked { .. }
            | Op::IncReg { .. }
            | Op::DecReg { .. }
            | Op::GetLocal { hops: 0, .. }
            | Op::GetLocalChecked { hops: 0, .. }
            | Op::NewArray
            | Op::ArrayPush
            | Op::NewObjectShape(_)
            | Op::New(_)
            | Op::Undef
            | Op::Call(_)
            | Op::GetRegProp { .. }
            | Op::GetRegCheckedProp { .. }
            | Op::GetProp(_)
            | Op::GetElem
            | Op::Add
            | Op::Sub
            | Op::Mul
            | Op::Div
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
            | Op::JumpIfNotCmp { .. }
            | Op::Loop(_) => 1,
            _ => return None,
        };
        pc += step;
    }
    if pc != back_pc + 1 || !catch_stack.is_empty() {
        return None;
    }
    Some(active)
}

/// Inspects a live JS class/constructor object to see if it is a pure own-field initializer
/// with optional pure numeric getters on its `.prototype`.
fn analyze_pure_ctor(rt: &Runtime, source: CtorSource, ctor_id: ObjId) -> Option<PureCtorInfo> {
    let ctor_obj = rt.heap.get(ctor_id);
    if ctor_obj.has_host_hooks {
        return None;
    }
    let Kind::Closure(cl) = &ctor_obj.kind else { return None };
    if cl.lazy_proto || !cl.fields().is_empty() || cl.proto.is_async || cl.proto.is_generator {
        return None;
    }
    if !matches!(cl.proto.kind, FuncKind::Normal | FuncKind::ClassCtor) {
        return None;
    }
    let ctor_shape = ctor_obj.props.shaped_token();
    if ctor_shape == 0 {
        return None;
    }
    let ctor_proto_slot = ctor_obj.props.shape.as_ref()?.keys().iter().position(|k| *k == PropKey::Atom(atoms::PROTOTYPE))? as u32;
    let proto_id = match &ctor_obj.props.slot(ctor_proto_slot as usize)?.slot {
        Slot::Data(Value::Object(pid)) => *pid,
        _ => return None,
    };
    let proto_obj = rt.heap.get(proto_id);
    if proto_obj.has_host_hooks {
        return None;
    }
    let proto_shape = proto_obj.props.shaped_token();
    if proto_shape == 0 {
        return None;
    }
    let parent_proto = if let Some(pp_id) = proto_obj.proto {
        let pp = rt.heap.get(pp_id);
        if pp.has_host_hooks {
            return None;
        }
        let pps = pp.props.shaped_token();
        if pps != 0 {
            Some(ParentProtoGuard::Shaped(pp_id, pps))
        } else if let Some(d) = &pp.props.dict {
            Some(ParentProtoGuard::Dict(pp_id, d.token))
        } else {
            return None;
        }
    } else {
        None
    };

    // Parse constructor body: pure sequence of `this.<field> = <arg | const>;` ending in `Undef; Return` / `LoadThis; Return`.
    let cp = &cl.proto;
    if cp.ops.len() > 64 {
        return None;
    }
    #[derive(Clone)]
    enum CVal {
        This,
        Expr(CtorFieldExpr),
    }
    let mut cstack: Vec<CVal> = Vec::new();
    let mut cregs: Vec<Option<CtorFieldExpr>> = vec![None; cp.nregs as usize];
    let mut clocals: Vec<Option<CtorFieldExpr>> = vec![None; cp.nslots as usize];
    let mut max_arg: Option<u32> = None;
    let mut fields: Vec<(Atom, CtorFieldExpr)> = Vec::new();
    let mut pc = 0usize;
    let mut returned = false;
    while pc < cp.ops.len() {
        match cp.ops[pc] {
            Op::Nop | Op::ClearRegs { .. } | Op::Pop => {
                if matches!(cp.ops[pc], Op::Pop) {
                    cstack.pop()?;
                }
            }
            Op::LoadArg(k) => {
                max_arg = Some(max_arg.map_or(k, |m| m.max(k)));
                cstack.push(CVal::Expr(CtorFieldExpr::Arg(k)));
            }
            Op::LoadThis => cstack.push(CVal::This),
            Op::Int(i) => cstack.push(CVal::Expr(CtorFieldExpr::ConstInt(i))),
            Op::Const(k) => {
                let Value::Number(v) = *cp.consts.get(k as usize)? else { return None };
                cstack.push(CVal::Expr(CtorFieldExpr::ConstF64(v)));
            }
            Op::SetReg(r) | Op::SetRegChecked { slot: r, .. } => {
                let CVal::Expr(e) = cstack.pop()? else { return None };
                *cregs.get_mut(r as usize)? = Some(e);
            }
            Op::GetReg(r) | Op::GetRegChecked { slot: r, .. } => {
                let e = cregs.get(r as usize)?.clone()?;
                cstack.push(CVal::Expr(e));
            }
            Op::SetLocal { hops: 0, slot } | Op::SetLocalChecked { hops: 0, slot, .. } => {
                let CVal::Expr(e) = cstack.pop()? else { return None };
                *clocals.get_mut(slot as usize)? = Some(e);
            }
            Op::GetLocal { hops: 0, slot } | Op::GetLocalChecked { hops: 0, slot, .. } => {
                let e = clocals.get(slot as usize)?.clone()?;
                cstack.push(CVal::Expr(e));
            }
            Op::SetPropPop(ic) | Op::SetProp(ic) => {
                let keep = matches!(cp.ops[pc], Op::SetProp(_));
                let CVal::Expr(e) = cstack.pop()? else { return None };
                let CVal::This = cstack.pop()? else { return None };
                let name = cp.ics.get(ic as usize)?.name;
                // Ensure neither `P.prototype` nor its parent has this key (no inherited setter!).
                if prop_map_has_atom(&proto_obj.props, name) {
                    return None;
                }
                if let Some(pg) = parent_proto {
                    let pp_id = match pg {
                        ParentProtoGuard::Shaped(id, _) | ParentProtoGuard::Dict(id, _) => id,
                    };
                    if prop_map_has_atom(&rt.heap.get(pp_id).props, name) {
                        return None;
                    }
                }
                if keep {
                    cstack.push(CVal::Expr(e.clone()));
                }
                if let Some(existing) = fields.iter_mut().find(|(n, _)| *n == name) {
                    existing.1 = e;
                } else {
                    fields.push((name, e));
                }
            }
            Op::Undef => {
                if matches!(cp.ops.get(pc + 1), Some(Op::Return)) && cstack.is_empty() {
                    returned = true;
                    break;
                }
                return None;
            }
            Op::Return => {
                if matches!(cstack.pop(), Some(CVal::This)) && cstack.is_empty() {
                    returned = true;
                    break;
                }
                return None;
            }
            _ => return None,
        }
        pc += 1;
    }
    if !returned || fields.is_empty() {
        return None;
    }
    let argc = max_arg.map_or(0, |m| m + 1);
    if argc > 4 {
        return None;
    }

    // Collect pure numeric prototype getters on `P.prototype`.
    let mut getters = Vec::new();
    if let Some(shape) = &proto_obj.props.shape {
        for (slot_idx, key) in shape.keys().iter().enumerate() {
            let PropKey::Atom(name) = *key else { continue };
            if let Some(prop) = proto_obj.props.vals.get(slot_idx) {
                if let Slot::Accessor { get: Some(gid), .. } = prop.slot {
                    if let Kind::Closure(gcl) = &rt.heap.get(gid).kind {
                        if !gcl.proto.is_async && !gcl.proto.is_generator && gcl.proto.ops.len() <= 32 {
                            getters.push(PureGetterInfo {
                                name,
                                proto_slot: slot_idx as u32,
                                getter_id: gid,
                                proto: gcl.proto.clone(),
                            });
                        }
                    }
                }
            }
        }
    }

    Some(PureCtorInfo {
        source,
        ctor_id,
        ctor_shape,
        ctor_proto_slot,
        proto_id,
        proto_shape,
        parent_proto,
        argc,
        fields,
        getters,
    })
}

fn prop_map_has_atom(pm: &PropMap, name: Atom) -> bool {
    if let Some(d) = &pm.dict {
        d.entries.iter().any(|e| matches!(e, Some((k, _)) if *k == PropKey::Atom(name)))
    } else if let Some(s) = &pm.shape {
        s.keys().contains(&PropKey::Atom(name))
    } else {
        false
    }
}

/// Resolves `GetProp(name)` on a `VirtObj`: either reads an own field directly, or inlines
/// a pure numeric getter from `P.prototype` directly onto `vstack`!
#[allow(clippy::too_many_arguments)]
fn emit_vobj_get_prop(
    a: &mut Asm,
    cold: &mut Vec<EaCold>,
    vstack: &mut Vec<EaSlot>,
    virt_regs: &[(u16, EaSlot)],
    varrs: &[Vec<EaSlot>],
    vobjs: &[VirtObj],
    ctors: &[PureCtorInfo],
    vid: usize,
    name: Atom,
    c_neg_mask: Label,
) -> Option<()> {
    // 1. Own field?
    if let Some(&(_, val)) = vobjs[vid].fields.iter().find(|&&(n, _)| n == name) {
        vstack.push(val);
        return Some(());
    }
    // 2. Pure prototype getter?
    let ci = vobjs[vid].ctor_idx?;
    let getter = ctors[ci].getters.iter().find(|g| g.name == name)?;
    let gp = &getter.proto;

    // Inline pure numeric getter body (with `LoadThis` -> `EaSlot::VObj(vid)`).
    let mut gstack: Vec<EaSlot> = Vec::new();
    let mut pc = 0usize;
    let empty_num: [(u16, Xmm); 0] = [];
    let empty_int: [IntReg; 0] = [];
    let mut dummy_vregs = virt_regs.to_vec();
    let mut dummy_varrs = varrs.to_vec();
    let mut dummy_vobjs = vobjs.to_vec();
    while pc < gp.ops.len() {
        let op = gp.ops[pc];
        match op {
            Op::Nop => pc += 1,
            Op::LoadThis => {
                gstack.push(EaSlot::VObj(vid));
                pc += 1;
            }
            Op::Int(i) => {
                gstack.push(EaSlot::ConstInt(i));
                pc += 1;
            }
            Op::Const(k) => {
                let Value::Number(v) = gp.consts.get(k as usize)? else { return None };
                if let Some(imm) = exact_i32_from_f64(*v) {
                    gstack.push(EaSlot::ConstInt(imm));
                } else {
                    let dst = next_ea_xmm_with(vstack, &gstack, &dummy_vregs, &dummy_varrs, &dummy_vobjs)?;
                    let c = a.const_f64(*v);
                    a.movsd_x_label(dst, c);
                    gstack.push(EaSlot::Num(dst));
                }
                pc += 1;
            }
            Op::GetProp(ic) => {
                let fname = gp.ics.get(ic as usize)?.name;
                let EaSlot::VObj(obj_id) = gstack.pop()? else { return None };
                let &(_, fval) = vobjs[obj_id].fields.iter().find(|&&(n, _)| n == fname)?;
                gstack.push(fval);
                pc += 1;
            }
            Op::ArithTI { imm } => {
                let aop = *gp.ops.get(pc + 2)?;
                if !is_fast_arith(aop) {
                    return None;
                }
                let lhs = ea_slot_to_op(gstack.pop()?)?;
                // Keep outer `vstack` slots protected while emitting into `gstack`!
                let mut combined = vstack.clone();
                combined.extend_from_slice(&gstack);
                let orig_len = vstack.len();
                emit_ea_arith(
                    a,
                    cold,
                    &mut combined,
                    &mut dummy_vregs,
                    &mut dummy_varrs,
                    &mut dummy_vobjs,
                    aop,
                    lhs,
                    EaOp::Imm(imm),
                    None,
                    &empty_num,
                    &empty_int,
                )?;
                gstack = combined.split_off(orig_len);
                pc += 3;
            }
            Op::ArithTK { k } => {
                let aop = *gp.ops.get(pc + 2)?;
                if !is_fast_arith(aop) {
                    return None;
                }
                let Value::Number(v) = gp.consts.get(k as usize)? else { return None };
                let rhs = if let Some(imm) = exact_i32_from_f64(*v) { EaOp::Imm(imm) } else { EaOp::F64(*v) };
                let lhs = ea_slot_to_op(gstack.pop()?)?;
                let mut combined = vstack.clone();
                combined.extend_from_slice(&gstack);
                let orig_len = vstack.len();
                emit_ea_arith(
                    a,
                    cold,
                    &mut combined,
                    &mut dummy_vregs,
                    &mut dummy_varrs,
                    &mut dummy_vobjs,
                    aop,
                    lhs,
                    rhs,
                    None,
                    &empty_num,
                    &empty_int,
                )?;
                gstack = combined.split_off(orig_len);
                pc += 3;
            }
            Op::Add | Op::Sub | Op::Mul | Op::Div | Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr | Op::UShr => {
                let rhs = ea_slot_to_op(gstack.pop()?)?;
                let lhs = ea_slot_to_op(gstack.pop()?)?;
                let mut combined = vstack.clone();
                combined.extend_from_slice(&gstack);
                let orig_len = vstack.len();
                emit_ea_arith(
                    a,
                    cold,
                    &mut combined,
                    &mut dummy_vregs,
                    &mut dummy_varrs,
                    &mut dummy_vobjs,
                    op,
                    lhs,
                    rhs,
                    None,
                    &empty_num,
                    &empty_int,
                )?;
                gstack = combined.split_off(orig_len);
                pc += 1;
            }
            Op::Neg => {
                let top = gstack.pop()?;
                let dst = next_ea_xmm_with(vstack, &gstack, &dummy_vregs, &dummy_varrs, &dummy_vobjs)?;
                let x = ea_slot_to_xmm(a, top, dst)?;
                a.movsd_xx(dst, x);
                a.xorpd_x_label(dst, c_neg_mask);
                gstack.push(EaSlot::Num(dst));
                pc += 1;
            }
            Op::Return => {
                if gstack.len() != 1 {
                    return None;
                }
                vstack.push(gstack.pop()?);
                return Some(());
            }
            _ => return None,
        }
    }
    None
}

fn reg_is_read_outside_loop(proto: &FuncProto, slot: u16, header_pc: usize, back_pc: usize) -> bool {
    for (pc, &op) in proto.ops.iter().enumerate() {
        if pc >= header_pc && pc <= back_pc {
            continue;
        }
        let reads = match op {
            Op::GetReg(s)
            | Op::GetRegChecked { slot: s, .. }
            | Op::GetRegProp { slot: s, .. }
            | Op::GetRegCheckedProp { slot: s, .. }
            | Op::IncReg { slot: s, .. }
            | Op::DecReg { slot: s, .. } => s == slot,
            Op::CmpRR { a, b } | Op::ArithRR { a, b } => a == slot || b == slot,
            Op::CmpRI { a, .. } | Op::CmpRK { a, .. } | Op::ArithRI { a, .. } | Op::ArithRK { a, .. } => a == slot,
            Op::CmpTR { b } | Op::ArithTR { b } => b == slot,
            _ => false,
        };
        if reads {
            return true;
        }
    }
    false
}

/// Inspects a live JS function object to see if it is a pure 1-upvalue numeric closure factory
/// (e.g. `function counter() { var c = 0; return function () { c++; return c; }; }`).
fn analyze_pure_closure_factory(rt: &Runtime, source: CtorSource, factory_id: ObjId) -> Option<PureFactoryInfo> {
    let factory_obj = rt.heap.get(factory_id);
    if factory_obj.has_host_hooks {
        return None;
    }
    let Kind::Closure(cl) = &factory_obj.kind else { return None };
    let fp = &cl.proto;
    if fp.is_async
        || fp.is_generator
        || !fp.eval_scopes.is_empty()
        || !fp.arg_map.is_empty()
        || fp.no_env
        || fp.nslots != 1
        || fp.funcs.len() != 1
        || fp.length > 4
    {
        return None;
    }
    if matches!(fp.kind, FuncKind::ClassCtor) {
        return None;
    }
    let mut fstack: Vec<CtorFieldExpr> = Vec::new();
    let mut fregs: [Option<CtorFieldExpr>; 4] = [None; 4];
    let mut init_expr: Option<CtorFieldExpr> = None;
    let mut closed = false;
    let mut pc = 0usize;
    while pc < fp.ops.len() {
        match fp.ops[pc] {
            Op::Nop | Op::ClearRegs { .. } => pc += 1,
            Op::Int(n) => {
                fstack.push(CtorFieldExpr::ConstInt(n));
                pc += 1;
            }
            Op::Const(k) => {
                let Value::Number(v) = fp.consts.get(k as usize)? else { return None };
                fstack.push(CtorFieldExpr::ConstF64(*v));
                pc += 1;
            }
            Op::LoadArg(a) if a < fp.length => {
                fstack.push(CtorFieldExpr::Arg(a));
                pc += 1;
            }
            Op::SetReg(r) | Op::SetRegChecked { slot: r, .. } if (r as usize) < fregs.len() => {
                fregs[r as usize] = Some(fstack.pop()?);
                pc += 1;
            }
            Op::GetReg(r) | Op::GetRegChecked { slot: r, .. } if (r as usize) < fregs.len() => {
                fstack.push(fregs[r as usize]?);
                pc += 1;
            }
            Op::Dup => {
                fstack.push(*fstack.last()?);
                pc += 1;
            }
            Op::Pop => {
                fstack.pop()?;
                pc += 1;
            }
            Op::SetLocal { hops: 0, slot: 0 } | Op::SetLocalChecked { hops: 0, slot: 0, .. } => {
                init_expr = Some(fstack.pop()?);
                pc += 1;
            }
            Op::Closure(0) => {
                if !fstack.is_empty() || init_expr.is_none() || !matches!(fp.ops.get(pc + 1), Some(Op::Return)) {
                    return None;
                }
                closed = true;
                break;
            }
            _ => return None,
        }
    }
    if !closed {
        return None;
    }
    let inner = &fp.funcs[0];
    if inner.is_async
        || inner.is_generator
        || !inner.eval_scopes.is_empty()
        || !inner.arg_map.is_empty()
        || !inner.no_env
        || inner.nslots != 0
        || inner.length > 4
    {
        return None;
    }
    // Validate inner closure body: straight-line pure numeric operations on local(0, 0) ending in Return.
    let mut depth = 0usize;
    let mut saw_ret = false;
    let mut ipc = 0usize;
    while ipc < inner.ops.len() {
        match inner.ops[ipc] {
            Op::Nop => ipc += 1,
            Op::IncLocal { hops: 0, slot: 0, .. } | Op::DecLocal { hops: 0, slot: 0, .. } => ipc += 1,
            Op::GetLocal { hops: 0, slot: 0 } | Op::GetLocalChecked { hops: 0, slot: 0, .. } => {
                depth += 1;
                ipc += 1;
            }
            Op::SetLocal { hops: 0, slot: 0 } | Op::SetLocalChecked { hops: 0, slot: 0, .. } => {
                if depth == 0 {
                    return None;
                }
                depth -= 1;
                ipc += 1;
            }
            Op::LoadArg(a) if a < inner.length => {
                depth += 1;
                ipc += 1;
            }
            Op::Int(_) => {
                depth += 1;
                ipc += 1;
            }
            Op::Const(k) => {
                if !matches!(inner.consts.get(k as usize), Some(Value::Number(_))) {
                    return None;
                }
                depth += 1;
                ipc += 1;
            }
            Op::Dup => {
                if depth == 0 {
                    return None;
                }
                depth += 1;
                ipc += 1;
            }
            Op::Pop => {
                if depth == 0 {
                    return None;
                }
                depth -= 1;
                ipc += 1;
            }
            Op::ToNumeric | Op::Inc | Op::Dec | Op::Neg | Op::BitNot => {
                if depth == 0 {
                    return None;
                }
                ipc += 1;
            }
            Op::Add
            | Op::Sub
            | Op::Mul
            | Op::Div
            | Op::BitAnd
            | Op::BitOr
            | Op::BitXor
            | Op::Shl
            | Op::Shr
            | Op::UShr => {
                if depth < 2 {
                    return None;
                }
                depth -= 1;
                ipc += 1;
            }
            Op::Return => {
                if depth != 1 {
                    return None;
                }
                saw_ret = true;
                break;
            }
            _ => return None,
        }
    }
    if !saw_ret {
        return None;
    }
    Some(PureFactoryInfo {
        source,
        factory_id,
        argc: fp.length,
        init_expr: init_expr?,
        inner_proto: inner.clone(),
        inner_argc: inner.length,
    })
}

/// Inlines a call to a scalar-replaced 1-upvalue virtual closure `vobjs[vid]`.
#[allow(clippy::too_many_arguments)]
fn emit_vclosure_call(
    a: &mut Asm,
    cold: &mut Vec<EaCold>,
    vstack: &mut Vec<EaSlot>,
    virt_regs: &[(u16, EaSlot)],
    varrs: &[Vec<EaSlot>],
    vobjs: &[VirtObj],
    factories: &[PureFactoryInfo],
    vid: usize,
    args: &[EaSlot],
    c_one: Label,
    c_neg_mask: Label,
) -> Option<()> {
    let fi = vobjs[vid].ctor_idx?;
    let EaSlot::Num(cell_xmm) = vobjs[vid].fields.first()?.1 else { return None };
    let inner = &factories[fi].inner_proto;
    let mut istack: Vec<EaSlot> = Vec::new();
    let empty_num: [(u16, Xmm); 0] = [];
    let empty_int: [IntReg; 0] = [];
    let mut dummy_vregs = virt_regs.to_vec();
    let mut dummy_varrs = varrs.to_vec();
    let mut dummy_vobjs = vobjs.to_vec();
    let mut ipc = 0usize;
    while ipc < inner.ops.len() {
        let op = inner.ops[ipc];
        match op {
            Op::Nop | Op::ToNumeric => ipc += 1,
            Op::IncLocal { hops: 0, slot: 0, .. } => {
                a.addsd_x_label(cell_xmm, c_one);
                ipc += 1;
            }
            Op::DecLocal { hops: 0, slot: 0, .. } => {
                a.movsd_x_label(XMM_TMP1, c_one);
                a.subsd_xx(cell_xmm, XMM_TMP1);
                ipc += 1;
            }
            Op::GetLocal { hops: 0, slot: 0 } | Op::GetLocalChecked { hops: 0, slot: 0, .. } => {
                let dst = next_ea_xmm_with(vstack, &istack, &dummy_vregs, &dummy_varrs, &dummy_vobjs)?;
                a.movsd_xx(dst, cell_xmm);
                istack.push(EaSlot::Num(dst));
                ipc += 1;
            }
            Op::SetLocal { hops: 0, slot: 0 } | Op::SetLocalChecked { hops: 0, slot: 0, .. } => {
                match istack.pop()? {
                    EaSlot::Num(x) => a.movsd_xx(cell_xmm, x),
                    EaSlot::Gpr(g, _) => a.cvtsi2sd64(cell_xmm, g),
                    EaSlot::ConstInt(imm) => {
                        let c = a.const_f64(imm as f64);
                        a.movsd_x_label(cell_xmm, c);
                    }
                    _ => return None,
                }
                ipc += 1;
            }
            Op::LoadArg(k) => {
                let arg_slot = *args.get(k as usize)?;
                match arg_slot {
                    EaSlot::Num(x) => {
                        let dst = next_ea_xmm_with(vstack, &istack, &dummy_vregs, &dummy_varrs, &dummy_vobjs)?;
                        a.movsd_xx(dst, x);
                        istack.push(EaSlot::Num(dst));
                    }
                    other => istack.push(other),
                }
                ipc += 1;
            }
            Op::Int(n) => {
                istack.push(EaSlot::ConstInt(n));
                ipc += 1;
            }
            Op::Const(k) => {
                let Value::Number(v) = inner.consts.get(k as usize)? else { return None };
                if let Some(imm) = exact_i32_from_f64(*v) {
                    istack.push(EaSlot::ConstInt(imm));
                } else {
                    let dst = next_ea_xmm_with(vstack, &istack, &dummy_vregs, &dummy_varrs, &dummy_vobjs)?;
                    let c = a.const_f64(*v);
                    a.movsd_x_label(dst, c);
                    istack.push(EaSlot::Num(dst));
                }
                ipc += 1;
            }
            Op::Dup => {
                match *istack.last()? {
                    EaSlot::Num(x) => {
                        let dst = next_ea_xmm_with(vstack, &istack, &dummy_vregs, &dummy_varrs, &dummy_vobjs)?;
                        a.movsd_xx(dst, x);
                        istack.push(EaSlot::Num(dst));
                    }
                    other => istack.push(other),
                }
                ipc += 1;
            }
            Op::Pop => {
                istack.pop()?;
                ipc += 1;
            }
            Op::Inc | Op::Dec => {
                let v = istack.pop()?;
                let dst = match v {
                    EaSlot::Num(x) => x,
                    EaSlot::Gpr(g, _) => {
                        let d = next_ea_xmm_with(vstack, &istack, &dummy_vregs, &dummy_varrs, &dummy_vobjs)?;
                        a.cvtsi2sd64(d, g);
                        d
                    }
                    EaSlot::ConstInt(imm) => {
                        let d = next_ea_xmm_with(vstack, &istack, &dummy_vregs, &dummy_varrs, &dummy_vobjs)?;
                        let c = a.const_f64(imm as f64);
                        a.movsd_x_label(d, c);
                        d
                    }
                    _ => return None,
                };
                if matches!(op, Op::Inc) {
                    a.addsd_x_label(dst, c_one);
                } else {
                    a.movsd_x_label(XMM_TMP1, c_one);
                    a.subsd_xx(dst, XMM_TMP1);
                }
                istack.push(EaSlot::Num(dst));
                ipc += 1;
            }
            Op::Neg => {
                let v = istack.pop()?;
                let dst = match v {
                    EaSlot::Num(x) => x,
                    EaSlot::Gpr(g, _) => {
                        let d = next_ea_xmm_with(vstack, &istack, &dummy_vregs, &dummy_varrs, &dummy_vobjs)?;
                        a.cvtsi2sd64(d, g);
                        d
                    }
                    EaSlot::ConstInt(imm) => {
                        let d = next_ea_xmm_with(vstack, &istack, &dummy_vregs, &dummy_varrs, &dummy_vobjs)?;
                        let c = a.const_f64(imm as f64);
                        a.movsd_x_label(d, c);
                        d
                    }
                    _ => return None,
                };
                a.xorpd_x_label(dst, c_neg_mask);
                istack.push(EaSlot::Num(dst));
                ipc += 1;
            }
            Op::BitNot => {
                let v = istack.pop()?;
                let src = ea_slot_to_xmm(a, v, XMM_TMP1)?;
                emit_ea_to_int32(a, cold, Reg::Rax, src);
                a.not32_r(Reg::Rax);
                let dst = next_ea_xmm_with(vstack, &istack, &dummy_vregs, &dummy_varrs, &dummy_vobjs)?;
                a.cvtsi2sd32(dst, Reg::Rax);
                istack.push(EaSlot::Num(dst));
                ipc += 1;
            }
            Op::Add
            | Op::Sub
            | Op::Mul
            | Op::Div
            | Op::BitAnd
            | Op::BitOr
            | Op::BitXor
            | Op::Shl
            | Op::Shr
            | Op::UShr => {
                let rhs = ea_slot_to_op(istack.pop()?)?;
                let lhs = ea_slot_to_op(istack.pop()?)?;
                let mut combined = vstack.clone();
                combined.extend_from_slice(&istack);
                let orig_len = vstack.len();
                emit_ea_arith(
                    a,
                    cold,
                    &mut combined,
                    &mut dummy_vregs,
                    &mut dummy_varrs,
                    &mut dummy_vobjs,
                    op,
                    lhs,
                    rhs,
                    None,
                    &empty_num,
                    &empty_int,
                )?;
                istack = combined.split_off(orig_len);
                ipc += 1;
            }
            Op::Return => {
                let ret = istack.pop()?;
                vstack.push(ret);
                return Some(());
            }
            _ => return None,
        }
    }
    None
}

fn slot_uses_xmm(s: EaSlot, x: Xmm, varrs: &[Vec<EaSlot>], vobjs: &[VirtObj]) -> bool {
    match s {
        EaSlot::Num(vx) => vx == x,
        EaSlot::VArr(id) => varrs[id].iter().any(|&e| slot_uses_xmm(e, x, varrs, vobjs)),
        EaSlot::VObj(id) | EaSlot::VClosure(id) => vobjs[id].fields.iter().any(|&(_, e)| slot_uses_xmm(e, x, varrs, vobjs)),
        _ => false,
    }
}

fn slot_uses_gpr(s: EaSlot, g: Reg, varrs: &[Vec<EaSlot>], vobjs: &[VirtObj]) -> bool {
    match s {
        EaSlot::Gpr(vg, _) => vg == g,
        EaSlot::VArr(id) => varrs[id].iter().any(|&e| slot_uses_gpr(e, g, varrs, vobjs)),
        EaSlot::VObj(id) | EaSlot::VClosure(id) => vobjs[id].fields.iter().any(|&(_, e)| slot_uses_gpr(e, g, varrs, vobjs)),
        _ => false,
    }
}

fn next_ea_xmm(vs: &[EaSlot], vregs: &[(u16, EaSlot)], varrs: &[Vec<EaSlot>], vobjs: &[VirtObj]) -> Option<Xmm> {
    VSTACK_XMMS.iter().copied().find(|&x| {
        !vs.iter().any(|&s| slot_uses_xmm(s, x, varrs, vobjs))
            && !vregs.iter().any(|&(_, s)| slot_uses_xmm(s, x, varrs, vobjs))
    })
}

fn next_ea_xmm_with(vs1: &[EaSlot], vs2: &[EaSlot], vregs: &[(u16, EaSlot)], varrs: &[Vec<EaSlot>], vobjs: &[VirtObj]) -> Option<Xmm> {
    VSTACK_XMMS.iter().copied().find(|&x| {
        !vs1.iter().any(|&s| slot_uses_xmm(s, x, varrs, vobjs))
            && !vs2.iter().any(|&s| slot_uses_xmm(s, x, varrs, vobjs))
            && !vregs.iter().any(|&(_, s)| slot_uses_xmm(s, x, varrs, vobjs))
    })
}

fn next_ea_gpr(vs: &[EaSlot], vregs: &[(u16, EaSlot)], varrs: &[Vec<EaSlot>], vobjs: &[VirtObj]) -> Option<Reg> {
    VSTACK_GPRS.iter().copied().find(|&g| {
        !vs.iter().any(|&s| slot_uses_gpr(s, g, varrs, vobjs))
            && !vregs.iter().any(|&(_, s)| slot_uses_gpr(s, g, varrs, vobjs))
    })
}

fn unalias_ea_gpr(
    a: &mut Asm,
    vs: &mut [EaSlot],
    vregs: &mut [(u16, EaSlot)],
    varrs: &mut [Vec<EaSlot>],
    vobjs: &mut [VirtObj],
    target: Reg,
) -> Option<()> {
    let needs = vs.iter().any(|&s| slot_uses_gpr(s, target, varrs, vobjs))
        || vregs.iter().any(|&(_, s)| slot_uses_gpr(s, target, varrs, vobjs));
    if !needs {
        return Some(());
    }
    let replacement = if let Some(scratch) = next_ea_gpr(vs, vregs, varrs, vobjs) {
        a.mov_rr(scratch, target);
        EaSlot::Gpr(scratch, IntRange::I32)
    } else {
        let xmm = next_ea_xmm(vs, vregs, varrs, vobjs)?;
        a.cvtsi2sd64(xmm, target);
        EaSlot::Num(xmm)
    };
    for s in vs.iter_mut() {
        if matches!(*s, EaSlot::Gpr(g, _) if g == target) {
            *s = replacement;
        }
    }
    for (_, s) in vregs.iter_mut() {
        if matches!(*s, EaSlot::Gpr(g, _) if g == target) {
            *s = replacement;
        }
    }
    for arr in varrs.iter_mut() {
        for s in arr.iter_mut() {
            if matches!(*s, EaSlot::Gpr(g, _) if g == target) {
                *s = replacement;
            }
        }
    }
    for obj in vobjs.iter_mut() {
        for (_, s) in obj.fields.iter_mut() {
            if matches!(*s, EaSlot::Gpr(g, _) if g == target) {
                *s = replacement;
            }
        }
    }
    Some(())
}

#[derive(Copy, Clone, Debug)]
enum EaOp {
    Gpr(Reg, IntRange),
    Xmm(Xmm),
    Imm(i32),
    F64(f64),
}

fn ea_slot_to_op(s: EaSlot) -> Option<EaOp> {
    match s {
        EaSlot::Gpr(g, r) => Some(EaOp::Gpr(g, r)),
        EaSlot::Num(x) => Some(EaOp::Xmm(x)),
        EaSlot::ConstInt(i) => Some(EaOp::Imm(i)),
        _ => None,
    }
}

fn ea_slot_to_xmm(a: &mut Asm, s: EaSlot, tmp: Xmm) -> Option<Xmm> {
    match s {
        EaSlot::Num(x) => Some(x),
        EaSlot::Gpr(g, _) => {
            a.cvtsi2sd64(tmp, g);
            Some(tmp)
        }
        EaSlot::ConstInt(i) => {
            let c = a.const_f64(i as f64);
            a.movsd_x_label(tmp, c);
            Some(tmp)
        }
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_ea_arith(
    a: &mut Asm,
    cold: &mut Vec<EaCold>,
    vstack: &mut Vec<EaSlot>,
    vregs: &mut [(u16, EaSlot)],
    varrs: &mut [Vec<EaSlot>],
    vobjs: &mut [VirtObj],
    op: Op,
    lhs: EaOp,
    rhs: EaOp,
    store_slot: Option<u16>,
    num_map: &[(u16, Xmm)],
    int_regs: &[IntReg],
) -> Option<()> {
    let store_int_gpr = store_slot.and_then(|s| int_regs.iter().find(|ir| ir.reg_slot == s).map(|ir| ir.gpr));
    let store_num_xmm = store_slot.and_then(|s| num_map.iter().find(|&&(r, _)| r == s).map(|&(_, x)| x));

    // Constant folding for `(Imm, Imm)`!
    if let (EaOp::Imm(la), EaOp::Imm(rb)) = (lhs, rhs) {
        let folded: Option<i32> = match op {
            Op::Add => la.checked_add(rb),
            Op::Sub => la.checked_sub(rb),
            Op::Mul if (1..=32767).contains(&rb) => la.checked_mul(rb),
            Op::BitOr => Some(la | rb),
            Op::BitAnd => Some(la & rb),
            Op::BitXor => Some(la ^ rb),
            Op::Shl => Some(la.wrapping_shl(rb as u32 & 31)),
            Op::Shr => Some(la.wrapping_shr(rb as u32 & 31)),
            _ => None,
        };
        if let Some(res) = folded {
            if let Some(sg) = store_int_gpr {
                unalias_ea_gpr(a, vstack, vregs, varrs, vobjs, sg)?;
                a.mov_r_imm64(sg, (res as i64) as u64);
            } else if let Some(sx) = store_num_xmm {
                let c = a.const_f64(res as f64);
                a.movsd_x_label(sx, c);
            } else {
                vstack.push(EaSlot::ConstInt(res));
            }
            return Some(());
        }
    }

    // Integer GPR fast path!
    if let EaOp::Gpr(lg, lr) = lhs {
        let res_range = match (op, rhs) {
            (Op::Add | Op::Sub, EaOp::Gpr(_, rr)) => combine_range(lr, rr),
            (Op::Add | Op::Sub, EaOp::Imm(_)) => combine_range(lr, IntRange::I32),
            (Op::Mul, EaOp::Imm(imm)) if lr == IntRange::I32 && (1..=32767).contains(&imm) => Some(IntRange::Safe48),
            (Op::BitOr | Op::BitAnd | Op::BitXor | Op::Shl | Op::Shr, EaOp::Gpr(_, _) | EaOp::Imm(_)) => Some(IntRange::I32),
            _ => None,
        };
        if let Some(rrange) = res_range {
            let (dst_g, push_gpr, store_x) = if let Some(sg) = store_int_gpr {
                unalias_ea_gpr(a, vstack, vregs, varrs, vobjs, sg)?;
                (sg, false, None)
            } else if let Some(sx) = store_num_xmm {
                (Reg::Rax, false, Some(sx))
            } else if let Some(vg) = next_ea_gpr(vstack, vregs, varrs, vobjs) {
                (vg, true, None)
            } else {
                (Reg::Rax, false, None)
            };

            match (op, rhs) {
                (Op::Add, EaOp::Gpr(rg, _)) => {
                    if dst_g == rg && dst_g != lg {
                        a.add_rr(dst_g, lg);
                    } else {
                        a.mov_rr(dst_g, lg);
                        a.add_rr(dst_g, rg);
                    }
                }
                (Op::Add, EaOp::Imm(imm)) => {
                    if dst_g != lg {
                        a.lea(dst_g, Mem::Base(lg, imm));
                    } else {
                        a.add_r_imm32(dst_g, imm);
                    }
                }
                (Op::Sub, EaOp::Gpr(rg, _)) => {
                    if dst_g == rg && dst_g != lg {
                        a.mov_rr(Reg::Rax, lg);
                        a.sub_rr(Reg::Rax, rg);
                        a.mov_rr(dst_g, Reg::Rax);
                    } else {
                        a.mov_rr(dst_g, lg);
                        a.sub_rr(dst_g, rg);
                    }
                }
                (Op::Sub, EaOp::Imm(imm)) => {
                    a.mov_rr(dst_g, lg);
                    a.sub_r_imm32(dst_g, imm);
                }
                (Op::Mul, EaOp::Imm(imm)) => match imm {
                    1 => a.mov_rr(dst_g, lg),
                    2 => a.lea(dst_g, Mem::Scaled(lg, lg, 1, 0)),
                    3 => a.lea(dst_g, Mem::Scaled(lg, lg, 2, 0)),
                    5 => a.lea(dst_g, Mem::Scaled(lg, lg, 4, 0)),
                    9 => a.lea(dst_g, Mem::Scaled(lg, lg, 8, 0)),
                    p if p > 0 && (p & (p - 1)) == 0 => {
                        a.mov_rr(dst_g, lg);
                        a.shl_r_imm8(dst_g, p.trailing_zeros() as u8);
                    }
                    _ => a.imul_r_imm32(dst_g, lg, imm),
                },
                (Op::BitOr, EaOp::Imm(0)) => a.movsxd_rr(dst_g, lg),
                (Op::BitOr, EaOp::Imm(imm)) => {
                    a.mov32_rr(dst_g, lg);
                    a.or32_r_imm32(dst_g, imm);
                    a.movsxd_rr(dst_g, dst_g);
                }
                (Op::BitAnd, EaOp::Imm(imm)) => {
                    a.mov32_rr(dst_g, lg);
                    a.and32_r_imm32(dst_g, imm);
                    a.movsxd_rr(dst_g, dst_g);
                }
                (Op::BitXor, EaOp::Imm(imm)) => {
                    a.mov32_rr(dst_g, lg);
                    a.xor32_r_imm32(dst_g, imm);
                    a.movsxd_rr(dst_g, dst_g);
                }
                (Op::Shl, EaOp::Imm(imm)) => {
                    a.mov32_rr(dst_g, lg);
                    a.shl32_r_imm8(dst_g, (imm as u32 & 31) as u8);
                    a.movsxd_rr(dst_g, dst_g);
                }
                (Op::Shr, EaOp::Imm(imm)) => {
                    a.mov32_rr(dst_g, lg);
                    a.sar32_r_imm8(dst_g, (imm as u32 & 31) as u8);
                    a.movsxd_rr(dst_g, dst_g);
                }
                (Op::BitOr | Op::BitAnd | Op::BitXor, EaOp::Gpr(rg, _)) => {
                    if dst_g == rg && dst_g != lg {
                        match op {
                            Op::BitOr => a.or32_rr(dst_g, lg),
                            Op::BitAnd => a.and32_rr(dst_g, lg),
                            Op::BitXor => a.xor32_rr(dst_g, lg),
                            _ => unreachable!(),
                        }
                    } else {
                        a.mov32_rr(dst_g, lg);
                        match op {
                            Op::BitOr => a.or32_rr(dst_g, rg),
                            Op::BitAnd => a.and32_rr(dst_g, rg),
                            Op::BitXor => a.xor32_rr(dst_g, rg),
                            _ => unreachable!(),
                        }
                    }
                    a.movsxd_rr(dst_g, dst_g);
                }
                (Op::Shl | Op::Shr, EaOp::Gpr(rg, _)) => {
                    a.mov32_rr(Reg::Rcx, rg);
                    a.mov32_rr(Reg::R9, lg);
                    if matches!(op, Op::Shl) {
                        a.shl32_r_cl(Reg::R9);
                    } else {
                        a.sar32_r_cl(Reg::R9);
                    }
                    a.movsxd_rr(dst_g, Reg::R9);
                }
                _ => unreachable!(),
            }

            if store_int_gpr.is_some() {
                return Some(());
            } else if let Some(sx) = store_x {
                a.cvtsi2sd64(sx, dst_g);
                return Some(());
            } else if push_gpr {
                vstack.push(EaSlot::Gpr(dst_g, rrange));
                return Some(());
            } else {
                let dx = next_ea_xmm(vstack, vregs, varrs, vobjs)?;
                a.cvtsi2sd64(dx, dst_g);
                vstack.push(EaSlot::Num(dx));
                return Some(());
            }
        }
    }

    // XMM fallback
    let xa = match lhs {
        EaOp::Xmm(x) => x,
        EaOp::Gpr(g, _) => {
            a.cvtsi2sd64(XMM_TMP1, g);
            XMM_TMP1
        }
        EaOp::Imm(i) => {
            let c = a.const_f64(i as f64);
            a.movsd_x_label(XMM_TMP1, c);
            XMM_TMP1
        }
        EaOp::F64(v) => {
            let c = a.const_f64(v);
            a.movsd_x_label(XMM_TMP1, c);
            XMM_TMP1
        }
    };
    let xb = match rhs {
        EaOp::Xmm(x) => x,
        EaOp::Gpr(g, _) => {
            a.cvtsi2sd64(XMM_TMP2, g);
            XMM_TMP2
        }
        EaOp::Imm(i) => {
            let c = a.const_f64(i as f64);
            a.movsd_x_label(XMM_TMP2, c);
            XMM_TMP2
        }
        EaOp::F64(v) => {
            let c = a.const_f64(v);
            a.movsd_x_label(XMM_TMP2, c);
            XMM_TMP2
        }
    };
    if let Some(sg) = store_int_gpr {
        unalias_ea_gpr(a, vstack, vregs, varrs, vobjs, sg)?;
        emit_ea_to_int32(a, cold, Reg::R9, xa);
        emit_ea_to_uint32(a, cold, Reg::Rcx, xb);
        match op {
            Op::BitAnd => a.and32_rr(Reg::R9, Reg::Rcx),
            Op::BitOr => a.or32_rr(Reg::R9, Reg::Rcx),
            Op::BitXor => a.xor32_rr(Reg::R9, Reg::Rcx),
            Op::Shl => a.shl32_r_cl(Reg::R9),
            Op::Shr => a.sar32_r_cl(Reg::R9),
            _ => return None,
        }
        a.movsxd_rr(sg, Reg::R9);
        return Some(());
    }
    let dst = match store_num_xmm {
        Some(d) => d,
        None => next_ea_xmm(vstack, vregs, varrs, vobjs)?,
    };
    match op {
        Op::Add => {
            if dst == xb && dst != xa {
                a.addsd_xx(dst, xa);
            } else {
                a.movsd_xx(dst, xa);
                a.addsd_xx(dst, xb);
            }
        }
        Op::Mul => {
            if dst == xb && dst != xa {
                a.mulsd_xx(dst, xa);
            } else {
                a.movsd_xx(dst, xa);
                a.mulsd_xx(dst, xb);
            }
        }
        Op::Sub => {
            if dst == xb && dst != xa {
                a.movsd_xx(XMM_TMP1, xa);
                a.subsd_xx(XMM_TMP1, xb);
                a.movsd_xx(dst, XMM_TMP1);
            } else {
                a.movsd_xx(dst, xa);
                a.subsd_xx(dst, xb);
            }
        }
        Op::Div => {
            if dst == xb && dst != xa {
                a.movsd_xx(XMM_TMP1, xa);
                a.divsd_xx(XMM_TMP1, xb);
                a.movsd_xx(dst, XMM_TMP1);
            } else {
                a.movsd_xx(dst, xa);
                a.divsd_xx(dst, xb);
            }
        }
        Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr | Op::UShr => {
            emit_ea_to_int32(a, cold, Reg::R9, xa);
            emit_ea_to_uint32(a, cold, Reg::Rcx, xb);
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
        _ => return None,
    }
    if store_num_xmm.is_none() {
        vstack.push(EaSlot::Num(dst));
    }
    Some(())
}

fn emit_ea_to_int32(a: &mut Asm, cold: &mut Vec<EaCold>, dst: Reg, src: Xmm) {
    let slow = a.label();
    let done = a.label();
    a.cvttsd2si64(dst, src);
    a.mov_rr(Reg::R10, dst);
    a.neg_r(Reg::R10);
    a.jcc(Cond::O, slow);
    a.bind(done);
    cold.push(EaCold::ToInt32 { label: slow, resume: done, src, dst });
}

fn emit_ea_to_uint32(a: &mut Asm, cold: &mut Vec<EaCold>, dst: Reg, src: Xmm) {
    let slow = a.label();
    let done = a.label();
    a.cvttsd2si64(dst, src);
    a.mov_rr(Reg::R10, dst);
    a.neg_r(Reg::R10);
    a.jcc(Cond::O, slow);
    a.bind(done);
    cold.push(EaCold::ToUint32 { label: slow, resume: done, src, dst });
}

fn emit_int_jncmp(a: &mut Asm, cmp: u8, target: Label) {
    let cc = match cmp {
        0 => Cond::Ge,
        1 => Cond::Le,
        2 => Cond::G,
        3 => Cond::L,
        4 => Cond::Ne,
        _ => Cond::E,
    };
    a.jcc(cc, target);
}

fn emit_opt_jncmp(a: &mut Asm, cmp: u8, xa: Xmm, xb: Xmm, target: Label) {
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
fn combine_range(a: IntRange, b: IntRange) -> Option<IntRange> {
    match (a, b) {
        (IntRange::I32, IntRange::I32) => Some(IntRange::Safe48),
        (IntRange::Safe48, IntRange::I32) | (IntRange::I32, IntRange::Safe48) => Some(IntRange::Safe50),
        _ => None,
    }
}

#[inline(always)]
fn exact_i32_from_f64(v: f64) -> Option<i32> {
    if !v.is_finite() || (v == 0.0 && v.is_sign_negative()) {
        return None;
    }
    let i = v as i32;
    if (i as f64) == v { Some(i) } else { None }
}

#[inline(always)]
fn is_i32_bitwise(op: Op) -> bool {
    matches!(op, Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr | Op::BitNot)
}

#[inline(always)]
fn is_fast_arith(op: Op) -> bool {
    matches!(op, Op::Add | Op::Sub | Op::Mul | Op::Div | Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr | Op::UShr)
}
