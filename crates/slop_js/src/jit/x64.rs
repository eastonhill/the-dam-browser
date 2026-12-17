//! Zero-dependency x86-64 machine-code assembler (GPR + SSE2 + labels + RIP-relative constants).
//!
//! Targets baseline x86-64 (SSE2 is mandatory on all x86-64 CPUs) and supports both
//! Windows x64 and System V AMD64 calling conventions.

#![allow(dead_code)]

use crate::jit::mem::CodeBuf;

/// 64-bit general-purpose register, numbered by hardware encoding (0..15).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Reg {
    Rax = 0,
    Rcx = 1,
    Rdx = 2,
    Rbx = 3,
    Rsp = 4,
    Rbp = 5,
    Rsi = 6,
    Rdi = 7,
    R8 = 8,
    R9 = 9,
    R10 = 10,
    R11 = 11,
    R12 = 12,
    R13 = 13,
    R14 = 14,
    R15 = 15,
}

impl Reg {
    #[inline(always)]
    pub const fn code(self) -> u8 {
        self as u8
    }
    #[inline(always)]
    pub const fn low(self) -> u8 {
        (self as u8) & 7
    }
    #[inline(always)]
    pub const fn hi(self) -> u8 {
        ((self as u8) >> 3) & 1
    }
}

/// 128-bit XMM register (SSE2), numbered 0..15.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Xmm {
    Xmm0 = 0,
    Xmm1 = 1,
    Xmm2 = 2,
    Xmm3 = 3,
    Xmm4 = 4,
    Xmm5 = 5,
    Xmm6 = 6,
    Xmm7 = 7,
    Xmm8 = 8,
    Xmm9 = 9,
    Xmm10 = 10,
    Xmm11 = 11,
    Xmm12 = 12,
    Xmm13 = 13,
    Xmm14 = 14,
    Xmm15 = 15,
}

impl Xmm {
    #[inline(always)]
    pub const fn low(self) -> u8 {
        (self as u8) & 7
    }
    #[inline(always)]
    pub const fn hi(self) -> u8 {
        ((self as u8) >> 3) & 1
    }
}

/// Condition codes for `jcc`, `setcc`, and `cmovcc` (low 4 bits of opcode).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Cond {
    O = 0x0,
    No = 0x1,
    B = 0x2,  // unsigned <  (also CF=1; ucomisd: < or NaN)
    Ae = 0x3, // unsigned >= (also CF=0; ucomisd: >= and not NaN)
    E = 0x4,  // == / ZF=1
    Ne = 0x5, // != / ZF=0
    Be = 0x6, // unsigned <= (CF=1 or ZF=1; ucomisd: <= or NaN)
    A = 0x7,  // unsigned >  (CF=0 and ZF=0; ucomisd: > and not NaN)
    S = 0x8,  // sign (negative)
    Ns = 0x9, // not sign
    P = 0xA,  // parity (ucomisd: NaN / unordered)
    Np = 0xB, // no parity (ucomisd: ordered)
    L = 0xC,  // signed <
    Ge = 0xD, // signed >=
    Le = 0xE, // signed <=
    G = 0xF,  // signed >
}

/// Memory addressing mode.
#[derive(Copy, Clone, Debug)]
pub enum Mem {
    /// `[base + disp]`
    Base(Reg, i32),
    /// `[base + index * scale + disp]` (`scale` must be 1, 2, 4, or 8; `index` must not be `Rsp`).
    Scaled(Reg, Reg, u8, i32),
}

/// A branch / RIP-relative target inside an [`Asm`].
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct Label(pub usize);

struct Fixup {
    /// Byte offset of the 4-byte `rel32` field to patch.
    patch_at: usize,
    /// Target label.
    label: Label,
}

/// Platform C calling-convention argument registers.
#[cfg(windows)]
pub const C_ARG_REGS: [Reg; 4] = [Reg::Rcx, Reg::Rdx, Reg::R8, Reg::R9];
#[cfg(not(windows))]
pub const C_ARG_REGS: [Reg; 6] = [Reg::Rdi, Reg::Rsi, Reg::Rdx, Reg::Rcx, Reg::R8, Reg::R9];

/// Extra stack space reserved by caller for C calls (32-byte shadow space on Win64).
#[cfg(windows)]
pub const C_SHADOW_SPACE: i32 = 32;
#[cfg(not(windows))]
pub const C_SHADOW_SPACE: i32 = 0;

/// Linear x86-64 code buffer with labels, rel32 fixups, and a trailing constant pool.
pub struct Asm {
    code: Vec<u8>,
    labels: Vec<Option<usize>>,
    fixups: Vec<Fixup>,
    /// 8-byte constants placed at the end of the function (8-byte aligned).
    consts64: Vec<(Label, u64)>,
    /// 16-byte constants placed at the end of the function (16-byte aligned).
    consts128: Vec<(Label, u64, u64)>,
}

impl Default for Asm {
    fn default() -> Self {
        Self::new()
    }
}

impl Asm {
    pub fn new() -> Asm {
        Asm {
            code: Vec::with_capacity(512),
            labels: Vec::new(),
            fixups: Vec::new(),
            consts64: Vec::new(),
            consts128: Vec::new(),
        }
    }

    #[inline(always)]
    pub fn pos(&self) -> usize {
        self.code.len()
    }

    pub fn label(&mut self) -> Label {
        let id = self.labels.len();
        self.labels.push(None);
        Label(id)
    }

    pub fn bind(&mut self, l: Label) {
        debug_assert!(self.labels[l.0].is_none(), "label bound twice");
        self.labels[l.0] = Some(self.code.len());
    }

    pub fn label_offset(&self, l: Label) -> Option<usize> {
        self.labels[l.0]
    }

    /// Interns an 8-byte constant in the trailing constant pool and returns its label.
    pub fn const_u64(&mut self, bits: u64) -> Label {
        for &(l, b) in &self.consts64 {
            if b == bits {
                return l;
            }
        }
        let l = self.label();
        self.consts64.push((l, bits));
        l
    }

