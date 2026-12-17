//! Validation of function bodies (core specification, chapter 3 and the
//! algorithm of its appendix) and, in the same pass, their translation to
//! the interpreter's instructions.
//!
//! The translation gives every operand a slot of the frame: the operand
//! stack's height before an instruction is known, so the value at depth
//! `n` lives in a fixed slot (its home). An instruction reads its operands
//! where they are and writes its result to the home of the first. A
//! `local.get` or a constant costs nothing until something needs the value
//! in its home: the operand stands for the local (or the constant) and the
//! instruction that uses it reads the local's slot directly. Before
//! anything that leaves straight-line code, and before a local is written
//! while an operand still stands for it, such operands are copied home.

use crate::instr::{self, Instr, R3};
use crate::module::{HeapType, Module, Reader, Res, StorageType, ValType, val_type};

/// A function body ready to run.
#[derive(Debug, Default)]
pub struct FuncCode {
    pub(crate) instrs: Vec<Instr>,
    pub(crate) br_tables: Vec<Vec<BrEntry>>,
    pub(crate) indirect: Vec<IndirectSite>,
    pub(crate) mem_sites: Vec<MemSite>,
    pub(crate) casts: Vec<CastSite>,
    pub(crate) v128s: Vec<u128>,
    pub(crate) handlers: Vec<Handler>,
    /// Slots of the parameters, which come first in the frame.
    pub(crate) params: u32,
    /// Where the operand stack starts: the other locals are before it.
    pub(crate) locals_end: u32,
    /// Slots of the results.
    pub(crate) results: u32,
    /// Slots the frame needs.
    pub(crate) frame: u32,
}

/// Where an entry of a branch table goes: `n` slots go to slot `to`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BrEntry {
    pub target: u32,
    pub to: u32,
    pub n: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct IndirectSite {
    pub ty: u32,
    pub table: u32,
    /// The slot that holds the index into the table.
    pub idx: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct CastSite {
    pub nullable: bool,
    pub heap: HeapType,
}

/// A memory access the fast instructions do not cover.
#[derive(Clone, Copy, Debug)]
pub struct MemSite {
    pub mem: u32,
    pub offset: u64,
    pub op: MemOp,
    /// For the lane instructions: the lane, and the slot of the vector.
    pub lane: u8,
    pub v: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MemOp {
    Load { bytes: u8, signed: bool, to64: bool },
    Store { bytes: u8 },
    V128Load,
    V128Store,
    /// v128.load8x8_s and the like: 8 bytes, lanes of `bytes` widened.
    LoadExtend { bytes: u8, signed: bool },
    LoadSplat { bytes: u8 },
    LoadZero { bytes: u8 },
    LoadLane { bytes: u8 },
    StoreLane { bytes: u8 },
    // The threads proposal's atomic accesses (`Instr::Atomic`).
    AtomicLoad { bytes: u8 },
    AtomicStore { bytes: u8 },
    /// `op`: 0 add, 1 sub, 2 and, 3 or, 4 xor, 5 xchg.
    AtomicRmw { bytes: u8, op: u8 },
    AtomicCmpxchg { bytes: u8 },
    /// `memory.atomic.wait32` / `wait64`.
    Wait { bytes: u8 },
    Notify,
}

/// A `try_table`: the instructions in `start..end` are covered.
#[derive(Clone, Debug)]
pub struct Handler {
    pub start: u32,
    pub end: u32,
    pub catches: Vec<Catch>,
    /// A `delegate`: what is thrown is handed to the handlers before this
    /// index (those around the label it names).
    pub delegate: Option<u32>,
}

#[derive(Clone, Copy, Debug)]
pub struct Catch {
    /// 0 catch, 1 catch_ref, 2 catch_all, 3 catch_all_ref; of the legacy
    /// proposal, 4 catch and 5 catch_all, which put the exception's
    /// reference first (for `rethrow`).
    pub kind: u8,
    pub tag: u32,
    pub target: u32,
    pub to: u32,
}

/// Most locals a function may declare.
const MAX_LOCALS: u64 = 50_000;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Block,
    Loop,
    If,
    Else,
    TryTable,
    /// The legacy exception handling proposal: `try`, and its catch blocks.
    Try,
    Catch,
}

/// What must be given the end of a block once it is known.
enum Fixup {
    Instr(usize),
    Table(usize, usize),
    Catch(usize, usize),
}

struct Ctrl {
    kind: Kind,
    params: Vec<ValType>,
    results: Vec<ValType>,
    /// The operand stack's height below the block's parameters.
    height: usize,
    /// The slot where the label's values go.
    slot: u32,
    unreachable: bool,
    /// Inside code that cannot run: nothing is emitted.
    dead: bool,
    /// Where a loop starts.
    start: u32,
    fixups: Vec<Fixup>,
    /// The jump an `if` makes when its condition is false.
    else_jump: Option<usize>,
    /// The handler of a `try_table` or `try`.
    handler: Option<usize>,
    /// How many handlers there were when the block began (its own too).
    hmark: usize,
    /// In a legacy catch block: the slot of the caught exception.
    exn_slot: Option<u32>,
    catch_all: bool,
    /// Non-nullable locals initialized inside this block (reset on `else`/`end`).
    inited_locals: Vec<u32>,
}

/// Where an operand's value is now.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Src {
    Home,
    /// Still in this local's slot.
    Local(u32),
    Const(u64),
}

#[derive(Clone, Copy, Debug)]
struct Opd {
    /// `None` is a value of any type (after a branch).
    ty: Option<ValType>,
    home: u32,
    src: Src,
}

struct Compiler<'m, 'r, 'a> {
    m: &'m Module,
    r: &'r mut Reader<'a>,
    locals: Vec<ValType>,
    /// Whether each local is initialized (always true for params & defaultable locals).
    local_init: Vec<bool>,
    /// The slot of every local.
    local_slots: Vec<u32>,
    locals_end: u32,
    opds: Vec<Opd>,
    ctrls: Vec<Ctrl>,
    f: FuncCode,
    /// The last instruction, if it wrote the home of the operand on top
    /// and nothing else: (its index, that home).
    last_def: Option<(usize, u32)>,
}

fn width(t: Option<ValType>) -> u32 {
    t.map_or(1, ValType::slots)
}

pub(crate) fn function(r: &mut Reader, m: &Module, func: u32) -> Res<FuncCode> {
    let ty = m.func_type(func);
    let mut locals = ty.params.clone();
    let mut local_init = vec![true; locals.len()];
    let groups = r.count()?;
    let mut total = locals.len() as u64;
    let tc = m.type_defs.len();
    for _ in 0..groups {
        let n = r.u32()?;
        let t = r.val_type_checked(tc)?;
        total += u64::from(n);
        if total > MAX_LOCALS {
            return r.err("too many locals");
        }
        locals.extend(std::iter::repeat_n(t, n as usize));
        local_init.extend(std::iter::repeat_n(t.defaultable(), n as usize));
    }
    let mut local_slots = Vec::with_capacity(locals.len());
    let mut at = 0u32;
    for &t in &locals {
        local_slots.push(at);
        at += t.slots();
    }
    let params: u32 = ty.params.iter().map(|t| t.slots()).sum();
    let results: u32 = ty.results.iter().map(|t| t.slots()).sum();
    let f = FuncCode { params, locals_end: at, results, frame: at.max(results), ..FuncCode::default() };
    let mut c = Compiler { m, r, locals, local_init, local_slots, locals_end: at, opds: Vec::new(), ctrls: Vec::new(), f, last_def: None };
    c.push_ctrl(Kind::Block, Vec::new(), ty.results.clone());
    while !c.ctrls.is_empty() {
        c.instruction()?;
    }
    Ok(c.f)
}