    /// Interns an `f64` constant in the trailing constant pool.
    pub fn const_f64(&mut self, val: f64) -> Label {
        self.const_u64(val.to_bits())
    }

    /// Interns a 16-byte constant `(low, high)` in the trailing constant pool.
    pub fn const_u128(&mut self, low: u64, high: u64) -> Label {
        for &(l, a, b) in &self.consts128 {
            if a == low && b == high {
                return l;
            }
        }
        let l = self.label();
        self.consts128.push((l, low, high));
        l
    }

    /// Emits the constant pool, patches all rel32 fixups, and returns the raw bytes.
    pub fn finish_bytes(mut self) -> Vec<u8> {
        if !self.consts128.is_empty() {
            while self.code.len() & 15 != 0 {
                self.code.push(0xCC);
            }
            let list = std::mem::take(&mut self.consts128);
            for (l, lo, hi) in list {
                self.bind(l);
                self.code.extend_from_slice(&lo.to_le_bytes());
                self.code.extend_from_slice(&hi.to_le_bytes());
            }
        }
        if !self.consts64.is_empty() {
            while self.code.len() & 7 != 0 {
                self.code.push(0xCC);
            }
            let list = std::mem::take(&mut self.consts64);
            for (l, v) in list {
                self.bind(l);
                self.code.extend_from_slice(&v.to_le_bytes());
            }
        }
        for f in &self.fixups {
            let target = self.labels[f.label.0].expect("unbound JIT label");
            let from = f.patch_at + 4;
            let disp = (target as isize) - (from as isize);
            let disp32 = i32::try_from(disp).expect("JIT branch displacement overflow");
            self.code[f.patch_at..f.patch_at + 4].copy_from_slice(&disp32.to_le_bytes());
        }
        self.code
    }

    /// Finalizes and seals the code into a W^X [`CodeBuf`].
    pub fn finish(self) -> Option<CodeBuf> {
        let bytes = self.finish_bytes();
        CodeBuf::from_bytes(&bytes)
    }

    // ---- Low-level encoding helpers ----

    #[inline(always)]
    fn emit(&mut self, b: u8) {
        self.code.push(b);
    }

    #[inline(always)]
    fn emit_u32(&mut self, v: u32) {
        self.code.extend_from_slice(&v.to_le_bytes());
    }

    #[inline(always)]
    fn emit_i32(&mut self, v: i32) {
        self.code.extend_from_slice(&v.to_le_bytes());
    }

    #[inline(always)]
    fn emit_u64(&mut self, v: u64) {
        self.code.extend_from_slice(&v.to_le_bytes());
    }

    #[inline(always)]
    fn rex(&mut self, w: bool, r: u8, x: u8, b: u8) {
        let byte = 0x40 | ((w as u8) << 3) | ((r & 1) << 2) | ((x & 1) << 1) | (b & 1);
        if byte != 0x40 {
            self.emit(byte);
        }
    }

    #[inline(always)]
    fn rex_always(&mut self, w: bool, r: u8, x: u8, b: u8) {
        let byte = 0x40 | ((w as u8) << 3) | ((r & 1) << 2) | ((x & 1) << 1) | (b & 1);
        self.emit(byte);
    }

    #[inline(always)]
    fn modrm_rr(&mut self, reg: u8, rm: u8) {
        self.emit(0xC0 | ((reg & 7) << 3) | (rm & 7));
    }

    fn rex_for_mem(&mut self, w: bool, reg_hi: u8, mem: Mem) {
        match mem {
            Mem::Base(base, _) => self.rex(w, reg_hi, 0, base.hi()),
            Mem::Scaled(base, idx, _, _) => self.rex(w, reg_hi, idx.hi(), base.hi()),
        }
    }

    fn emit_mem(&mut self, reg_low: u8, mem: Mem) {
        let reg_bits = (reg_low & 7) << 3;
        match mem {
            Mem::Base(base, disp) => {
                let bl = base.low();
                let need_sib = bl == 4; // Rsp / R12
                if disp == 0 && bl != 5 {
                    // mod = 00 (Rbp/R13 requires disp8=0)
                    self.emit(reg_bits | bl);
                    if need_sib {
                        self.emit(0x24);
                    }
                } else if (-128..=127).contains(&disp) {
                    self.emit(0x40 | reg_bits | bl);
                    if need_sib {
                        self.emit(0x24);
                    }
                    self.emit(disp as u8);
                } else {
                    self.emit(0x80 | reg_bits | bl);
                    if need_sib {
                        self.emit(0x24);
                    }
                    self.emit_i32(disp);
                }
            }
            Mem::Scaled(base, idx, scale, disp) => {
                debug_assert!(idx != Reg::Rsp, "RSP cannot be an index register");
                let ss: u8 = match scale {
                    1 => 0,
                    2 => 1,
                    4 => 2,
                    8 => 3,
                    _ => panic!("invalid SIB scale {scale}"),
                };
                let bl = base.low();
                let il = idx.low();
                let sib = (ss << 6) | (il << 3) | bl;
                if disp == 0 && bl != 5 {
                    self.emit(reg_bits | 4);
                    self.emit(sib);
                } else if (-128..=127).contains(&disp) {
                    self.emit(0x40 | reg_bits | 4);
                    self.emit(sib);
                    self.emit(disp as u8);
                } else {
                    self.emit(0x80 | reg_bits | 4);
                    self.emit(sib);
                    self.emit_i32(disp);
                }
            }
        }
    }

    fn emit_rel32(&mut self, l: Label) {
        let patch_at = self.code.len();
        self.emit_i32(0);
        self.fixups.push(Fixup { patch_at, label: l });
    }

    // ---- Basic instructions ----

    pub fn nop(&mut self) {
        self.emit(0x90);
    }