impl Compiler<'_, '_, '_> {
    fn err<T>(&self, message: impl Into<String>) -> Res<T> {
        self.r.err(message)
    }

    // ----- The operand stack ---------------------------------------------------------------

    fn live(&self) -> bool {
        self.ctrls.last().is_some_and(|c| !c.unreachable && !c.dead)
    }
    fn emit(&mut self, i: Instr) {
        if self.live() {
            self.f.instrs.push(i);
        }
        self.last_def = None;
    }
    /// Emit an instruction that writes the home of the operand just pushed.
    fn emit_def(&mut self, i: Instr) {
        self.emit(i);
        if self.live() {
            let home = self.opds.last().expect("pushed").home;
            self.last_def = Some((self.f.instrs.len() - 1, home));
        }
    }
    fn here(&self) -> u32 {
        self.f.instrs.len() as u32
    }
    /// The first free slot above the operand stack.
    fn top_slot(&self) -> u32 {
        self.opds.last().map_or(self.locals_end, |o| o.home + width(o.ty))
    }
    fn push_src(&mut self, t: Option<ValType>, src: Src) -> u32 {
        let home = self.top_slot();
        self.f.frame = self.f.frame.max(home + width(t));
        self.opds.push(Opd { ty: t, home, src });
        home
    }
    /// Push a result; gives its home.
    fn push(&mut self, t: ValType) -> u32 {
        self.push_src(Some(t), Src::Home)
    }
    fn push_all(&mut self, types: &[ValType]) {
        for &t in types {
            self.push(t);
        }
    }
    /// Pop an operand of any type.
    fn pop_any(&mut self) -> Res<Opd> {
        let top = self.ctrls.last().expect("inside the function");
        if self.opds.len() == top.height {
            if top.unreachable {
                return Ok(Opd { ty: None, home: self.top_slot(), src: Src::Home });
            }
            return self.err("type mismatch: the operand stack is empty");
        }
        Ok(self.opds.pop().expect("checked"))
    }
    fn pop_opd(&mut self, want: ValType) -> Res<Opd> {
        let o = self.pop_any()?;
        match o.ty {
            Some(t) if !self.m.is_subtype(t, want) => self.err(format!("type mismatch: expected {}, found {}", want.name(), t.name())),
            _ => Ok(o),
        }
    }
    fn pop(&mut self, want: ValType) -> Res<()> {
        self.pop_opd(want).map(|_| ())
    }
    fn pop_all(&mut self, types: &[ValType]) -> Res<()> {
        for &t in types.iter().rev() {
            self.pop(t)?;
        }
        Ok(())
    }
    /// Put a value into slot `d`, from wherever operand `o` has it.
    fn put(&mut self, d: u32, o: Opd) {
        match o.src {
            Src::Home if o.home == d => {}
            Src::Home => self.copy(d, o.home, o.ty),
            Src::Local(s) => self.copy(d, s, o.ty),
            Src::Const(v) => self.emit(Instr::Const { d, lo: v as u32, hi: (v >> 32) as u32 }),
        }
    }
    fn copy(&mut self, d: u32, s: u32, t: Option<ValType>) {
        if d != s {
            self.emit(if t == Some(ValType::V128) { Instr::Copy2 { d, s } } else { Instr::Copy { d, s } });
        }
    }
    /// The slot to read operand `o` from.
    fn slot_of(&mut self, o: Opd) -> u32 {
        match o.src {
            Src::Home => o.home,
            Src::Local(s) => s,
            Src::Const(_) => {
                self.put(o.home, o);
                o.home
            }
        }
    }
    /// Pop an operand; gives the slot to read it from.
    fn read(&mut self, want: ValType) -> Res<u32> {
        let o = self.pop_opd(want)?;
        Ok(self.slot_of(o))
    }
    /// Pop an operand and make sure it is in its home; gives the home.
    fn read_home(&mut self, want: ValType) -> Res<u32> {
        let o = self.pop_opd(want)?;
        self.put(o.home, o);
        Ok(o.home)
    }
    /// Copy every operand that stands for a local or a constant home.
    fn settle(&mut self) {
        for i in 0..self.opds.len() {
            let o = self.opds[i];
            if o.src != Src::Home {
                self.put(o.home, o);
                self.opds[i].src = Src::Home;
            }
        }
    }
    /// Copy home the operands that stand for the local at `slot`.
    fn settle_local(&mut self, slot: u32) {
        for i in 0..self.opds.len() {
            let o = self.opds[i];
            if o.src == Src::Local(slot) {
                self.put(o.home, o);
                self.opds[i].src = Src::Home;
            }
        }
    }
    /// Settle, pop operands of these types and give the slot of the first.
    fn operands_at_base(&mut self, types: &[ValType]) -> Res<u32> {
        self.settle();
        self.pop_all(types)?;
        Ok(self.top_slot())
    }

    // ----- Control ---------------------------------------------------------------------------

    fn push_ctrl(&mut self, kind: Kind, params: Vec<ValType>, results: Vec<ValType>) {
        let height = self.opds.len();
        let slot = self.top_slot();
        let dead = self.ctrls.last().is_some_and(|c| c.unreachable || c.dead);
        self.push_all(&params);
        let start = self.here();
        let hmark = self.f.handlers.len();
        self.ctrls.push(Ctrl {
            kind,
            params,
            results,
            height,
            slot,
            unreachable: false,
            dead,
            start,
            fixups: Vec::new(),
            else_jump: None,
            handler: None,
            hmark,
            exn_slot: None,
            catch_all: false,
            inited_locals: Vec::new(),
        });
        // A block's result slots must exist even when nothing is pushed.
        let c = self.ctrls.last().expect("pushed");
        let n: u32 = c.results.iter().map(|t| t.slots()).sum();
        self.f.frame = self.f.frame.max(slot + n);
        self.last_def = None;
    }
    fn pop_ctrl(&mut self) -> Res<Ctrl> {
        let results = self.ctrls.last().expect("inside the function").results.clone();
        self.pop_all(&results)?;
        let top = self.ctrls.pop().expect("inside the function");
        for &idx in &top.inited_locals {
            self.local_init[idx as usize] = false;
        }
        if self.opds.len() != top.height {
            return self.err("type mismatch: values left on the stack at the end of a block");
        }
        Ok(top)
    }
    fn unreachable(&mut self) {
        let top = self.ctrls.last_mut().expect("inside the function");
        self.opds.truncate(top.height);
        top.unreachable = true;
        self.last_def = None;
    }

    fn block_type(&mut self) -> Res<(Vec<ValType>, Vec<ValType>)> {
        match self.r.peek() {
            Some(0x40) => {
                self.r.pos += 1;
                Ok((Vec::new(), Vec::new()))
            }
            Some(b) if val_type(b).is_some() || b == 0x63 || b == 0x64 => Ok((Vec::new(), vec![self.r.val_type_checked(self.m.type_defs.len())?])),
            _ => {
                let i = self.r.s33()?;
                match u32::try_from(i).ok().and_then(|i| self.m.func_type_at(i)) {
                    Some(t) => Ok((t.params.clone(), t.results.clone())),
                    None => self.err(format!("unknown function type {i}")),
                }
            }
        }
    }

    /// The control frame a branch of this depth goes to.
    fn label(&self, depth: u32) -> Res<usize> {
        match self.ctrls.len().checked_sub(1 + depth as usize) {
            Some(i) => Ok(i),
            None => self.err(format!("unknown label {depth}")),
        }
    }
    fn label_types(&self, at: usize) -> Vec<ValType> {
        let c = &self.ctrls[at];
        if c.kind == Kind::Loop { c.params.clone() } else { c.results.clone() }
    }
    fn slots_of(types: &[ValType]) -> u32 {
        types.iter().map(|t| t.slots()).sum()
    }
    /// Emit the copies that move the label's values (on top of the
    /// settled stack) to where label `at` wants them.
    fn move_to_label(&mut self, at: usize, types: &[ValType]) {
        let n = Self::slots_of(types);
        let to = self.ctrls[at].slot;
        let from = self.top_slot() - n;
        if from != to && self.live() {
            let mut k = 0;
            for &t in types {
                self.copy(to + k, from + k, Some(t));
                k += t.slots();
            }
        }
    }
    fn needs_move(&self, at: usize, types: &[ValType]) -> bool {
        let n = Self::slots_of(types);
        self.top_slot() - n != self.ctrls[at].slot
    }
    /// Emit a jump to label `at`.
    fn jump_to(&mut self, at: usize) {
        let target = self.ctrls[at].start;
        self.emit(Instr::Jump(target));
        self.branch_emitted(at);
    }
    /// Note that the instruction just emitted branches to `at`: a forward
    /// branch gets its target when the block ends.
    fn branch_emitted(&mut self, at: usize) {
        if self.ctrls[at].kind != Kind::Loop && self.live() {
            let i = self.f.instrs.len() - 1;
            self.ctrls[at].fixups.push(Fixup::Instr(i));
        }
    }
    fn patch(&mut self, fixup: &Fixup, to: u32) {
        match *fixup {
            Fixup::Instr(i) => match &mut self.f.instrs[i] {
                Instr::Jump(t)
                | Instr::JumpIfNz { t, .. }
                | Instr::JumpIfZ { t, .. }
                | Instr::JumpIfRefNull { t, .. }
                | Instr::JumpIfRefNonNull { t, .. }
                | Instr::BrOnCast { t, .. }
                | Instr::BrOnCastFail { t, .. }
                | Instr::BrI32Eq { t, .. }
                | Instr::BrI32Ne { t, .. }
                | Instr::BrI32LtS { t, .. }
                | Instr::BrI32LtU { t, .. }
                | Instr::BrI32GtS { t, .. }
                | Instr::BrI32GtU { t, .. }
                | Instr::BrI32LeS { t, .. }
                | Instr::BrI32LeU { t, .. }
                | Instr::BrI32GeS { t, .. }
                | Instr::BrI32GeU { t, .. } => *t = to,
                _ => unreachable!("not a branch"),
            },
            Fixup::Table(t, i) => self.f.br_tables[t][i].target = to,
            Fixup::Catch(h, i) => self.f.handlers[h].catches[i].target = to,
        }
    }

    /// Pop an i32 condition; gives an instruction that jumps to `t` when it
    /// is not zero (`when` true) or zero, fusing a comparison just made.
    fn cond_jump(&mut self, when: bool, t: u32) -> Res<Instr> {
        let o = self.pop_opd(ValType::I32)?;
        if o.src == Src::Home
            && let Some((i, home)) = self.last_def
            && home == o.home
            && i + 1 == self.f.instrs.len()
            && let Some(j) = fuse_compare(self.f.instrs[i], when, t)
        {
            self.f.instrs.pop();
            self.last_def = None;
            return Ok(j);
        }
        let c = self.slot_of(o);
        Ok(if when { Instr::JumpIfNz { c, t } } else { Instr::JumpIfZ { c, t } })
    }

    // ----- Indices ---------------------------------------------------------------------------

    fn local_idx(&mut self) -> Res<(usize, u32, ValType)> {
        let i = self.r.u32()? as usize;
        match self.locals.get(i) {
            Some(&t) => Ok((i, self.local_slots[i], t)),
            None => self.err(format!("unknown local {i}")),
        }
    }
    /// A table index: the table, its element type and its address type.
    fn table(&mut self) -> Res<(u32, ValType, ValType)> {
        let i = self.r.u32()?;
        match self.m.tables.get(i as usize) {
            Some(t) => Ok((i, t.elem, t.limits.addr_type())),
            None => self.err(format!("unknown table {i}")),
        }
    }
    /// A memory index: the memory and its address type.
    fn memory(&mut self) -> Res<(u32, ValType)> {
        let i = self.r.u32()?;
        self.memory_at(i)
    }
    fn memory_at(&self, i: u32) -> Res<(u32, ValType)> {
        match self.m.memories.get(i as usize) {
            Some(l) => Ok((i, l.addr_type())),
            None => self.err(format!("unknown memory {i}")),
        }
    }
    /// A load or store's memory argument: (memory, address type, offset).
    fn memarg(&mut self, natural: u32) -> Res<(u32, ValType, u64)> {
        self.memarg_exact(natural, false)
    }
    /// As `memarg`; an atomic access's alignment must be its natural one.
    fn memarg_exact(&mut self, natural: u32, exact: bool) -> Res<(u32, ValType, u64)> {
        let mut align = self.r.u32()?;
        if align >= 128 {
            return self.err("malformed memop flags");
        }
        let mem = if align & 0x40 != 0 {
            align &= !0x40;
            self.r.u32()?
        } else {
            0
        };
        if align >= 64 {
            return self.err("malformed memop flags");
        }
        if align > natural {
            return self.err("alignment must not be larger than natural");
        }
        if exact && align != natural {
            return self.err("alignment must be equal to natural");
        }
        let (mem, at) = self.memory_at(mem)?;
        let offset = if at == ValType::I64 { self.r.unsigned(64)? } else { u64::from(self.r.u32()?) };
        Ok((mem, at, offset))
    }
    fn site(&mut self, mem: u32, offset: u64, op: MemOp, lane: u8, v: u32) -> u32 {
        self.f.mem_sites.push(MemSite { mem, offset, op, lane, v });
        self.f.mem_sites.len() as u32 - 1
    }
    fn load(&mut self, natural: u32, ty: ValType, op: MemOp, fast: fn(u32, u32, u32) -> Instr) -> Res<()> {
        let (mem, at, offset) = self.memarg(natural)?;
        let a = self.read(at)?;
        let d = self.push(ty);
        let i = match u32::try_from(offset) {
            Ok(o) if mem == 0 => fast(d, a, o),
            _ => {
                let site = self.site(mem, offset, op, 0, 0);
                Instr::MemAccess { x: d, a, site }
            }
        };
        self.emit_def(i);
        Ok(())
    }
    fn store(&mut self, natural: u32, ty: ValType, op: MemOp, fast: fn(u32, u32, u32) -> Instr) -> Res<()> {
        let (mem, at, offset) = self.memarg(natural)?;
        let v = self.read(ty)?;
        let a = self.read(at)?;
        let i = match u32::try_from(offset) {
            Ok(o) if mem == 0 => fast(a, v, o),
            _ => {
                let site = self.site(mem, offset, op, 0, 0);
                Instr::MemAccess { x: v, a, site }
            }
        };
        self.emit(i);
        Ok(())
    }
    /// A load or store that always goes through a site (the SIMD ones).
    fn mem_slow(&mut self, natural: u32, op: MemOp) -> Res<()> {
        use ValType::V128;
        let (mem, at, offset) = self.memarg(natural)?;
        match op {
            MemOp::LoadExtend { .. } | MemOp::LoadSplat { .. } | MemOp::LoadZero { .. } => {
                let a = self.read(at)?;
                let d = self.push(V128);
                let site = self.site(mem, offset, op, 0, 0);
                self.emit_def(Instr::MemAccess { x: d, a, site });
            }
            MemOp::LoadLane { bytes } | MemOp::StoreLane { bytes } => {
                let lane = self.r.byte()?;
                if u32::from(lane) >= 16 / u32::from(bytes) {
                    return self.err("invalid lane index");
                }
                let v = self.read(V128)?;
                let a = self.read(at)?;
                let site = self.site(mem, offset, op, lane, v);
                if matches!(op, MemOp::LoadLane { .. }) {
                    let d = self.push(V128);
                    self.emit_def(Instr::MemAccess { x: d, a, site });
                } else {
                    self.emit(Instr::MemAccess { x: v, a, site });
                }
            }
            _ => unreachable!("not a SIMD memory instruction"),
        }
        Ok(())
    }

    // ----- Instructions ----------------------------------------------------------------------

    fn numeric(&mut self, code: u32) -> Res<bool> {
        let Some((make, params, result)) = instr::numeric(code) else { return Ok(false) };
        match params.len() {
            1 => {
                let a = self.read(params[0])?;
                let d = self.push(result);
                self.emit_def(make(R3 { d, a, b: 0 }));
            }
            2 => {
                let ob = self.pop_opd(params[1])?;
                // An operation with a constant: the fused forms.
                if let Src::Const(k) = ob.src
                    && let Some(fused) = imm_form(code, k)
                {
                    let a = self.read(params[0])?;
                    let d = self.push(result);
                    self.emit_def(fused(d, a));
                    return Ok(true);
                }
                let b = self.slot_of(ob);
                let a = self.read(params[0])?;
                let d = self.push(result);
                self.emit_def(make(R3 { d, a, b }));
            }
            _ => {
                let c = self.read(params[2])?;
                let b = self.read(params[1])?;
                let d = self.read_home(params[0])?;
                self.push(result);
                // The first operand is read from `d`: not a plain definition.
                self.emit(make(R3 { d, a: b, b: c }));
            }
        }
        Ok(true)
    }

    fn instruction(&mut self) -> Res<()> {
        use ValType::{F32, F64, I32, I64, V128};
        let op = self.r.byte()?;
        match op {
            0x00 => {
                self.emit(Instr::Unreachable);
                self.unreachable();
            }
            0x01 => {}
            0x02 | 0x03 => {
                let (params, results) = self.block_type()?;
                self.settle();
                self.pop_all(&params)?;
                self.push_ctrl(if op == 0x02 { Kind::Block } else { Kind::Loop }, params, results);
            }
            0x04 => {
                let (params, results) = self.block_type()?;
                let j = self.cond_jump(false, 0)?;
                self.settle();
                self.pop_all(&params)?;
                self.emit(j);
                let jump = self.live().then(|| self.f.instrs.len() - 1);
                self.push_ctrl(Kind::If, params, results);
                self.ctrls.last_mut().expect("pushed").else_jump = jump;
            }
            0x05 => {
                self.settle();
                let mut c = self.pop_ctrl()?;
                if c.kind != Kind::If {
                    return self.err("else without a matching if");
                }
                // The end of the first arm: jump over the second.
                if !c.unreachable && !c.dead {
                    self.f.instrs.push(Instr::Jump(0));
                    c.fixups.push(Fixup::Instr(self.f.instrs.len() - 1));
                }
                let here = self.here();
                if let Some(j) = c.else_jump {
                    self.patch(&Fixup::Instr(j), here);
                }
                self.push_ctrl(Kind::Else, c.params, c.results);
                let top = self.ctrls.last_mut().expect("pushed");
                top.fixups = c.fixups;
                top.dead = c.dead;
            }
            0x0b | 0x18 => {
                self.settle();
                let c = self.pop_ctrl()?;
                if c.kind == Kind::Catch {
                    // The results go down over the caught exception's slot.
                    if !c.unreachable && !c.dead {
                        let mut k = 0;
                        for &t in &c.results {
                            let (d, s) = (c.slot + k, c.slot + 1 + k);
                            self.f.instrs.push(if t == V128 { Instr::Copy2 { d, s } } else { Instr::Copy { d, s } });
                            k += t.slots();
                        }
                    }
                    self.opds.pop();
                }
                if op == 0x18 {
                    if c.kind != Kind::Try {
                        return self.err("delegate without a matching try");
                    }
                    let depth = self.r.u32()?;
                    let at = self.label(depth)?;
                    if let Some(h) = c.handler {
                        self.f.handlers[h].delegate = Some(self.ctrls[at].hmark as u32);
                    }
                }
                let here = self.here();
                if c.kind == Kind::If {
                    // Without an else, the if must give what it took.
                    if c.params != c.results {
                        return self.err("type mismatch: an if without else must leave its parameters as its results");
                    }
                    if let Some(j) = c.else_jump {
                        self.patch(&Fixup::Instr(j), here);
                    }
                }
                if let Some(h) = c.handler
                    && c.kind != Kind::Catch
                {
                    self.f.handlers[h].end = here;
                }
                for f in &c.fixups {
                    self.patch(f, here);
                }
                self.last_def = None;
                if self.ctrls.is_empty() {
                    // Falling off the end, or a branch to the function's label.
                    self.f.instrs.push(Instr::Return { from: self.locals_end, n: self.f.results });
                } else {
                    self.push_all(&c.results);
                }
            }
            0x0c => {
                let depth = self.r.u32()?;
                let at = self.label(depth)?;
                let types = self.label_types(at);
                self.settle();
                self.pop_all(&types)?;
                self.push_all(&types);
                self.move_to_label(at, &types);
                self.jump_to(at);
                self.unreachable();
            }
            0x0d => {
                let depth = self.r.u32()?;
                let at = self.label(depth)?;
                let types = self.label_types(at);
                let peek_moves = {
                    // Whether the values must move is known before the condition is popped.
                    let n = Self::slots_of(&types);
                    let top = self.opds.last().map_or(self.locals_end, |o| o.home);
                    top.checked_sub(n).is_some_and(|f| f != self.ctrls[at].slot)
                };
                let target = self.ctrls[at].start;
                if peek_moves {
                    let skip = self.cond_jump(false, 0)?;
                    self.settle();
                    self.pop_all(&types)?;
                    self.push_all(&types);
                    self.emit(skip);
                    let j = self.live().then(|| self.f.instrs.len() - 1);
                    self.move_to_label(at, &types);
                    self.jump_to(at);
                    if let Some(j) = j {
                        let here = self.here();
                        self.patch(&Fixup::Instr(j), here);
                    }
                } else {
                    let jump = self.cond_jump(true, target)?;
                    self.settle();
                    self.pop_all(&types)?;
                    self.push_all(&types);
                    debug_assert!(!self.live() || !self.needs_move(at, &types));
                    self.emit(jump);
                    self.branch_emitted(at);
                }
            }
            0x0e => {
                let n = self.r.count()?;
                let mut depths = Vec::with_capacity(n + 1);
                for _ in 0..=n {
                    depths.push(self.r.u32()?);
                }
                let c = self.read(I32)?;
                self.settle();
                let default = self.label(depths[n])?;
                let arity = self.label_types(default).len();
                let table = self.f.br_tables.len();
                let mut entries = Vec::with_capacity(n + 1);
                let mut from = 0;
                for &depth in &depths {
                    let at = self.label(depth)?;
                    let types = self.label_types(at);
                    if types.len() != arity {
                        return self.err("type mismatch: the labels of br_table differ in arity");
                    }
                    // Check the operands against every label, leaving them in place.
                    let saved = self.opds.clone();
                    self.pop_all(&types)?;
                    self.opds = saved;
                    let k = Self::slots_of(&types);
                    from = self.top_slot().saturating_sub(k);
                    entries.push(BrEntry { target: self.ctrls[at].start, to: self.ctrls[at].slot, n: k });
                }
                if self.live() {
                    for (i, &depth) in depths.iter().enumerate() {
                        let at = self.label(depth)?;
                        if self.ctrls[at].kind != Kind::Loop {
                            self.ctrls[at].fixups.push(Fixup::Table(table, i));
                        }
                    }
                    self.f.br_tables.push(entries);
                    self.emit(Instr::BrTable { c, table: table as u32, from });
                }
                self.unreachable();
            }
            0x0f => {
                let results = self.ctrls[0].results.clone();
                self.settle();
                self.pop_all(&results)?;
                let from = self.top_slot();
                self.emit(Instr::Return { from, n: self.f.results });
                self.unreachable();
            }
            0x10 | 0x12 => {
                let f = self.r.u32()?;
                if f as usize >= self.m.funcs.len() {
                    return self.err(format!("unknown function {f}"));
                }
                let ty = self.m.func_type(f).clone();
                let base = self.operands_at_base(&ty.params)?;
                if op == 0x10 {
                    self.push_all(&ty.results);
                    self.emit(Instr::Call { f, base });
                } else {
                    self.check_tail_results(&ty.results)?;
                    self.emit(Instr::ReturnCall { f, base });
                    self.unreachable();
                }
            }
            0x11 | 0x13 => {
                let ty = self.r.u32()?;
                let (table, elem, at) = self.table()?;
                if !self.m.is_subtype(elem, ValType::FuncRef) {
                    return self.err("type mismatch: call_indirect needs a table of funcref");
                }
                let Some(t) = self.m.func_type_at(ty).cloned() else {
                    return self.err(format!("unknown function type {ty}"));
                };
                let idx = self.read(at)?;
                let base = self.operands_at_base(&t.params)?;
                self.f.indirect.push(IndirectSite { ty, table, idx });
                let site = self.f.indirect.len() as u32 - 1;
                if op == 0x11 {
                    self.push_all(&t.results);
                    self.emit(Instr::CallIndirect { site, base });
                } else {
                    self.check_tail_results(&t.results)?;
                    self.emit(Instr::ReturnCallIndirect { site, base });
                    self.unreachable();
                }
            }
            0x08 => {
                let tag = self.r.u32()?;
                let Some(&t) = self.m.tags.get(tag as usize) else {
                    return self.err(format!("unknown tag {tag}"));
                };
                let params = self.m.func_type_at(t).expect("validated tag type").params.clone();
                let base = self.operands_at_base(&params)?;
                self.emit(Instr::Throw { tag, base });
                self.unreachable();
            }
            0x0a => {
                let s = self.read(ValType::ExnRef)?;
                self.emit(Instr::ThrowRef { s });
                self.unreachable();
            }
            0x1f => self.try_table()?,
            0x1a => {
                self.pop_any()?;
            }
            0x1b | 0x1c => {
                let typed = if op == 0x1c {
                    if self.r.u32()? != 1 {
                        return self.err("invalid result arity: select takes one type");
                    }
                    Some(self.r.val_type_checked(self.m.type_defs.len())?)
                } else {
                    None
                };
                let c = self.read(I32)?;
                let ob = self.pop_any()?;
                let oa = self.pop_any()?;
                let t = match typed {
                    Some(t) => {
                        if ob.ty.is_some_and(|x| !self.m.is_subtype(x, t)) || oa.ty.is_some_and(|x| !self.m.is_subtype(x, t)) {
                            return self.err("type mismatch: the operands of select differ from its type");
                        }
                        Some(t)
                    }
                    None => {
                        if oa.ty.is_some_and(ValType::is_ref) || ob.ty.is_some_and(ValType::is_ref) {
                            return self.err("type mismatch: select without a type takes numbers");
                        }
                        if let (Some(a), Some(b)) = (oa.ty, ob.ty)
                            && a != b
                        {
                            return self.err("type mismatch: the operands of select differ in type");
                        }
                        oa.ty.or(ob.ty)
                    }
                };
                let b = self.slot_of(ob);
                self.put(oa.home, oa);
                let d = self.push_src(t, Src::Home);
                debug_assert!(!self.live() || d == oa.home);
                self.emit(if t == Some(V128) { Instr::Select2 { d, b, c } } else { Instr::Select { d, b, c } });
            }
            0x20 => {
                let (idx, s, t) = self.local_idx()?;
                if !self.local_init[idx] {
                    return self.err(format!("uninitialized local {idx}"));
                }
                self.push_src(Some(t), Src::Local(s));
            }
            0x21 | 0x22 => {
                let (idx, x, t) = self.local_idx()?;
                let o = self.pop_opd(t)?;
                if !self.local_init[idx] {
                    self.local_init[idx] = true;
                    if let Some(c) = self.ctrls.last_mut() {
                        c.inited_locals.push(idx as u32);
                    }
                }
                let pending = self.opds.iter().any(|p| p.src == Src::Local(x));
                let fresh = o.src == Src::Home && self.last_def.is_some_and(|(i, h)| h == o.home && i + 1 == self.f.instrs.len());
                if fresh && !pending && self.live() {
                    // The instruction that made the value writes the local instead.
                    let i = self.last_def.expect("checked").0;
                    let d = dest_mut(&mut self.f.instrs[i]).expect("a definition");
                    *d = x;
                    self.last_def = None;
                    if op == 0x22 {
                        self.push_src(Some(t), Src::Local(x));
                    }
                } else {
                    if o.src != Src::Local(x) {
                        self.settle_local(x);
                        self.put(x, o);
                    }
                    if op == 0x22 {
                        let src = if o.src == Src::Home { Src::Local(x) } else { o.src };
                        self.push_src(Some(t), src);
                    }
                }
            }
            0x23 | 0x24 => {
                let i = self.r.u32()?;
                let Some(&g) = self.m.globals.get(i as usize) else {
                    return self.err(format!("unknown global {i}"));
                };
                let wide = g.ty == V128;
                if op == 0x23 {
                    let d = self.push(g.ty);
                    self.emit_def(if wide { Instr::GlobalGet2 { d, g: i } } else { Instr::GlobalGet { d, g: i } });
                } else {
                    if !g.mutable {
                        return self.err("global is immutable");
                    }
                    let s = self.read(g.ty)?;
                    self.emit(if wide { Instr::GlobalSet2 { s, g: i } } else { Instr::GlobalSet { s, g: i } });
                }
            }
            0x25 => {
                let (t, elem, at) = self.table()?;
                let i = self.read(at)?;
                let d = self.push(elem);
                self.emit_def(Instr::TableGet { d, i, t });
            }
            0x26 => {
                let (t, elem, at) = self.table()?;
                let v = self.read(elem)?;
                let i = self.read(at)?;
                self.emit(Instr::TableSet { i, v, t });
            }
            0x28 => self.load(2, I32, MemOp::Load { bytes: 4, signed: false, to64: false }, |d, a, o| Instr::I32Load { d, a, o })?,
            0x29 => self.load(3, I64, MemOp::Load { bytes: 8, signed: false, to64: true }, |d, a, o| Instr::I64Load { d, a, o })?,
            0x2a => self.load(2, F32, MemOp::Load { bytes: 4, signed: false, to64: false }, |d, a, o| Instr::F32Load { d, a, o })?,
            0x2b => self.load(3, F64, MemOp::Load { bytes: 8, signed: false, to64: true }, |d, a, o| Instr::F64Load { d, a, o })?,
            0x2c => self.load(0, I32, MemOp::Load { bytes: 1, signed: true, to64: false }, |d, a, o| Instr::I32Load8S { d, a, o })?,
            0x2d => self.load(0, I32, MemOp::Load { bytes: 1, signed: false, to64: false }, |d, a, o| Instr::I32Load8U { d, a, o })?,
            0x2e => self.load(1, I32, MemOp::Load { bytes: 2, signed: true, to64: false }, |d, a, o| Instr::I32Load16S { d, a, o })?,
            0x2f => self.load(1, I32, MemOp::Load { bytes: 2, signed: false, to64: false }, |d, a, o| Instr::I32Load16U { d, a, o })?,
            0x30 => self.load(0, I64, MemOp::Load { bytes: 1, signed: true, to64: true }, |d, a, o| Instr::I64Load8S { d, a, o })?,
            0x31 => self.load(0, I64, MemOp::Load { bytes: 1, signed: false, to64: true }, |d, a, o| Instr::I64Load8U { d, a, o })?,
            0x32 => self.load(1, I64, MemOp::Load { bytes: 2, signed: true, to64: true }, |d, a, o| Instr::I64Load16S { d, a, o })?,
            0x33 => self.load(1, I64, MemOp::Load { bytes: 2, signed: false, to64: true }, |d, a, o| Instr::I64Load16U { d, a, o })?,
            0x34 => self.load(2, I64, MemOp::Load { bytes: 4, signed: true, to64: true }, |d, a, o| Instr::I64Load32S { d, a, o })?,
            0x35 => self.load(2, I64, MemOp::Load { bytes: 4, signed: false, to64: true }, |d, a, o| Instr::I64Load32U { d, a, o })?,
            0x36 => self.store(2, I32, MemOp::Store { bytes: 4 }, |a, v, o| Instr::I32Store { a, v, o })?,
            0x37 => self.store(3, I64, MemOp::Store { bytes: 8 }, |a, v, o| Instr::I64Store { a, v, o })?,
            0x38 => self.store(2, F32, MemOp::Store { bytes: 4 }, |a, v, o| Instr::I32Store { a, v, o })?,
            0x39 => self.store(3, F64, MemOp::Store { bytes: 8 }, |a, v, o| Instr::I64Store { a, v, o })?,
            0x3a => self.store(0, I32, MemOp::Store { bytes: 1 }, |a, v, o| Instr::I32Store8 { a, v, o })?,
            0x3b => self.store(1, I32, MemOp::Store { bytes: 2 }, |a, v, o| Instr::I32Store16 { a, v, o })?,
            0x3c => self.store(0, I64, MemOp::Store { bytes: 1 }, |a, v, o| Instr::I64Store8 { a, v, o })?,
            0x3d => self.store(1, I64, MemOp::Store { bytes: 2 }, |a, v, o| Instr::I64Store16 { a, v, o })?,
            0x3e => self.store(2, I64, MemOp::Store { bytes: 4 }, |a, v, o| Instr::I64Store32 { a, v, o })?,
            0x3f => {
                let (mem, at) = self.memory()?;
                let d = self.push(at);
                self.emit_def(Instr::MemorySize { d, mem });
            }
            0x40 => {
                let (mem, at) = self.memory()?;
                let s = self.read(at)?;
                let d = self.push(at);
                self.emit_def(Instr::MemoryGrow { d, s, mem });
            }
            0x41 => {
                let v = self.r.s32()?;
                self.push_src(Some(I32), Src::Const(v as u32 as u64));
            }
            0x42 => {
                let v = self.r.s64()?;
                self.push_src(Some(I64), Src::Const(v as u64));
            }
            0x43 => {
                let v = self.r.f32_bits()?;
                self.push_src(Some(F32), Src::Const(u64::from(v)));
            }
            0x44 => {
                let v = self.r.f64_bits()?;
                self.push_src(Some(F64), Src::Const(v));
            }
            0xd0 => {
                let t = self.r.ref_type_heap(self.m.type_defs.len())?;
                self.push_src(Some(t), Src::Const(0));
            }
            0xd1 => {
                let o = self.pop_any()?;
                if o.ty.is_some_and(|t| !t.is_ref()) {
                    return self.err("type mismatch: ref.is_null takes a reference");
                }
                let a = self.slot_of(o);
                let d = self.push(I32);
                self.emit_def(Instr::RefIsNull { d, a });
            }
            0xd2 => {
                let f = self.r.u32()?;
                if f as usize >= self.m.funcs.len() {
                    return self.err(format!("unknown function {f}"));
                }
                if !self.m.declared[f as usize] {
                    return self.err(format!("undeclared function reference {f}"));
                }
                let d = self.push(ValType::make_ref(false, HeapType::Concrete(self.m.funcs[f as usize])));
                self.emit_def(Instr::RefFunc { d, f });
            }
            0xfc => self.prefixed()?,
            0xfd => self.simd()?,
            0x06 => {
                let (params, results) = self.block_type()?;
                self.settle();
                self.pop_all(&params)?;
                let h = self.live().then(|| {
                    self.f.handlers.push(Handler { start: self.here(), end: u32::MAX, catches: Vec::new(), delegate: None });
                    self.f.handlers.len() - 1
                });
                self.push_ctrl(Kind::Try, params, results);
                self.ctrls.last_mut().expect("pushed").handler = h;
            }
            0x07 | 0x19 => self.legacy_catch(op == 0x19)?,
            0x09 => {
                let depth = self.r.u32()?;
                let at = self.label(depth)?;
                let Some(s) = self.ctrls[at].exn_slot else {
                    return self.err("invalid rethrow label: not a catch block");
                };
                self.emit(Instr::ThrowRef { s });
                self.unreachable();
            }
            0x14 | 0x15 => {
                let ty = self.r.u32()?;
                let Some(t) = self.m.func_type_at(ty).cloned() else {
                    return self.err(format!("unknown function type {ty}"));
                };
                let fref = self.read(ValType::make_ref(true, HeapType::Concrete(ty)))?;
                let base = self.operands_at_base(&t.params)?;
                if op == 0x14 {
                    self.push_all(&t.results);
                    self.emit(Instr::CallRef { fref, base });
                } else {
                    self.check_tail_results(&t.results)?;
                    self.emit(Instr::ReturnCallRef { fref, base });
                    self.unreachable();
                }
            }
            0xd3 => {
                let b = self.read(ValType::GcRef(0x6d))?;
                let a = self.read(ValType::GcRef(0x6d))?;
                let d = self.push(I32);
                self.emit_def(Instr::RefEq { d, a, b });
            }
            0xd4 => {
                let o = self.pop_any()?;
                let res_ty = match o.ty {
                    None => None,
                    Some(t) => match t.as_ref() {
                        Some((_, ht)) => Some(ValType::make_ref(false, ht)),
                        None => return self.err("type mismatch: ref.as_non_null takes a reference"),
                    },
                };
                let a = self.slot_of(o);
                let d = self.push_src(res_ty, Src::Home);
                self.emit_def(Instr::RefAsNonNull { d, a });
            }
            0xd5 => {
                let depth = self.r.u32()?;
                let at = self.label(depth)?;
                let types = self.label_types(at);
                let o = self.pop_any()?;
                let non_null_ty = match o.ty {
                    None => None,
                    Some(t) => match t.as_ref() {
                        Some((_, ht)) => Some(ValType::make_ref(false, ht)),
                        None => return self.err("type mismatch: br_on_null takes a reference"),
                    },
                };
                let r_slot = self.slot_of(o);
                self.settle();
                self.pop_all(&types)?;
                self.push_all(&types);
                let target = self.ctrls[at].start;
                if self.live() && self.needs_move(at, &types) {
                    self.emit(Instr::JumpIfRefNonNull { c: r_slot, t: 0 });
                    let skip = self.f.instrs.len() - 1;
                    self.move_to_label(at, &types);
                    self.jump_to(at);
                    let here = self.here();
                    self.patch(&Fixup::Instr(skip), here);
                } else {
                    self.emit(Instr::JumpIfRefNull { c: r_slot, t: target });
                    self.branch_emitted(at);
                }
                let d = self.push_src(non_null_ty, Src::Home);
                self.copy(d, r_slot, non_null_ty);
            }
            0xd6 => {
                let depth = self.r.u32()?;
                let at = self.label(depth)?;
                let types = self.label_types(at);
                let Some(&label_ref) = types.last() else {
                    return self.err("type mismatch: br_on_non_null label must take at least one value");
                };
                let o = self.pop_any()?;
                let non_null_ty = match o.ty {
                    None => None,
                    Some(t) => match t.as_ref() {
                        Some((_, ht)) => {
                            let nn = ValType::make_ref(false, ht);
                            if !self.m.is_subtype(nn, label_ref) {
                                return self.err(format!("type mismatch: expected {}, found {}", label_ref.name(), nn.name()));
                            }
                            Some(nn)
                        }
                        None => return self.err("type mismatch: br_on_non_null takes a reference"),
                    },
                };
                self.put(o.home, o);
                let r_slot = o.home;
                let prefix = &types[..types.len() - 1];
                self.settle();
                self.pop_all(prefix)?;
                self.push_all(prefix);
                self.push_src(non_null_ty, Src::Home);
                let target = self.ctrls[at].start;
                if self.live() && self.needs_move(at, &types) {
                    self.emit(Instr::JumpIfRefNull { c: r_slot, t: 0 });
                    let skip = self.f.instrs.len() - 1;
                    self.move_to_label(at, &types);
                    self.jump_to(at);
                    let here = self.here();
                    self.patch(&Fixup::Instr(skip), here);
                } else {
                    self.emit(Instr::JumpIfRefNonNull { c: r_slot, t: target });
                    self.branch_emitted(at);
                }
                self.opds.pop();
            }
            0xfb => self.gc()?,
            0xfe => self.atomic()?,
            _ => {
                if !self.numeric(u32::from(op))? {
                    return self.err(format!("illegal opcode 0x{op:02x}"));
                }
            }
        }
        Ok(())
    }

    /// `catch` or `catch_all` of a legacy `try`.
    fn legacy_catch(&mut self, all: bool) -> Res<()> {
        let tag = if all { 0 } else { self.r.u32()? };
        let params = if all {
            Vec::new()
        } else {
            let Some(&t) = self.m.tags.get(tag as usize) else {
                return self.err(format!("unknown tag {tag}"));
            };
            self.m.func_type_at(t).expect("validated tag type").params.clone()
        };
        self.settle();
        let mut c = self.pop_ctrl()?;
        match c.kind {
            Kind::Try => {}
            Kind::Catch if !c.catch_all => {
                self.opds.pop();
            }
            _ => return self.err("catch without a matching try"),
        }
        // The end of the try block, or of the catch before: on to the end.
        if !c.unreachable && !c.dead {
            self.f.instrs.push(Instr::Jump(0));
            c.fixups.push(Fixup::Instr(self.f.instrs.len() - 1));
        }
        let here = self.here();
        if let Some(h) = c.handler {
            if c.kind == Kind::Try {
                self.f.handlers[h].end = here;
            }
            self.f.handlers[h].catches.push(Catch { kind: if all { 5 } else { 4 }, tag, target: here, to: c.slot });
        }
        // The caught exception sits under the block's operands.
        self.opds.push(Opd { ty: Some(ValType::ExnRef), home: c.slot, src: Src::Home });
        self.f.frame = self.f.frame.max(c.slot + 1);
        self.push_ctrl(Kind::Catch, params, c.results);
        let top = self.ctrls.last_mut().expect("pushed");
        top.slot = c.slot;
        top.exn_slot = Some(c.slot);
        top.fixups = c.fixups;
        top.handler = c.handler;
        top.dead = c.dead;
        top.hmark = c.hmark;
        top.catch_all = all;
        Ok(())
    }

    /// A tail call must return what the caller returns.
    fn check_tail_results(&self, results: &[ValType]) -> Res<()> {
        let want = &self.ctrls[0].results;
        if results.len() != want.len() || !results.iter().zip(want).all(|(&g, &w)| self.m.is_subtype(g, w)) {
            return self.err("type mismatch: a tail call must return what the function returns");
        }
        Ok(())
    }

    fn try_table(&mut self) -> Res<()> {
        let (params, results) = self.block_type()?;
        let n = self.r.count()?;
        let mut catches = Vec::with_capacity(n);
        let mut labels = Vec::with_capacity(n);
        for _ in 0..n {
            let kind = self.r.byte()?;
            if kind > 3 {
                return self.err("malformed catch clause");
            }
            let mut payload = Vec::new();
            let mut tag = 0;
            if kind < 2 {
                tag = self.r.u32()?;
                let Some(&t) = self.m.tags.get(tag as usize) else {
                    return self.err(format!("unknown tag {tag}"));
                };
                payload = self.m.func_type_at(t).expect("validated tag type").params.clone();
            }
            if kind & 1 == 1 {
                payload.push(ValType::make_ref(false, HeapType::Exn));
            }
            let depth = self.r.u32()?;
            let at = self.label(depth)?;
            let want = self.label_types(at);
            if payload.len() != want.len() || !payload.iter().zip(&want).all(|(&g, &w)| self.m.is_subtype(g, w)) {
                return self.err("type mismatch: the catch clause's values do not fit its label");
            }
            catches.push(Catch { kind, tag, target: self.ctrls[at].start, to: self.ctrls[at].slot });
            labels.push(at);
        }
        self.settle();
        self.pop_all(&params)?;
        let live = self.live();
        let h = self.f.handlers.len();
        if live {
            for (i, &at) in labels.iter().enumerate() {
                if self.ctrls[at].kind != Kind::Loop {
                    self.ctrls[at].fixups.push(Fixup::Catch(h, i));
                }
            }
            self.f.handlers.push(Handler { start: self.here(), end: 0, catches, delegate: None });
        }
        self.push_ctrl(Kind::TryTable, params, results);
        if live {
            self.ctrls.last_mut().expect("pushed").handler = Some(h);
        }
        Ok(())
    }

    fn cast_site(&mut self, nullable: bool, heap: HeapType) -> u32 {
        self.f.casts.push(CastSite { nullable, heap });
        self.f.casts.len() as u32 - 1
    }

    /// The 0xfb instructions (the garbage collection proposal).
    fn gc(&mut self) -> Res<()> {
        use ValType::I32;
        let op = self.r.u32()?;
        match op {
            // struct.new $x: [field_0, ..., field_{n-1}] -> [(ref $x)]
            0x00 => {
                let ty = self.r.u32()?;
                let Some(fields) = self.m.struct_type_at(ty) else {
                    return self.err(format!("type {ty} is not a struct type"));
                };
                let types: Vec<ValType> = fields.iter().map(|f| f.storage.unpacked()).collect();
                let base = self.operands_at_base(&types)?;
                let d = self.push(ValType::make_ref(false, HeapType::Concrete(ty)));
                debug_assert!(!self.live() || d == base);
                self.emit(Instr::StructNew { base, ty });
            }
            // struct.new_default $x: [] -> [(ref $x)]
            0x01 => {
                let ty = self.r.u32()?;
                let Some(fields) = self.m.struct_type_at(ty) else {
                    return self.err(format!("type {ty} is not a struct type"));
                };
                if !fields.iter().all(|f| f.storage.defaultable()) {
                    return self.err("struct field is not defaultable");
                }
                let d = self.push(ValType::make_ref(false, HeapType::Concrete(ty)));
                self.emit_def(Instr::StructNewDefault { d, ty });
            }
            // struct.get $x $i / struct.get_s $x $i / struct.get_u $x $i
            0x02 | 0x03 | 0x04 => {
                let ty = self.r.u32()?;
                let field_idx = self.r.u32()?;
                let Some(fields) = self.m.struct_type_at(ty) else {
                    return self.err(format!("type {ty} is not a struct type"));
                };
                let Some(&field) = fields.get(field_idx as usize) else {
                    return self.err(format!("unknown struct field {field_idx}"));
                };
                if op == 0x02 && field.storage.is_packed() {
                    return self.err("struct.get requires unpacked struct field");
                }
                if (op == 0x03 || op == 0x04) && !field.storage.is_packed() {
                    return self.err("struct.get_s/u requires packed struct field");
                }
                let off: u32 = fields[..field_idx as usize].iter().map(|f| f.storage.unpacked().slots()).sum();
                let a = self.read(ValType::make_ref(true, HeapType::Concrete(ty)))?;
                let d = self.push(field.storage.unpacked());
                let instr = match (op, field.storage) {
                    (0x02, StorageType::Val(ValType::V128)) => Instr::StructGet2 { d, a, off },
                    (0x02, _) => Instr::StructGet { d, a, off },
                    (0x03, StorageType::I8) => Instr::StructGetS8 { d, a, off },
                    (0x04, StorageType::I8) => Instr::StructGetU8 { d, a, off },
                    (0x03, StorageType::I16) => Instr::StructGetS16 { d, a, off },
                    (0x04, StorageType::I16) => Instr::StructGetU16 { d, a, off },
                    _ => unreachable!(),
                };
                self.emit_def(instr);
            }
            // struct.set $x $i: [(ref null $x), field_ty] -> []
            0x05 => {
                let ty = self.r.u32()?;
                let field_idx = self.r.u32()?;
                let Some(fields) = self.m.struct_type_at(ty) else {
                    return self.err(format!("type {ty} is not a struct type"));
                };
                let Some(&field) = fields.get(field_idx as usize) else {
                    return self.err(format!("unknown struct field {field_idx}"));
                };
                if !field.mutable {
                    return self.err("struct field is immutable");
                }
                let off: u32 = fields[..field_idx as usize].iter().map(|f| f.storage.unpacked().slots()).sum();
                let v = self.read(field.storage.unpacked())?;
                let a = self.read(ValType::make_ref(true, HeapType::Concrete(ty)))?;
                let instr = match field.storage {
                    StorageType::Val(ValType::V128) => Instr::StructSet2 { a, v, off },
                    StorageType::I8 => Instr::StructSet8 { a, v, off },
                    StorageType::I16 => Instr::StructSet16 { a, v, off },
                    StorageType::Val(_) => Instr::StructSet { a, v, off },
                };
                self.emit(instr);
            }
            // array.new $x: [elem, len:i32] -> [(ref $x)]
            0x06 => {
                let ty = self.r.u32()?;
                let Some(field) = self.m.array_type_at(ty) else {
                    return self.err(format!("type {ty} is not an array type"));
                };
                let elem_ty = field.storage.unpacked();
                let base = self.operands_at_base(&[elem_ty, I32])?;
                let d = self.push(ValType::make_ref(false, HeapType::Concrete(ty)));
                debug_assert!(!self.live() || d == base);
                self.emit(Instr::ArrayNew { base, ty });
            }
            // array.new_default $x: [len:i32] -> [(ref $x)]
            0x07 => {
                let ty = self.r.u32()?;
                let Some(field) = self.m.array_type_at(ty) else {
                    return self.err(format!("type {ty} is not an array type"));
                };
                if !field.storage.defaultable() {
                    return self.err("array element type is not defaultable");
                }
                let len = self.read(I32)?;
                let d = self.push(ValType::make_ref(false, HeapType::Concrete(ty)));
                self.emit_def(Instr::ArrayNewDefault { d, len, ty });
            }
            // array.new_fixed $x $n: [elem^n] -> [(ref $x)]
            0x08 => {
                let ty = self.r.u32()?;
                let n = self.r.u32()?;
                let Some(field) = self.m.array_type_at(ty) else {
                    return self.err(format!("type {ty} is not an array type"));
                };
                let elem_ty = field.storage.unpacked();
                let types = vec![elem_ty; n as usize];
                let base = self.operands_at_base(&types)?;
                let d = self.push(ValType::make_ref(false, HeapType::Concrete(ty)));
                debug_assert!(!self.live() || d == base);
                self.emit(Instr::ArrayNewFixed { base, ty, n });
            }
            // array.new_data $x $d: [offset:i32, len:i32] -> [(ref $x)]
            0x09 => {
                let ty = self.r.u32()?;
                let seg = self.data_index()?;
                let Some(field) = self.m.array_type_at(ty) else {
                    return self.err(format!("type {ty} is not an array type"));
                };
                if !storage_is_num_or_vec(field.storage) {
                    return self.err("array.new_data requires numeric or vector array element type");
                }
                let base = self.operands_at_base(&[I32, I32])?;
                let d = self.push(ValType::make_ref(false, HeapType::Concrete(ty)));
                debug_assert!(!self.live() || d == base);
                self.emit(Instr::ArrayNewData { base, ty, seg });
            }
            // array.new_elem $x $e: [offset:i32, len:i32] -> [(ref $x)]
            0x0a => {
                let ty = self.r.u32()?;
                let elem = self.elem_index()?;
                let Some(field) = self.m.array_type_at(ty) else {
                    return self.err(format!("type {ty} is not an array type"));
                };
                let StorageType::Val(elem_ty) = field.storage else {
                    return self.err("array.new_elem requires reference array element type");
                };
                if !elem_ty.is_ref() || !self.m.is_subtype(self.m.elements[elem as usize].ty, elem_ty) {
                    return self.err("type mismatch: element segment does not match array type");
                }
                let base = self.operands_at_base(&[I32, I32])?;
                let d = self.push(ValType::make_ref(false, HeapType::Concrete(ty)));
                debug_assert!(!self.live() || d == base);
                self.emit(Instr::ArrayNewElem { base, ty, elem });
            }
            // array.get $x / array.get_s $x / array.get_u $x
            0x0b | 0x0c | 0x0d => {
                let ty = self.r.u32()?;
                let Some(field) = self.m.array_type_at(ty) else {
                    return self.err(format!("type {ty} is not an array type"));
                };
                if op == 0x0b && field.storage.is_packed() {
                    return self.err("array.get requires unpacked array field");
                }
                if (op == 0x0c || op == 0x0d) && !field.storage.is_packed() {
                    return self.err("array.get_s/u requires packed array field");
                }
                let i = self.read(I32)?;
                let a = self.read(ValType::make_ref(true, HeapType::Concrete(ty)))?;
                let res_ty = field.storage.unpacked();
                let d = self.push(res_ty);
                let instr = match (op, field.storage) {
                    (0x0b, StorageType::Val(ValType::V128)) => Instr::ArrayGet2 { d, a, i },
                    (0x0b, _) => Instr::ArrayGet { d, a, i },
                    (0x0c, StorageType::I8) => Instr::ArrayGetS8 { d, a, i },
                    (0x0d, StorageType::I8) => Instr::ArrayGetU8 { d, a, i },
                    (0x0c, StorageType::I16) => Instr::ArrayGetS16 { d, a, i },
                    (0x0d, StorageType::I16) => Instr::ArrayGetU16 { d, a, i },
                    _ => unreachable!(),
                };
                self.emit_def(instr);
            }
            // array.set $x: [(ref null $x), i32, elem] -> []
            0x0e => {
                let ty = self.r.u32()?;
                let Some(field) = self.m.array_type_at(ty) else {
                    return self.err(format!("type {ty} is not an array type"));
                };
                if !field.mutable {
                    return self.err("array is immutable");
                }
                let elem_ty = field.storage.unpacked();
                let v = self.read(elem_ty)?;
                let i = self.read(I32)?;
                let a = self.read(ValType::make_ref(true, HeapType::Concrete(ty)))?;
                self.emit(if elem_ty == ValType::V128 { Instr::ArraySet2 { a, i, v } } else { Instr::ArraySet { a, i, v } });
            }
            // array.len: [(ref null array)] -> [i32]
            0x0f => {
                let a = self.read(ValType::GcRef(0x6a))?;
                let d = self.push(I32);
                self.emit_def(Instr::ArrayLen { d, a });
            }
            // array.fill $x: [(ref null $x), d:i32, val:elem, n:i32] -> []
            0x10 => {
                let ty = self.r.u32()?;
                let Some(field) = self.m.array_type_at(ty) else {
                    return self.err(format!("type {ty} is not an array type"));
                };
                if !field.mutable {
                    return self.err("array is immutable");
                }
                let elem_ty = field.storage.unpacked();
                let base = self.operands_at_base(&[ValType::make_ref(true, HeapType::Concrete(ty)), I32, elem_ty, I32])?;
                self.emit(Instr::ArrayFill { base });
            }
            // array.copy $x $y: [(ref null $x), d:i32, (ref null $y), s:i32, n:i32] -> []
            0x11 => {
                let dst_ty = self.r.u32()?;
                let src_ty = self.r.u32()?;
                let Some(dst_field) = self.m.array_type_at(dst_ty) else {
                    return self.err(format!("type {dst_ty} is not an array type"));
                };
                let Some(src_field) = self.m.array_type_at(src_ty) else {
                    return self.err(format!("type {src_ty} is not an array type"));
                };
                if !dst_field.mutable {
                    return self.err("array is immutable");
                }
                let compat = match (src_field.storage, dst_field.storage) {
                    (StorageType::Val(a), StorageType::Val(b)) => self.m.is_subtype(a, b),
                    (a, b) => a == b,
                };
                if !compat {
                    return self.err("type mismatch: incompatible array types in array.copy");
                }
                let base = self.operands_at_base(&[
                    ValType::make_ref(true, HeapType::Concrete(dst_ty)),
                    I32,
                    ValType::make_ref(true, HeapType::Concrete(src_ty)),
                    I32,
                    I32,
                ])?;
                self.emit(Instr::ArrayCopy { base });
            }
            // array.init_data $x $d: [(ref null $x), d:i32, s:i32, n:i32] -> []
            0x12 => {
                let ty = self.r.u32()?;
                let seg = self.data_index()?;
                let Some(field) = self.m.array_type_at(ty) else {
                    return self.err(format!("type {ty} is not an array type"));
                };
                if !field.mutable {
                    return self.err("array is immutable");
                }
                if !storage_is_num_or_vec(field.storage) {
                    return self.err("array.init_data requires numeric or vector array element type");
                }
                let base = self.operands_at_base(&[ValType::make_ref(true, HeapType::Concrete(ty)), I32, I32, I32])?;
                self.emit(Instr::ArrayInitData { base, seg });
            }
            // array.init_elem $x $e: [(ref null $x), d:i32, s:i32, n:i32] -> []
            0x13 => {
                let ty = self.r.u32()?;
                let elem = self.elem_index()?;
                let Some(field) = self.m.array_type_at(ty) else {
                    return self.err(format!("type {ty} is not an array type"));
                };
                if !field.mutable {
                    return self.err("array is immutable");
                }
                let StorageType::Val(elem_ty) = field.storage else {
                    return self.err("array.init_elem requires reference array element type");
                };
                if !elem_ty.is_ref() || !self.m.is_subtype(self.m.elements[elem as usize].ty, elem_ty) {
                    return self.err("type mismatch: element segment does not match array type");
                }
                let base = self.operands_at_base(&[ValType::make_ref(true, HeapType::Concrete(ty)), I32, I32, I32])?;
                self.emit(Instr::ArrayInitElem { base, elem });
            }
            // ref.test ht / ref.test null ht
            0x14 | 0x15 => {
                let ht = self.r.heap_type_checked(self.m.type_defs.len())?;
                let top = ValType::make_ref(true, self.m.top_heap_type(ht));
                let a = self.read(top)?;
                let d = self.push(I32);
                let site = self.cast_site(op == 0x15, ht);
                self.emit_def(Instr::RefTest { d, a, site });
            }
            // ref.cast ht / ref.cast null ht
            0x16 | 0x17 => {
                let ht = self.r.heap_type_checked(self.m.type_defs.len())?;
                let nullable = op == 0x17;
                let top = ValType::make_ref(true, self.m.top_heap_type(ht));
                let a = self.read(top)?;
                let d = self.push(ValType::make_ref(nullable, ht));
                let site = self.cast_site(nullable, ht);
                self.emit_def(Instr::RefCast { d, a, site });
            }
            // br_on_cast / br_on_cast_fail
            0x18 | 0x19 => {
                let flags = self.r.byte()?;
                if flags > 3 {
                    return self.err("malformed br_on_cast flags");
                }
                let depth = self.r.u32()?;
                let ht1 = self.r.heap_type_checked(self.m.type_defs.len())?;
                let ht2 = self.r.heap_type_checked(self.m.type_defs.len())?;
                let null1 = flags & 1 != 0;
                let null2 = flags & 2 != 0;
                let rt1 = ValType::make_ref(null1, ht1);
                let rt2 = ValType::make_ref(null2, ht2);
                if !self.m.is_subtype(rt2, rt1) {
                    return self.err("type mismatch: br_on_cast target type is not a subtype of source type");
                }
                let diff_ty = ValType::make_ref(null1 && !null2, ht1);
                let at = self.label(depth)?;
                let label_types = self.label_types(at);
                let Some(&label_ref) = label_types.last() else {
                    return self.err("type mismatch: br_on_cast label must take at least one value");
                };
                let (br_ref_ty, fall_ref_ty) = if op == 0x18 { (rt2, diff_ty) } else { (diff_ty, rt2) };
                if !self.m.is_subtype(br_ref_ty, label_ref) {
                    return self.err(format!("type mismatch: expected {}, found {}", label_ref.name(), br_ref_ty.name()));
                }
                let o = self.pop_opd(rt1)?;
                self.put(o.home, o);
                let a = o.home;
                let prefix = &label_types[..label_types.len() - 1];
                self.settle();
                self.pop_all(prefix)?;
                self.push_all(prefix);
                self.push(fall_ref_ty);
                let site = self.cast_site(null2, ht2);
                let target = self.ctrls[at].start;
                if self.live() && self.needs_move(at, &label_types) {
                    let skip_instr = if op == 0x18 {
                        Instr::BrOnCastFail { a, t: 0, site }
                    } else {
                        Instr::BrOnCast { a, t: 0, site }
                    };
                    self.emit(skip_instr);
                    let skip = self.f.instrs.len() - 1;
                    self.move_to_label(at, &label_types);
                    self.jump_to(at);
                    let here = self.here();
                    self.patch(&Fixup::Instr(skip), here);
                } else {
                    let br_instr = if op == 0x18 {
                        Instr::BrOnCast { a, t: target, site }
                    } else {
                        Instr::BrOnCastFail { a, t: target, site }
                    };
                    self.emit(br_instr);
                    self.branch_emitted(at);
                }
            }
            // any.convert_extern: [externref] -> [anyref]
            0x1a => {
                let a = self.read(ValType::ExternRef)?;
                let d = self.push(ValType::GcRef(0x6e));
                self.copy(d, a, Some(ValType::GcRef(0x6e)));
            }
            // extern.convert_any: [anyref] -> [externref]
            0x1b => {
                let a = self.read(ValType::GcRef(0x6e))?;
                let d = self.push(ValType::ExternRef);
                self.copy(d, a, Some(ValType::ExternRef));
            }
            // ref.i31: [i32] -> [(ref i31)]
            0x1c => {
                let a = self.read(I32)?;
                let d = self.push(ValType::make_ref(false, HeapType::I31));
                self.emit_def(Instr::RefI31 { d, a });
            }
            // i31.get_s: [i31ref] -> [i32]
            0x1d => {
                let a = self.read(ValType::GcRef(0x6c))?;
                let d = self.push(I32);
                self.emit_def(Instr::I31GetS { d, a });
            }
            // i31.get_u: [i31ref] -> [i32]
            0x1e => {
                let a = self.read(ValType::GcRef(0x6c))?;
                let d = self.push(I32);
                self.emit_def(Instr::I31GetU { d, a });
            }
            _ => return self.err(format!("opcode 0xfb 0x{op:02x} is not supported (the garbage collection proposal)")),
        }
        Ok(())
    }

    /// The 0xfe instructions (the threads proposal).
    fn atomic(&mut self) -> Res<()> {
        use ValType::{I32, I64};
        let op = self.r.u32()?;
        if op == 3 {
            if self.r.byte()? != 0 {
                return self.err("malformed atomic.fence: zero byte expected");
            }
            self.emit(Instr::AtomicFence);
            return Ok(());
        }
        // The seven sizes of the load, store and read-modify-write groups:
        // (type, bytes, natural alignment).
        const SIZES: [(ValType, u8, u32); 7] = [(I32, 4, 2), (I64, 8, 3), (I32, 1, 0), (I32, 2, 1), (I64, 1, 0), (I64, 2, 1), (I64, 4, 2)];
        let (natural, params, result, mop): (u32, Vec<ValType>, Option<ValType>, MemOp) = match op {
            0 => (2, vec![I32], Some(I32), MemOp::Notify),
            1 => (2, vec![I32, I64], Some(I32), MemOp::Wait { bytes: 4 }),
            2 => (3, vec![I64, I64], Some(I32), MemOp::Wait { bytes: 8 }),
            0x10..=0x16 => {
                let (t, b, n) = SIZES[[0, 1, 2, 3, 4, 5, 6][(op - 0x10) as usize]];
                (n, vec![], Some(t), MemOp::AtomicLoad { bytes: b })
            }
            0x17..=0x1d => {
                let (t, b, n) = SIZES[(op - 0x17) as usize];
                (n, vec![t], None, MemOp::AtomicStore { bytes: b })
            }
            0x1e..=0x47 => {
                let (group, v) = ((op - 0x1e) / 7, (op - 0x1e) % 7);
                let (t, b, n) = SIZES[v as usize];
                (n, vec![t], Some(t), MemOp::AtomicRmw { bytes: b, op: group as u8 })
            }
            0x48..=0x4e => {
                let (t, b, n) = SIZES[(op - 0x48) as usize];
                (n, vec![t, t], Some(t), MemOp::AtomicCmpxchg { bytes: b })
            }
            _ => return self.err(format!("illegal opcode 0xfe {op:#x}")),
        };
        let (mem, at, offset) = self.memarg_exact(natural, true)?;
        let mut types = vec![at];
        types.extend(params);
        let base = self.operands_at_base(&types)?;
        if let Some(t) = result {
            self.push(t);
        }
        let site = self.site(mem, offset, mop, 0, 0);
        self.emit(Instr::Atomic { base, site });
        Ok(())
    }

    fn prefixed(&mut self) -> Res<()> {
        use ValType::{I32, I64};
        let op = self.r.u32()?;
        match op {
            0..=7 => {
                self.numeric(0xfc00 + op)?;
            }
            8 => {
                let seg = self.data_index()?;
                let (mem, at) = self.memory()?;
                let base = self.operands_at_base(&[at, I32, I32])?;
                self.emit(Instr::MemoryInit { base, seg, mem });
            }
            9 => {
                let seg = self.data_index()?;
                self.emit(Instr::DataDrop(seg));
            }
            10 => {
                let (dst, a) = self.memory()?;
                let (src, b) = self.memory()?;
                let n = if a == I64 && b == I64 { I64 } else { I32 };
                let base = self.operands_at_base(&[a, b, n])?;
                self.emit(Instr::MemoryCopy { base, dst, src });
            }
            11 => {
                let (mem, at) = self.memory()?;
                let base = self.operands_at_base(&[at, I32, at])?;
                self.emit(Instr::MemoryFill { base, mem });
            }
            12 => {
                let elem = self.elem_index()?;
                let (table, t, at) = self.table()?;
                if !self.m.is_subtype(self.m.elements[elem as usize].ty, t) {
                    return self.err("type mismatch: the element segment and the table differ in type");
                }
                let base = self.operands_at_base(&[at, I32, I32])?;
                self.emit(Instr::TableInit { base, elem, table });
            }
            13 => {
                let elem = self.elem_index()?;
                self.emit(Instr::ElemDrop(elem));
            }
            14 => {
                let (dst, a, x) = self.table()?;
                let (src, b, y) = self.table()?;
                if !self.m.is_subtype(b, a) {
                    return self.err("type mismatch: the tables of table.copy differ in type");
                }
                let n = if x == I64 && y == I64 { I64 } else { I32 };
                let base = self.operands_at_base(&[x, y, n])?;
                self.emit(Instr::TableCopy { base, dst, src });
            }
            15 => {
                let (t, elem, at) = self.table()?;
                let base = self.operands_at_base(&[elem, at])?;
                self.push(at);
                self.emit(Instr::TableGrow { base, t });
            }
            16 => {
                let (t, _, at) = self.table()?;
                let d = self.push(at);
                self.emit_def(Instr::TableSize { d, t });
            }
            17 => {
                let (t, elem, at) = self.table()?;
                let base = self.operands_at_base(&[at, elem, at])?;
                self.emit(Instr::TableFill { base, t });
            }
            // The wide arithmetic proposal.
            19..=22 => {
                let params: &[ValType] = if op < 21 { &[I64, I64, I64, I64] } else { &[I64, I64] };
                let base = self.operands_at_base(params)?;
                self.push_all(&[I64, I64]);
                self.emit(Instr::Wide { base, op });
            }
            _ => return self.err(format!("illegal opcode 0xfc {op}")),
        }
        Ok(())
    }

    fn simd(&mut self) -> Res<()> {
        use ValType::{F32, F64, I32, I64, V128};
        let op = self.r.u32()?;
        match op {
            0 => self.load(4, V128, MemOp::V128Load, |d, a, o| Instr::V128Load { d, a, o })?,
            1..=6 => {
                let bytes = 1 << ((op - 1) / 2);
                self.mem_slow(3, MemOp::LoadExtend { bytes, signed: op % 2 == 1 })?;
            }
            7..=10 => self.mem_slow(op - 7, MemOp::LoadSplat { bytes: 1 << (op - 7) })?,
            11 => self.store(4, V128, MemOp::V128Store, |a, v, o| Instr::V128Store { a, v, o })?,
            12 => {
                let b = self.r.bytes(16)?;
                let k = u128::from_le_bytes(b.try_into().expect("16 bytes"));
                self.f.v128s.push(k);
                let k = self.f.v128s.len() as u32 - 1;
                let d = self.push(V128);
                self.emit_def(Instr::ConstV128 { d, k });
            }
            13 => {
                let b = self.r.bytes(16)?;
                if b.iter().any(|&l| l >= 32) {
                    return self.err("invalid lane index");
                }
                self.f.v128s.push(u128::from_le_bytes(b.try_into().expect("16 bytes")));
                let k = self.f.v128s.len() as u32 - 1;
                let b = self.read(V128)?;
                let d = self.read_home(V128)?;
                self.push(V128);
                self.emit(Instr::Shuffle { d, b, k });
            }
            21..=34 => {
                let lane = self.r.byte()?;
                let (lanes, scalar, replace) = match op {
                    21 | 22 => (16, I32, false),
                    23 => (16, I32, true),
                    24 | 25 => (8, I32, false),
                    26 => (8, I32, true),
                    27 => (4, I32, false),
                    28 => (4, I32, true),
                    29 => (2, I64, false),
                    30 => (2, I64, true),
                    31 => (4, F32, false),
                    32 => (4, F32, true),
                    33 => (2, F64, false),
                    _ => (2, F64, true),
                };
                if lane >= lanes {
                    return self.err("invalid lane index");
                }
                let l = (op << 8) | u32::from(lane);
                if replace {
                    let b = self.read(scalar)?;
                    let d = self.read_home(V128)?;
                    self.push(V128);
                    self.emit(Instr::ReplaceLane { d, b, l });
                } else {
                    let a = self.read(V128)?;
                    let d = self.push(scalar);
                    self.emit_def(Instr::ExtractLane { d, a, l });
                }
            }
            84..=87 => self.mem_slow(op - 84, MemOp::LoadLane { bytes: 1 << (op - 84) })?,
            88..=91 => self.mem_slow(op - 88, MemOp::StoreLane { bytes: 1 << (op - 88) })?,
            92 => self.mem_slow(2, MemOp::LoadZero { bytes: 4 })?,
            93 => self.mem_slow(3, MemOp::LoadZero { bytes: 8 })?,
            _ => {
                if !self.numeric(0xfd0000 + op)? {
                    return self.err(format!("illegal opcode 0xfd {op}"));
                }
            }
        }
        Ok(())
    }

    fn data_index(&mut self) -> Res<u32> {
        let i = self.r.u32()?;
        match self.m.data_count {
            None => self.err("data count section required"),
            Some(n) if i >= n => self.err(format!("unknown data segment {i}")),
            Some(_) => Ok(i),
        }
    }
    fn elem_index(&mut self) -> Res<u32> {
        let i = self.r.u32()?;
        if i as usize >= self.m.elements.len() {
            return self.err(format!("unknown elem segment {i}"));
        }
        Ok(i)
    }
}