    /// Pads `self.code` with multi-byte x86-64 NOPs up to the next `align`-byte boundary
    /// (`align` must be a power of two).
    pub fn align_nop(&mut self, align: usize) {
        debug_assert!(align.is_power_of_two());
        let rem = self.code.len() & (align - 1);
        if rem == 0 {
            return;
        }
        let mut pad = align - rem;
        while pad > 0 {
            let chunk = pad.min(9);
            match chunk {
                1 => self.code.push(0x90),
                2 => self.code.extend_from_slice(&[0x66, 0x90]),
                3 => self.code.extend_from_slice(&[0x0F, 0x1F, 0x00]),
                4 => self.code.extend_from_slice(&[0x0F, 0x1F, 0x40, 0x00]),
                5 => self.code.extend_from_slice(&[0x0F, 0x1F, 0x44, 0x00, 0x00]),
                6 => self.code.extend_from_slice(&[0x66, 0x0F, 0x1F, 0x44, 0x00, 0x00]),
                7 => self.code.extend_from_slice(&[0x0F, 0x1F, 0x80, 0x00, 0x00, 0x00, 0x00]),
                8 => self.code.extend_from_slice(&[0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00]),
                9 => self.code.extend_from_slice(&[0x66, 0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00]),
                _ => unreachable!(),
            }
            pad -= chunk;
        }
    }

    pub fn int3(&mut self) {
        self.emit(0xCC);
    }

    pub fn ret(&mut self) {
        self.emit(0xC3);
    }

    pub fn push(&mut self, r: Reg) {
        self.rex(false, 0, 0, r.hi());
        self.emit(0x50 + r.low());
    }

    pub fn pop(&mut self, r: Reg) {
        self.rex(false, 0, 0, r.hi());
        self.emit(0x58 + r.low());
    }

    // ---- Moves ----

    /// `mov dst, src` (64-bit)
    pub fn mov_rr(&mut self, dst: Reg, src: Reg) {
        if dst == src {
            return;
        }
        self.rex(true, src.hi(), 0, dst.hi());
        self.emit(0x89);
        self.modrm_rr(src.low(), dst.low());
    }

    /// `mov dst32, src32` (zero-extends to 64-bit)
    pub fn mov32_rr(&mut self, dst: Reg, src: Reg) {
        self.rex(false, src.hi(), 0, dst.hi());
        self.emit(0x89);
        self.modrm_rr(src.low(), dst.low());
    }

    /// `mov dst, [mem]` (64-bit load)
    pub fn mov_rm(&mut self, dst: Reg, mem: Mem) {
        self.rex_for_mem(true, dst.hi(), mem);
        self.emit(0x8B);
        self.emit_mem(dst.low(), mem);
    }

    /// `mov [mem], src` (64-bit store)
    pub fn mov_mr(&mut self, mem: Mem, src: Reg) {
        self.rex_for_mem(true, src.hi(), mem);
        self.emit(0x89);
        self.emit_mem(src.low(), mem);
    }

    /// `mov dst32, [mem]` (32-bit zero-extending load)
    pub fn mov32_rm(&mut self, dst: Reg, mem: Mem) {
        self.rex_for_mem(false, dst.hi(), mem);
        self.emit(0x8B);
        self.emit_mem(dst.low(), mem);
    }

    /// `mov [mem], src32` (32-bit store)
    pub fn mov32_mr(&mut self, mem: Mem, src: Reg) {
        self.rex_for_mem(false, src.hi(), mem);
        self.emit(0x89);
        self.emit_mem(src.low(), mem);
    }

    /// `mov byte ptr [mem], src8`
    pub fn mov8_mr(&mut self, mem: Mem, src: Reg) {
        if src.code() >= 4 {
            let (b, x) = match mem {
                Mem::Base(base, _) => (base.hi(), 0),
                Mem::Scaled(base, index, _, _) => (base.hi(), index.hi()),
            };
            self.emit(0x40 | (src.hi() << 2) | (x << 1) | b);
        } else {
            self.rex_for_mem(false, src.hi(), mem);
        }
        self.emit(0x88);
        self.emit_mem(src.low(), mem);
    }

    /// `movzx dst, byte ptr [mem]`
    pub fn movzx_r_m8(&mut self, dst: Reg, mem: Mem) {
        self.rex_for_mem(false, dst.hi(), mem);
        self.emit(0x0F);
        self.emit(0xB6);
        self.emit_mem(dst.low(), mem);
    }

    /// `movzx dst, word ptr [mem]`
    pub fn movzx_r_m16(&mut self, dst: Reg, mem: Mem) {
        self.rex_for_mem(false, dst.hi(), mem);
        self.emit(0x0F);
        self.emit(0xB7);
        self.emit_mem(dst.low(), mem);
    }

    /// `movsxd dst, dword ptr [mem]` (32-bit sign-extending load)
    pub fn movsxd_rm(&mut self, dst: Reg, mem: Mem) {
        self.rex_for_mem(true, dst.hi(), mem);
        self.emit(0x63);
        self.emit_mem(dst.low(), mem);
    }

    /// `movsxd dst, src32`
    pub fn movsxd_rr(&mut self, dst: Reg, src: Reg) {
        self.rex(true, dst.hi(), 0, src.hi());
        self.emit(0x63);
        self.modrm_rr(dst.low(), src.low());
    }

    /// `mov dst, imm64` (picks compact encoding for 0 / u32 / sign-ext i32)
    pub fn mov_r_imm64(&mut self, dst: Reg, val: u64) {
        if val == 0 {
            self.xor32_rr(dst, dst);
        } else if val <= u32::MAX as u64 {
            self.rex(false, 0, 0, dst.hi());
            self.emit(0xB8 + dst.low());
            self.emit_u32(val as u32);
        } else if (val as i64) >= i32::MIN as i64 && (val as i64) <= i32::MAX as i64 {
            self.rex(true, 0, 0, dst.hi());
            self.emit(0xC7);
            self.modrm_rr(0, dst.low());
            self.emit_i32(val as i32);
        } else {
            self.rex(true, 0, 0, dst.hi());
            self.emit(0xB8 + dst.low());
            self.emit_u64(val);
        }
    }

    /// `mov dst32, imm32` (zero-extends to 64-bit)
    pub fn mov_r_imm32(&mut self, dst: Reg, val: u32) {
        if val == 0 {
            self.xor32_rr(dst, dst);
        } else {
            self.rex(false, 0, 0, dst.hi());
            self.emit(0xB8 + dst.low());
            self.emit_u32(val);
        }
    }

    /// `mov byte ptr [mem], imm8`
    pub fn mov_m8_imm8(&mut self, mem: Mem, val: u8) {
        self.rex_for_mem(false, 0, mem);
        self.emit(0xC6);
        self.emit_mem(0, mem);
        self.emit(val);
    }

    /// `mov dword ptr [mem], imm32`
    pub fn mov_m32_imm32(&mut self, mem: Mem, val: u32) {
        self.rex_for_mem(false, 0, mem);
        self.emit(0xC7);
        self.emit_mem(0, mem);
        self.emit_u32(val);
    }

    /// `mov qword ptr [mem], imm32` (sign-extended)
    pub fn mov_m64_imm32(&mut self, mem: Mem, val: i32) {
        self.rex_for_mem(true, 0, mem);
        self.emit(0xC7);
        self.emit_mem(0, mem);
        self.emit_i32(val);
    }

    /// `lea dst, [mem]`
    pub fn lea(&mut self, dst: Reg, mem: Mem) {
        self.rex_for_mem(true, dst.hi(), mem);
        self.emit(0x8D);
        self.emit_mem(dst.low(), mem);
    }

    /// `lea dst, [rip + label]`
    pub fn lea_label(&mut self, dst: Reg, l: Label) {
        self.rex(true, dst.hi(), 0, 0);
        self.emit(0x8D);
        self.emit((dst.low() << 3) | 5);
        self.emit_rel32(l);
    }

    // ---- Integer ALU ----

    pub fn add_rr(&mut self, dst: Reg, src: Reg) {
        self.rex(true, src.hi(), 0, dst.hi());
        self.emit(0x01);
        self.modrm_rr(src.low(), dst.low());
    }

    pub fn add_r_imm32(&mut self, dst: Reg, imm: i32) {
        if imm == 0 {
            return;
        }
        self.rex(true, 0, 0, dst.hi());
        if (-128..=127).contains(&imm) {
            self.emit(0x83);
            self.modrm_rr(0, dst.low());
            self.emit(imm as u8);
        } else {
            self.emit(0x81);
            self.modrm_rr(0, dst.low());
            self.emit_i32(imm);
        }
    }

    pub fn sub_rr(&mut self, dst: Reg, src: Reg) {
        self.rex(true, src.hi(), 0, dst.hi());
        self.emit(0x29);
        self.modrm_rr(src.low(), dst.low());
    }

    pub fn sub_r_imm32(&mut self, dst: Reg, imm: i32) {
        if imm == 0 {
            return;
        }
        self.rex(true, 0, 0, dst.hi());
        if (-128..=127).contains(&imm) {
            self.emit(0x83);
            self.modrm_rr(5, dst.low());
            self.emit(imm as u8);
        } else {
            self.emit(0x81);
            self.modrm_rr(5, dst.low());
            self.emit_i32(imm);
        }
    }

    pub fn imul_rr(&mut self, dst: Reg, src: Reg) {
        self.rex(true, dst.hi(), 0, src.hi());
        self.emit(0x0F);
        self.emit(0xAF);
        self.modrm_rr(dst.low(), src.low());
    }

    /// `imul dst32, src32` (32-bit signed multiply, zero-extends to 64-bit)
    pub fn imul32_rr(&mut self, dst: Reg, src: Reg) {
        self.rex(false, dst.hi(), 0, src.hi());
        self.emit(0x0F);
        self.emit(0xAF);
        self.modrm_rr(dst.low(), src.low());
    }

    pub fn imul_r_imm32(&mut self, dst: Reg, src: Reg, imm: i32) {
        self.rex(true, dst.hi(), 0, src.hi());
        if (-128..=127).contains(&imm) {
            self.emit(0x6B);
            self.modrm_rr(dst.low(), src.low());
            self.emit(imm as u8);
        } else {
            self.emit(0x69);
            self.modrm_rr(dst.low(), src.low());
            self.emit_i32(imm);
        }
    }

    pub fn and_rr(&mut self, dst: Reg, src: Reg) {
        self.rex(true, src.hi(), 0, dst.hi());
        self.emit(0x21);
        self.modrm_rr(src.low(), dst.low());
    }

    pub fn and32_rr(&mut self, dst: Reg, src: Reg) {
        self.rex(false, src.hi(), 0, dst.hi());
        self.emit(0x21);
        self.modrm_rr(src.low(), dst.low());
    }

    pub fn and_r_imm32(&mut self, dst: Reg, imm: i32) {
        self.rex(true, 0, 0, dst.hi());
        if (-128..=127).contains(&imm) {
            self.emit(0x83);
            self.modrm_rr(4, dst.low());
            self.emit(imm as u8);
        } else {
            self.emit(0x81);
            self.modrm_rr(4, dst.low());
            self.emit_i32(imm);
        }
    }

    pub fn and32_r_imm32(&mut self, dst: Reg, imm: i32) {
        self.rex(false, 0, 0, dst.hi());
        if (-128..=127).contains(&imm) {
            self.emit(0x83);
            self.modrm_rr(4, dst.low());
            self.emit(imm as u8);
        } else {
            self.emit(0x81);
            self.modrm_rr(4, dst.low());
            self.emit_i32(imm);
        }
    }

    pub fn or_rr(&mut self, dst: Reg, src: Reg) {
        self.rex(true, src.hi(), 0, dst.hi());
        self.emit(0x09);
        self.modrm_rr(src.low(), dst.low());
    }

    pub fn or32_rr(&mut self, dst: Reg, src: Reg) {
        self.rex(false, src.hi(), 0, dst.hi());
        self.emit(0x09);
        self.modrm_rr(src.low(), dst.low());
    }