fn storage_is_num_or_vec(s: StorageType) -> bool {
    matches!(
        s,
        StorageType::I8 | StorageType::I16 | StorageType::Val(ValType::I32 | ValType::I64 | ValType::F32 | ValType::F64 | ValType::V128)
    )
}

/// The slot an instruction that defines one value writes, for the ones
/// whose destination may be moved (into a local).
fn dest_mut(i: &mut Instr) -> Option<&mut u32> {
    match i {
        Instr::Const { d, .. }
        | Instr::ConstV128 { d, .. }
        | Instr::GlobalGet { d, .. }
        | Instr::GlobalGet2 { d, .. }
        | Instr::TableGet { d, .. }
        | Instr::I32Load { d, .. }
        | Instr::I64Load { d, .. }
        | Instr::F32Load { d, .. }
        | Instr::F64Load { d, .. }
        | Instr::I32Load8S { d, .. }
        | Instr::I32Load8U { d, .. }
        | Instr::I32Load16S { d, .. }
        | Instr::I32Load16U { d, .. }
        | Instr::I64Load8S { d, .. }
        | Instr::I64Load8U { d, .. }
        | Instr::I64Load16S { d, .. }
        | Instr::I64Load16U { d, .. }
        | Instr::I64Load32S { d, .. }
        | Instr::I64Load32U { d, .. }
        | Instr::V128Load { d, .. }
        | Instr::MemAccess { x: d, .. }
        | Instr::MemorySize { d, .. }
        | Instr::MemoryGrow { d, .. }
        | Instr::TableSize { d, .. }
        | Instr::RefIsNull { d, .. }
        | Instr::RefFunc { d, .. }
        | Instr::RefEq { d, .. }
        | Instr::RefAsNonNull { d, .. }
        | Instr::StructNewDefault { d, .. }
        | Instr::StructGet { d, .. }
        | Instr::StructGet2 { d, .. }
        | Instr::StructGetS8 { d, .. }
        | Instr::StructGetU8 { d, .. }
        | Instr::StructGetS16 { d, .. }
        | Instr::StructGetU16 { d, .. }
        | Instr::ArrayNewDefault { d, .. }
        | Instr::ArrayGet { d, .. }
        | Instr::ArrayGet2 { d, .. }
        | Instr::ArrayGetS8 { d, .. }
        | Instr::ArrayGetU8 { d, .. }
        | Instr::ArrayGetS16 { d, .. }
        | Instr::ArrayGetU16 { d, .. }
        | Instr::ArrayLen { d, .. }
        | Instr::RefTest { d, .. }
        | Instr::RefCast { d, .. }
        | Instr::RefI31 { d, .. }
        | Instr::I31GetS { d, .. }
        | Instr::I31GetU { d, .. }
        | Instr::ExtractLane { d, .. }
        | Instr::I32AddImm { d, .. }
        | Instr::I32AndImm { d, .. }
        | Instr::I32ShlImm { d, .. }
        | Instr::I32ShrSImm { d, .. }
        | Instr::I32ShrUImm { d, .. }
        | Instr::I64AddImm { d, .. } => Some(d),
        other => other.numeric_dest(),
    }
}