    pub fn or32_r_imm32(&mut self, dst: Reg, imm: i32) {
        if imm == 0 {
            return;
        }
        self.rex(false, 0, 0, dst.hi());
        if (-128..=127).contains(&imm) {
            self.emit(0x83);
            self.modrm_rr(1, dst.low());
            self.emit(imm as u8);
        } else {
            self.emit(0x81);
            self.modrm_rr(1, dst.low());
            self.emit_i32(imm);
        }
    }

    pub fn xor_rr(&mut self, dst: Reg, src: Reg) {
        self.rex(true, src.hi(), 0, dst.hi());
        self.emit(0x31);
        self.modrm_rr(src.low(), dst.low());
    }

    pub fn xor32_rr(&mut self, dst: Reg, src: Reg) {
        self.rex(false, src.hi(), 0, dst.hi());
        self.emit(0x31);
        self.modrm_rr(src.low(), dst.low());
    }

    pub fn xor32_r_imm32(&mut self, dst: Reg, imm: i32) {
        if imm == 0 {
            return;
        }
        self.rex(false, 0, 0, dst.hi());
        if (-128..=127).contains(&imm) {
            self.emit(0x83);
            self.modrm_rr(6, dst.low());
            self.emit(imm as u8);
        } else {
            self.emit(0x81);
            self.modrm_rr(6, dst.low());
            self.emit_i32(imm);
        }
    }

    pub fn not32_r(&mut self, dst: Reg) {
        self.rex(false, 0, 0, dst.hi());
        self.emit(0xF7);
        self.modrm_rr(2, dst.low());
    }

    pub fn not_r(&mut self, dst: Reg) {
        self.rex(true, 0, 0, dst.hi());
        self.emit(0xF7);
        self.modrm_rr(2, dst.low());
    }

    /// `neg dst` (64-bit; sets OF=1 iff `dst == i64::MIN`)
    pub fn neg_r(&mut self, dst: Reg) {
        self.rex(true, 0, 0, dst.hi());
        self.emit(0xF7);
        self.modrm_rr(3, dst.low());
    }

    /// `cqo` — sign-extends `rax` into `rdx:rax` (for 64-bit `idiv`).
    pub fn cqo(&mut self) {
        self.emit(0x48);
        self.emit(0x99);
    }

    /// `idiv src` (64-bit signed divide `rdx:rax / src`; quotient -> `rax`, remainder -> `rdx`).
    pub fn idiv_r(&mut self, src: Reg) {
        self.rex(true, 0, 0, src.hi());
        self.emit(0xF7);
        self.modrm_rr(7, src.low());
    }

    /// `div src32` (32-bit unsigned divide `edx:eax / src32`; quotient -> `eax`, remainder -> `edx`).
    /// ~3.5x faster than 64-bit `idiv` on x86-64 CPUs.
    pub fn div32_r(&mut self, src: Reg) {
        self.rex(false, 0, 0, src.hi());
        self.emit(0xF7);
        self.modrm_rr(6, src.low());
    }

    pub fn shl_r_imm8(&mut self, dst: Reg, count: u8) {
        self.rex(true, 0, 0, dst.hi());
        self.emit(0xC1);
        self.modrm_rr(4, dst.low());
        self.emit(count);
    }

    pub fn shr_r_imm8(&mut self, dst: Reg, count: u8) {
        self.rex(true, 0, 0, dst.hi());
        self.emit(0xC1);
        self.modrm_rr(5, dst.low());
        self.emit(count);
    }

    pub fn shl32_r_cl(&mut self, dst: Reg) {
        self.rex(false, 0, 0, dst.hi());
        self.emit(0xD3);
        self.modrm_rr(4, dst.low());
    }

    pub fn shl_r_cl(&mut self, dst: Reg) {
        self.rex(true, 0, 0, dst.hi());
        self.emit(0xD3);
        self.modrm_rr(4, dst.low());
    }

    pub fn shr32_r_cl(&mut self, dst: Reg) {
        self.rex(false, 0, 0, dst.hi());
        self.emit(0xD3);
        self.modrm_rr(5, dst.low());
    }

    pub fn shr_r_cl(&mut self, dst: Reg) {
        self.rex(true, 0, 0, dst.hi());
        self.emit(0xD3);
        self.modrm_rr(5, dst.low());
    }

    pub fn sar32_r_cl(&mut self, dst: Reg) {
        self.rex(false, 0, 0, dst.hi());
        self.emit(0xD3);
        self.modrm_rr(7, dst.low());
    }

    pub fn shl32_r_imm8(&mut self, dst: Reg, count: u8) {
        let c = count & 31;
        if c == 0 {
            return;
        }
        self.rex(false, 0, 0, dst.hi());
        self.emit(0xC1);
        self.modrm_rr(4, dst.low());
        self.emit(c);
    }

    pub fn shr32_r_imm8(&mut self, dst: Reg, count: u8) {
        let c = count & 31;
        if c == 0 {
            return;
        }
        self.rex(false, 0, 0, dst.hi());
        self.emit(0xC1);
        self.modrm_rr(5, dst.low());
        self.emit(c);
    }

    pub fn sar32_r_imm8(&mut self, dst: Reg, count: u8) {
        let c = count & 31;
        if c == 0 {
            return;
        }
        self.rex(false, 0, 0, dst.hi());
        self.emit(0xC1);
        self.modrm_rr(7, dst.low());
        self.emit(c);
    }

    pub fn inc_r(&mut self, dst: Reg) {
        self.rex(true, 0, 0, dst.hi());
        self.emit(0xFF);
        self.modrm_rr(0, dst.low());
    }

    pub fn dec_r(&mut self, dst: Reg) {
        self.rex(true, 0, 0, dst.hi());
        self.emit(0xFF);
        self.modrm_rr(1, dst.low());
    }

    pub fn inc_m32(&mut self, mem: Mem) {
        self.rex_for_mem(false, 0, mem);
        self.emit(0xFF);
        self.emit_mem(0, mem);
    }

    // ---- Comparisons & Tests ----

    pub fn cmp_rr(&mut self, a: Reg, b: Reg) {
        self.rex(true, b.hi(), 0, a.hi());
        self.emit(0x39);
        self.modrm_rr(b.low(), a.low());
    }

    pub fn cmp32_rr(&mut self, a: Reg, b: Reg) {
        self.rex(false, b.hi(), 0, a.hi());
        self.emit(0x39);
        self.modrm_rr(b.low(), a.low());
    }

    pub fn cmp_r_imm32(&mut self, a: Reg, imm: i32) {
        self.rex(true, 0, 0, a.hi());
        if (-128..=127).contains(&imm) {
            self.emit(0x83);
            self.modrm_rr(7, a.low());
            self.emit(imm as u8);
        } else {
            self.emit(0x81);
            self.modrm_rr(7, a.low());
            self.emit_i32(imm);
        }
    }

    pub fn cmp32_r_imm32(&mut self, a: Reg, imm: i32) {
        self.rex(false, 0, 0, a.hi());
        if (-128..=127).contains(&imm) {
            self.emit(0x83);
            self.modrm_rr(7, a.low());
            self.emit(imm as u8);
        } else {
            self.emit(0x81);
            self.modrm_rr(7, a.low());
            self.emit_i32(imm);
        }
    }

    pub fn cmp_m8_imm8(&mut self, mem: Mem, imm: u8) {
        self.rex_for_mem(false, 0, mem);
        self.emit(0x80);
        self.emit_mem(7, mem);
        self.emit(imm);
    }

    pub fn cmp_m32_imm32(&mut self, mem: Mem, imm: u32) {
        self.rex_for_mem(false, 0, mem);
        self.emit(0x81);
        self.emit_mem(7, mem);
        self.emit_u32(imm);
    }

    pub fn cmp_m64_imm32(&mut self, mem: Mem, imm: i32) {
        self.rex_for_mem(true, 0, mem);
        if (-128..=127).contains(&imm) {
            self.emit(0x83);
            self.emit_mem(7, mem);
            self.emit(imm as u8);
        } else {
            self.emit(0x81);
            self.emit_mem(7, mem);
            self.emit_i32(imm);
        }
    }

    pub fn test_m8_imm8(&mut self, mem: Mem, imm: u8) {
        self.rex_for_mem(false, 0, mem);
        self.emit(0xF6);
        self.emit_mem(0, mem);
        self.emit(imm);
    }

    pub fn cmp_m64_r(&mut self, mem: Mem, r: Reg) {
        self.rex_for_mem(true, r.hi(), mem);
        self.emit(0x39);
        self.emit_mem(r.low(), mem);
    }

    pub fn cmp_r_m64(&mut self, r: Reg, mem: Mem) {
        self.rex_for_mem(true, r.hi(), mem);
        self.emit(0x3B);
        self.emit_mem(r.low(), mem);
    }

    pub fn test_rr(&mut self, a: Reg, b: Reg) {
        self.rex(true, b.hi(), 0, a.hi());
        self.emit(0x85);
        self.modrm_rr(b.low(), a.low());
    }

    pub fn test32_rr(&mut self, a: Reg, b: Reg) {
        self.rex(false, b.hi(), 0, a.hi());
        self.emit(0x85);
        self.modrm_rr(b.low(), a.low());
    }

    pub fn test32_r_imm32(&mut self, a: Reg, imm: u32) {
        self.rex(false, 0, 0, a.hi());
        self.emit(0xF7);
        self.modrm_rr(0, a.low());
        self.emit_u32(imm);
    }

    pub fn setcc(&mut self, cc: Cond, dst: Reg) {
        // Needs REX prefix for spl/bpl/sil/dil (codes 4..7) as well as r8..r15.
        if dst.code() >= 4 {
            self.rex_always(false, 0, 0, dst.hi());
        }
        self.emit(0x0F);
        self.emit(0x90 + cc as u8);
        self.modrm_rr(0, dst.low());
    }

    // ---- Control Flow ----

    pub fn jmp(&mut self, l: Label) {
        self.emit(0xE9);
        self.emit_rel32(l);
    }

    pub fn jcc(&mut self, cc: Cond, l: Label) {
        self.emit(0x0F);
        self.emit(0x80 + cc as u8);
        self.emit_rel32(l);
    }

    pub fn jmp_r(&mut self, r: Reg) {
        self.rex(false, 0, 0, r.hi());
        self.emit(0xFF);
        self.modrm_rr(4, r.low());
    }

    pub fn call_r(&mut self, r: Reg) {
        self.rex(false, 0, 0, r.hi());
        self.emit(0xFF);
        self.modrm_rr(2, r.low());
    }

    pub fn call_label(&mut self, l: Label) {
        self.emit(0xE8);
        self.emit_rel32(l);
    }

    // ---- SSE2 Floating-Point & 128-bit Moves ----

    /// `movsd dst, [mem]`
    pub fn movsd_xm(&mut self, dst: Xmm, mem: Mem) {
        self.emit(0xF2);
        self.rex_for_mem(false, dst.hi(), mem);
        self.emit(0x0F);
        self.emit(0x10);
        self.emit_mem(dst.low(), mem);
    }

    /// `movsd [mem], src`
    pub fn movsd_mx(&mut self, mem: Mem, src: Xmm) {
        self.emit(0xF2);
        self.rex_for_mem(false, src.hi(), mem);
        self.emit(0x0F);
        self.emit(0x11);
        self.emit_mem(src.low(), mem);
    }

    /// `movapd dst, src` — full 128-bit register-to-register move (0-cycle rename on x86-64,
    /// avoiding `movsd reg, reg` partial-register false dependencies on the upper 64 bits).
    pub fn movsd_xx(&mut self, dst: Xmm, src: Xmm) {
        if dst == src {
            return;
        }
        self.emit(0x66);
        self.rex(false, dst.hi(), 0, src.hi());
        self.emit(0x0F);
        self.emit(0x28);
        self.modrm_rr(dst.low(), src.low());
    }