/// The fused form of a binary operation whose second operand is the
/// constant `k`, if there is one.
fn imm_form(code: u32, k: u64) -> Option<Box<dyn Fn(u32, u32) -> Instr>> {
    let k32 = k as u32;
    Some(match code {
        0x6a => Box::new(move |d, a| Instr::I32AddImm { d, a, k: k32 }),
        0x6b => Box::new(move |d, a| Instr::I32AddImm { d, a, k: k32.wrapping_neg() }),
        0x71 => Box::new(move |d, a| Instr::I32AndImm { d, a, k: k32 }),
        0x74 => Box::new(move |d, a| Instr::I32ShlImm { d, a, k: k32 & 31 }),
        0x75 => Box::new(move |d, a| Instr::I32ShrSImm { d, a, k: k32 & 31 }),
        0x76 => Box::new(move |d, a| Instr::I32ShrUImm { d, a, k: k32 & 31 }),
        0x7c if k as i64 == i64::from(k as i32) => Box::new(move |d, a| Instr::I64AddImm { d, a, k: k32 }),
        0x7d if (k as i64).wrapping_neg() == i64::from((k as i64).wrapping_neg() as i32) => {
            let n = (k as i64).wrapping_neg() as i32 as u32;
            Box::new(move |d, a| Instr::I64AddImm { d, a, k: n })
        }
        _ => return None,
    })
}