    /// `movsd dst, [rip + label]` (loads an `f64` from the constant pool)
    pub fn movsd_x_label(&mut self, dst: Xmm, l: Label) {
        self.emit(0xF2);
        self.rex(false, dst.hi(), 0, 0);
        self.emit(0x0F);
        self.emit(0x10);
        self.emit((dst.low() << 3) | 5);
        self.emit_rel32(l);
    }

    /// `movdqu dst, [mem]` (unaligned 16-byte load)
    pub fn movdqu_xm(&mut self, dst: Xmm, mem: Mem) {
        self.emit(0xF3);
        self.rex_for_mem(false, dst.hi(), mem);
        self.emit(0x0F);
        self.emit(0x6F);
        self.emit_mem(dst.low(), mem);
    }

    /// `movdqu [mem], src` (unaligned 16-byte store)
    pub fn movdqu_mx(&mut self, mem: Mem, src: Xmm) {
        self.emit(0xF3);
        self.rex_for_mem(false, src.hi(), mem);
        self.emit(0x0F);
        self.emit(0x7F);
        self.emit_mem(src.low(), mem);
    }

    /// `movdqu dst, [rip + label]` (loads a 16-byte constant from pool)
    pub fn movdqu_x_label(&mut self, dst: Xmm, l: Label) {
        self.emit(0xF3);
        self.rex(false, dst.hi(), 0, 0);
        self.emit(0x0F);
        self.emit(0x6F);
        self.emit((dst.low() << 3) | 5);
        self.emit_rel32(l);
    }

    /// `movq dst_xmm, src_gpr`
    pub fn movq_xr(&mut self, dst: Xmm, src: Reg) {
        self.emit(0x66);
        self.rex(true, dst.hi(), 0, src.hi());
        self.emit(0x0F);
        self.emit(0x6E);
        self.modrm_rr(dst.low(), src.low());
    }

    /// `movq dst_gpr, src_xmm`
    pub fn movq_rx(&mut self, dst: Reg, src: Xmm) {
        self.emit(0x66);
        self.rex(true, src.hi(), 0, dst.hi());
        self.emit(0x0F);
        self.emit(0x7E);
        self.modrm_rr(src.low(), dst.low());
    }

    /// `punpcklqdq dst, src` — places low 64 bits of `src` into high 64 bits of `dst`.
    /// Used to pack `(tag_word, f64_bits)` into a single 16-byte `Value` store.
    pub fn punpcklqdq(&mut self, dst: Xmm, src: Xmm) {
        self.emit(0x66);
        self.rex(false, dst.hi(), 0, src.hi());
        self.emit(0x0F);
        self.emit(0x6C);
        self.modrm_rr(dst.low(), src.low());
    }

    pub fn addsd_xx(&mut self, dst: Xmm, src: Xmm) {
        self.emit(0xF2);
        self.rex(false, dst.hi(), 0, src.hi());
        self.emit(0x0F);
        self.emit(0x58);
        self.modrm_rr(dst.low(), src.low());
    }

    pub fn addsd_x_label(&mut self, dst: Xmm, l: Label) {
        self.emit(0xF2);
        self.rex(false, dst.hi(), 0, 0);
        self.emit(0x0F);
        self.emit(0x58);
        self.emit((dst.low() << 3) | 5);
        self.emit_rel32(l);
    }

    pub fn subsd_xx(&mut self, dst: Xmm, src: Xmm) {
        self.emit(0xF2);
        self.rex(false, dst.hi(), 0, src.hi());
        self.emit(0x0F);
        self.emit(0x5C);
        self.modrm_rr(dst.low(), src.low());
    }

    pub fn mulsd_xx(&mut self, dst: Xmm, src: Xmm) {
        self.emit(0xF2);
        self.rex(false, dst.hi(), 0, src.hi());
        self.emit(0x0F);
        self.emit(0x59);
        self.modrm_rr(dst.low(), src.low());
    }

    pub fn divsd_xx(&mut self, dst: Xmm, src: Xmm) {
        self.emit(0xF2);
        self.rex(false, dst.hi(), 0, src.hi());
        self.emit(0x0F);
        self.emit(0x5E);
        self.modrm_rr(dst.low(), src.low());
    }

    /// `sqrtsd dst, src` (SSE2 scalar double-precision square root)
    pub fn sqrtsd_xx(&mut self, dst: Xmm, src: Xmm) {
        self.emit(0xF2);
        self.rex(false, dst.hi(), 0, src.hi());
        self.emit(0x0F);
        self.emit(0x51);
        self.modrm_rr(dst.low(), src.low());
    }

    /// `andpd dst, [rip + label]` (SSE2 128-bit bitwise AND with 16-byte aligned constant)
    pub fn andpd_x_label(&mut self, dst: Xmm, l: Label) {
        self.emit(0x66);
        self.rex(false, dst.hi(), 0, 0);
        self.emit(0x0F);
        self.emit(0x54);
        self.emit((dst.low() << 3) | 5);
        self.emit_rel32(l);
    }

    /// `roundsd dst, src, imm8` (SSE4.1 scalar double-precision rounding; caller MUST gate on `sse4.1`)
    pub fn roundsd_xx_imm8(&mut self, dst: Xmm, src: Xmm, imm8: u8) {
        self.emit(0x66);
        self.rex(false, dst.hi(), 0, src.hi());
        self.emit(0x0F);
        self.emit(0x3A);
        self.emit(0x0B);
        self.modrm_rr(dst.low(), src.low());
        self.emit(imm8);
    }

    pub fn xorpd_xx(&mut self, dst: Xmm, src: Xmm) {
        self.emit(0x66);
        self.rex(false, dst.hi(), 0, src.hi());
        self.emit(0x0F);
        self.emit(0x57);
        self.modrm_rr(dst.low(), src.low());
    }

    pub fn xorpd_x_label(&mut self, dst: Xmm, l: Label) {
        self.emit(0x66);
        self.rex(false, dst.hi(), 0, 0);
        self.emit(0x0F);
        self.emit(0x57);
        self.emit((dst.low() << 3) | 5);
        self.emit_rel32(l);
    }

    pub fn ucomisd_xx(&mut self, a: Xmm, b: Xmm) {
        self.emit(0x66);
        self.rex(false, a.hi(), 0, b.hi());
        self.emit(0x0F);
        self.emit(0x2E);
        self.modrm_rr(a.low(), b.low());
    }

    /// `cvtsi2sd dst_xmm, src_gpr32` (signed 32-bit int -> f64)
    pub fn cvtsi2sd32(&mut self, dst: Xmm, src: Reg) {
        self.emit(0xF2);
        self.rex(false, dst.hi(), 0, src.hi());
        self.emit(0x0F);
        self.emit(0x2A);
        self.modrm_rr(dst.low(), src.low());
    }

    /// `cvtsi2sd dst_xmm, src_gpr64` (signed 64-bit int -> f64)
    pub fn cvtsi2sd64(&mut self, dst: Xmm, src: Reg) {
        self.emit(0xF2);
        self.rex(true, dst.hi(), 0, src.hi());
        self.emit(0x0F);
        self.emit(0x2A);
        self.modrm_rr(dst.low(), src.low());
    }

    /// `cvttsd2si dst_gpr32, src_xmm` (f64 -> signed 32-bit int, truncating; 0x8000_0000 on overflow/NaN)
    pub fn cvttsd2si32(&mut self, dst: Reg, src: Xmm) {
        self.emit(0xF2);
        self.rex(false, dst.hi(), 0, src.hi());
        self.emit(0x0F);
        self.emit(0x2C);
        self.modrm_rr(dst.low(), src.low());
    }

    /// `cvttsd2si dst_gpr64, src_xmm` (f64 -> signed 64-bit int, truncating; i64::MIN on overflow/NaN)
    pub fn cvttsd2si64(&mut self, dst: Reg, src: Xmm) {
        self.emit(0xF2);
        self.rex(true, dst.hi(), 0, src.hi());
        self.emit(0x0F);
        self.emit(0x2C);
        self.modrm_rr(dst.low(), src.low());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assemble_and_execute_add_and_loop() {
        // extern "C" fn(a: i64, b: i64) -> i64 { let mut s = 0; for i in 0..a { s += b; } s }
        let mut a = Asm::new();
        let arg0 = C_ARG_REGS[0];
        let arg1 = C_ARG_REGS[1];
        a.xor32_rr(Reg::Rax, Reg::Rax); // sum = 0
        a.xor32_rr(Reg::R10, Reg::R10); // i = 0
        let loop_top = a.label();
        let done = a.label();
        a.bind(loop_top);
        a.cmp_rr(Reg::R10, arg0);
        a.jcc(Cond::Ge, done);
        a.add_rr(Reg::Rax, arg1);
        a.inc_r(Reg::R10);
        a.jmp(loop_top);
        a.bind(done);
        a.ret();

        let buf = a.finish().expect("W^X code allocation failed");
        let f: extern "C" fn(i64, i64) -> i64 = unsafe { std::mem::transmute(buf.as_ptr()) };
        assert_eq!(f(10, 7), 70);
        assert_eq!(f(0, 99), 0);
        assert_eq!(f(1000, -3), -3000);
    }

    #[test]
    fn assemble_and_execute_sse2_and_const_pool() {
        // extern "C" fn(x: f64) -> f64 { x * 2.5 + 1.0 }
        let mut a = Asm::new();
        let c_mul = a.const_f64(2.5);
        let c_add = a.const_f64(1.0);
        a.movsd_x_label(Xmm::Xmm1, c_mul);
        a.mulsd_xx(Xmm::Xmm0, Xmm::Xmm1);
        a.addsd_x_label(Xmm::Xmm0, c_add);
        a.ret();

        let buf = a.finish().expect("W^X code allocation failed");
        let f: extern "C" fn(f64) -> f64 = unsafe { std::mem::transmute(buf.as_ptr()) };
        assert_eq!(f(4.0), 11.0);
        assert_eq!(f(-2.0), -4.0);
    }

    #[test]
    fn assemble_and_call_rust_callback() {
        extern "C" fn rust_mul(a: i64, b: i64) -> i64 {
            a * b + 1
        }
        let mut a = Asm::new();
        // Maintain 16-byte stack alignment + Win64 shadow space.
        a.sub_r_imm32(Reg::Rsp, 40); // 8 (align from call return addr) + 32 (shadow)
        a.mov_r_imm64(Reg::Rax, rust_mul as *const () as usize as u64);
        a.call_r(Reg::Rax);
        a.add_r_imm32(Reg::Rsp, 40);
        a.ret();

        let buf = a.finish().expect("W^X code allocation failed");
        let f: extern "C" fn(i64, i64) -> i64 = unsafe { std::mem::transmute(buf.as_ptr()) };
        assert_eq!(f(6, 7), 43);
    }

    #[test]
    fn assemble_value_16byte_store() {
        // Test writing a 16-byte Value::Number(x) into memory via punpcklqdq + movdqu.
        let mut a = Asm::new();
        // arg0 = dst: *mut Value, xmm1 (Win64) or xmm0 (SysV) = x: f64
        #[cfg(windows)]
        let fx = Xmm::Xmm1;
        #[cfg(not(windows))]
        let fx = Xmm::Xmm0;
        a.mov_r_imm32(Reg::Rax, 3); // TAG_NUMBER
        a.movq_xr(Xmm::Xmm2, Reg::Rax);
        a.punpcklqdq(Xmm::Xmm2, fx);
        a.movdqu_mx(Mem::Base(C_ARG_REGS[0], 0), Xmm::Xmm2);
        a.ret();

        let buf = a.finish().expect("W^X code allocation failed");
        let f: extern "C" fn(*mut crate::value::Value, f64) = unsafe { std::mem::transmute(buf.as_ptr()) };
        let mut slot = std::mem::MaybeUninit::<crate::value::Value>::uninit();
        f(slot.as_mut_ptr(), 42.5);
        let v = unsafe { slot.assume_init() };
        assert_eq!(v.as_number(), Some(42.5));
    }
}