/// A comparison followed by a conditional jump, as one instruction: the
/// jump to `t` happens when the comparison holds (`when`) or does not.
fn fuse_compare(i: Instr, when: bool, t: u32) -> Option<Instr> {
    use Instr as I;
    let r = match i {
        I::I32Eqz(r) => {
            return Some(if when { I::JumpIfZ { c: r.a, t } } else { I::JumpIfNz { c: r.a, t } });
        }
        I::I32Eq(r) | I::I32Ne(r) | I::I32LtS(r) | I::I32LtU(r) | I::I32GtS(r) | I::I32GtU(r) | I::I32LeS(r) | I::I32LeU(r) | I::I32GeS(r) | I::I32GeU(r) => r,
        _ => return None,
    };
    let (a, b) = (r.a, r.b);
    // The comparison to jump on: the instruction's, or its negation.
    Some(match (i, when) {
        (I::I32Eq(_), true) | (I::I32Ne(_), false) => I::BrI32Eq { a, b, t },
        (I::I32Ne(_), true) | (I::I32Eq(_), false) => I::BrI32Ne { a, b, t },
        (I::I32LtS(_), true) | (I::I32GeS(_), false) => I::BrI32LtS { a, b, t },
        (I::I32GeS(_), true) | (I::I32LtS(_), false) => I::BrI32GeS { a, b, t },
        (I::I32LtU(_), true) | (I::I32GeU(_), false) => I::BrI32LtU { a, b, t },
        (I::I32GeU(_), true) | (I::I32LtU(_), false) => I::BrI32GeU { a, b, t },
        (I::I32GtS(_), true) | (I::I32LeS(_), false) => I::BrI32GtS { a, b, t },
        (I::I32LeS(_), true) | (I::I32GtS(_), false) => I::BrI32LeS { a, b, t },
        (I::I32GtU(_), true) | (I::I32LeU(_), false) => I::BrI32GtU { a, b, t },
        (I::I32LeU(_), true) | (I::I32GtU(_), false) => I::BrI32LeU { a, b, t },
        _ => return None,
    })
}
