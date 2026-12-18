//! Tier-2A Optimizing Unboxed Loop JIT Compiler (LICM + XMM Register Allocation + Exact Deopt).
//!
//! Operates directly on `slop_js` bytecode natural loops (`Op::Loop(header_pc)`):
//! - Promotes hot numeric frame registers to callee-saved hardware XMM registers (`xmm6..xmm15`).
//! - Evaluates the operand stack completely virtually in scratch XMM registers (`xmm0..xmm4`),
//!   eliminating all `Heap::val_stack` and `Heap::reg_stack` traffic inside the loop.
//! - Hoists loop-invariant object `Shape` guards + `PropMap::vals` pointers, `TypedArray`
//!   (`Float64Array`/`Int32Array`) backing buffer pointers + lengths, and dense `Array` backing
//!   pointers + lengths into callee-saved GPRs in the loop pre-header.
//! - Emits exact deoptimization stubs that materialize all unboxed registers and live virtual
//!   stack slots back to `Heap::reg_stack`/`val_stack` if any guard fails, handing off seamlessly
//!   to Tier-1 / the interpreter.

use crate::bytecode::{FuncProto, Op};
use crate::heap::{Kind, TaKind, W};
use crate::interner::atoms;
use crate::interp::Runtime;
use crate::jit::abi::*;
use crate::jit::helpers::{
    DEC2_U16_PACKED, jit_array_push_num_grow, jit_array_push_prefix_u32, jit_array_push_short_prefix_u32, jit_js_mod,
    jit_map_delete_num, jit_map_delete_prefix_u32, jit_map_delete_short_prefix_u32, jit_map_delete_small_int,
    jit_map_get_num, jit_map_get_prefix_u32, jit_map_get_short_prefix_u32, jit_map_has_num, jit_map_has_prefix_u32,
    jit_map_has_short_prefix_u32, jit_map_set_num, jit_map_set_prefix_u32, jit_map_set_short_prefix_u32,
    jit_materialize_prefix_u32, jit_math_ceil, jit_math_floor, jit_math_trunc, jit_safepoint, jit_set_add_num,
    jit_set_add_prefix_u32, jit_set_add_short_prefix_u32, jit_set_add_small_int, jit_set_ret_num,
    jit_str_append_begin, jit_str_append_commit, jit_str_append_grow_const, jit_str_append_grow_short,
    jit_str_append_prefix_u32, jit_str_append_short_prefix_u32, jit_str_pool_ptr, jit_str_units_ptr, jit_to_int32,
    jit_to_uint32, jit_dense_obj_id_for_vals, jit_verify_dense_obj_array,
};
use crate::jit::mem::CodeBuf;
use crate::jit::x64::{Asm, C_ARG_REGS, Cond, Label, Mem, Reg, Xmm};
use crate::value::Value;
use std::sync::OnceLock;

/// Additional runtime-probed offsets not present in `abi::HeapLayout`.
struct ExtraLayout {
    kind_tag_set: u8,
    kind_set_box_off: i32,
    map_int_bits_off: i32,
    map_int_slots_off: i32,
    map_prefix_tag_off: i32,
    map_prefix_slots_off: i32,
    map_entries_off: i32,
    map_live_off: i32,
    map_entry_size: i32,
    map_entry_key_off: i32,
    map_entry_val_off: i32,
    map_key_empty_tag: u8,
    map_key_int_tag: u8,
    map_key_int_payload_off: i32,
    map_key_prefix_u32_tag: u8,
    map_key_prefix_u32_payload_off: i32,
    str_len_off: i32,
    str_hash_off: i32,
    str_nodes_off: i32,
    str_inline_len_off: i32,
    str_inline_buf_off: i32,
}

fn extra_layout() -> &'static ExtraLayout {
    static EXTRA: OnceLock<ExtraLayout> = OnceLock::new();
    EXTRA.get_or_init(|| {
        let md = crate::heap::MapData::default();
        let md_base = &md as *const crate::heap::MapData as usize;
        let map_int_bits_off = ((&md.int_bits as *const Vec<u64> as usize) - md_base) as i32;
        let map_int_slots_off = ((&md.int_slots as *const Vec<u32> as usize) - md_base) as i32;
        let map_prefix_tag_off = ((&md.prefix_tag as *const u32 as usize) - md_base) as i32;
        let map_prefix_slots_off = ((&md.prefix_slots as *const Vec<u32> as usize) - md_base) as i32;
        let map_entries_off = ((&md.entries as *const Vec<crate::heap::MapEntry> as usize) - md_base) as i32;
        let map_live_off = ((&md.live as *const usize as usize) - md_base) as i32;
        let me = crate::heap::MapEntry { key: crate::heap::MapKey::Int(0), val: Value::Undefined };
        let me_base = &me as *const crate::heap::MapEntry as usize;
        let map_entry_size = std::mem::size_of::<crate::heap::MapEntry>() as i32;
        let map_entry_key_off = ((&me.key as *const crate::heap::MapKey as usize) - me_base) as i32;
        let map_entry_val_off = ((&me.val as *const Value as usize) - me_base) as i32;
        let k_empty = crate::heap::MapKey::Empty;
        let map_key_empty_tag = unsafe { *(&k_empty as *const crate::heap::MapKey as *const u8) };
        let map_key_int_tag = unsafe { *(&me.key as *const crate::heap::MapKey as *const u8) };
        let map_key_int_payload_off = match &me.key {
            crate::heap::MapKey::Int(p) => ((p as *const u32 as usize) - (&me.key as *const crate::heap::MapKey as usize)) as i32,
            _ => unreachable!(),
        };
        let k_pfx = crate::heap::MapKey::PrefixU32(0);
        let map_key_prefix_u32_tag = unsafe { *(&k_pfx as *const crate::heap::MapKey as *const u8) };
        let map_key_prefix_u32_payload_off = match &k_pfx {
            crate::heap::MapKey::PrefixU32(p) => ((p as *const u64 as usize) - (&k_pfx as *const crate::heap::MapKey as usize)) as i32,
            _ => unreachable!(),
        };
        let k_set = Kind::Set(Box::new(md));
        let kind_tag_set = unsafe { *(&k_set as *const Kind as *const u8) };
        let kind_set_box_off = match &k_set {
            Kind::Set(b) => ((b as *const Box<crate::heap::MapData> as usize) - (&k_set as *const Kind as usize)) as i32,
            _ => unreachable!(),
        };
        let (str_len_off, str_hash_off, str_nodes_off, str_inline_len_off, str_inline_buf_off) =
            crate::value::probe_inline_str_layout();
        ExtraLayout {
            kind_tag_set,
            kind_set_box_off,
            map_int_bits_off,
            map_int_slots_off,
            map_prefix_tag_off,
            map_prefix_slots_off,
            map_entries_off,
            map_live_off,
            map_entry_size,
            map_entry_key_off,
            map_entry_val_off,
            map_key_empty_tag,
            map_key_int_tag,
            map_key_int_payload_off,
            map_key_prefix_u32_tag,
            map_key_prefix_u32_payload_off,
            str_len_off,
            str_hash_off,
            str_nodes_off,
            str_inline_len_off,
            str_inline_buf_off,
        }
    })
}

/// Process-wide native builtin function pointer table for verifying unpatched intrinsics.
struct NativeFnTable {
    array_push: usize,
    array_pop: usize,
    str_char_code_at: usize,
    obj_has_own: usize,
    map_set: usize,
    map_get: usize,
    map_has: usize,
    map_delete: usize,
    set_add: usize,
    set_has: usize,
    set_delete: usize,
    math_abs: usize,
    math_sqrt: usize,
    math_imul: usize,
    math_min: usize,
    math_max: usize,
    math_floor: usize,
    math_ceil: usize,
    math_trunc: usize,
}

fn native_ptr_on(rt: &mut Runtime, obj: crate::value::ObjId, name: &str) -> usize {
    let k = crate::value::PropKey::Atom(rt.interner.intern_str(name));
    let Some(p) = rt.heap.get(obj).props.get(k) else { return 0 };
    let crate::heap::Slot::Data(Value::Object(fid)) = p.slot else { return 0 };
    match &rt.heap.get(fid).kind {
        Kind::Native(nat) if nat.special == 0 => match nat.f {
            crate::heap::NativeFn::Ptr(ptr) => ptr as usize,
            _ => 0,
        },
        _ => 0,
    }
}

fn native_fn_table() -> &'static NativeFnTable {
    static TABLE: OnceLock<NativeFnTable> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut rt = Runtime::new();
        let math_k = crate::value::PropKey::Atom(rt.interner.intern_str("Math"));
        let math_obj = match rt.heap.get(rt.global).props.get(math_k).map(|p| &p.slot) {
            Some(crate::heap::Slot::Data(Value::Object(id))) => *id,
            _ => crate::value::ObjId(0),
        };
        let arr_p = rt.intr.array_proto;
        let str_p = rt.intr.string_proto;
        let obj_p = rt.intr.object_proto;
        let map_p = rt.intr.map_proto;
        let set_p = rt.intr.set_proto;
        NativeFnTable {
            array_push: native_ptr_on(&mut rt, arr_p, "push"),
            array_pop: native_ptr_on(&mut rt, arr_p, "pop"),
            str_char_code_at: native_ptr_on(&mut rt, str_p, "charCodeAt"),
            obj_has_own: native_ptr_on(&mut rt, obj_p, "hasOwnProperty"),
            map_set: native_ptr_on(&mut rt, map_p, "set"),
            map_get: native_ptr_on(&mut rt, map_p, "get"),
            map_has: native_ptr_on(&mut rt, map_p, "has"),
            map_delete: native_ptr_on(&mut rt, map_p, "delete"),
            set_add: native_ptr_on(&mut rt, set_p, "add"),
            set_has: native_ptr_on(&mut rt, set_p, "has"),
            set_delete: native_ptr_on(&mut rt, set_p, "delete"),
            math_abs: native_ptr_on(&mut rt, math_obj, "abs"),
            math_sqrt: native_ptr_on(&mut rt, math_obj, "sqrt"),
            math_imul: native_ptr_on(&mut rt, math_obj, "imul"),
            math_min: native_ptr_on(&mut rt, math_obj, "min"),
            math_max: native_ptr_on(&mut rt, math_obj, "max"),
            math_floor: native_ptr_on(&mut rt, math_obj, "floor"),
            math_ceil: native_ptr_on(&mut rt, math_obj, "ceil"),
            math_trunc: native_ptr_on(&mut rt, math_obj, "trunc"),
        }
    })
}

/// Dedicated unboxed `f64` frame-register pool (`xmm6..xmm15`).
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

/// Scratch XMM pool for virtual operand stack (`xmm0..xmm3`; `xmm4`/`xmm5` are temp scratch).
const VSTACK_XMMS: [Xmm; 4] = [Xmm::Xmm0, Xmm::Xmm1, Xmm::Xmm2, Xmm::Xmm3];
const XMM_TMP1: Xmm = Xmm::Xmm4;
const XMM_TMP2: Xmm = Xmm::Xmm5;

/// Callee-saved GPRs saved in the Tier-2 loop prologue.
/// `rbx` = `ctx: *mut JitCtx`; `r12..r15` (+ `rbp`) hold hoisted pointers/lengths!
#[cfg(windows)]
const OPT_SAVED_GPRS: &[Reg] = &[Reg::Rbx, Reg::Rbp, Reg::Rdi, Reg::Rsi, Reg::R12, Reg::R13, Reg::R14, Reg::R15];
#[cfg(not(windows))]
const OPT_SAVED_GPRS: &[Reg] = &[Reg::Rbx, Reg::Rbp, Reg::R12, Reg::R13, Reg::R14, Reg::R15];

/// Available callee-saved GPRs for hoisted loop-invariant object data and integer registers.
const HOIST_GPRS: [Reg; 5] = [Reg::R12, Reg::R13, Reg::R14, Reg::R15, Reg::Rbp];

/// Scratch GPRs for ephemeral exact-integer virtual stack slots (`VSlot::Gpr`).
/// Chosen to be 100% disjoint from `Deopt` (`rcx`, `r8`, `r9`, `rax`), `emit_opt_arith` (`r9`, `rcx`, `r10`),
/// and `GetElem`/`SetElem` (`rax`, `rcx`, `r8`).
const VSTACK_GPRS: [Reg; 2] = [Reg::R11, Reg::Rdx];

const R_CTX: Reg = Reg::Rbx;

/// Stack frame layout (16-byte aligned before any `call`):
/// - `[rsp .. rsp + 32]`: Win64 shadow space (32 B)
/// - `[rsp + 32 .. rsp + 192]`: saved `xmm6..xmm15` (10 × 16 B = 160 B)
/// - `[rsp + 192 .. rsp + 320]`: call-site caller-saved XMM/GPR spill area (16 × 8 B = 128 B)
/// - `[rsp + 320 .. rsp + 336]`: call-site out-param buffer (16 B: `out_num: f64` or `[usize; 2]`)
/// - `[rsp + 336 .. rsp + 344]`: deferred `Op::SetRet` numeric value (`f64`)
/// - `[rsp + 344 .. rsp + 352]`: deferred `Op::SetRet` written flag (`u32`: 0 = untouched, 1 = written)
/// - Total = 352 B + 8 B alignment = 360 B (since `OPT_SAVED_GPRS.len()` is even: 8 on Win, 6 on SysV,
///   entry retaddr 8 B + even*8 + 360 B = multiple of 16!).
const XMM_SAVE_OFF: i32 = 32;
const CALL_SPILL_OFF: i32 = 192;
const CALL_OUT_OFF: i32 = 320;
const SET_RET_VAL_OFF: i32 = 336;
const SET_RET_FLAG_OFF: i32 = 344;
const STR_CUR_PTR_OFF: i32 = 352;
const STR_CUR_LEN_OFF: i32 = 360;
const STR_CUR_CAP_OFF: i32 = 368;
const DYN_OBJ_ID_OFF: i32 = 376;
const STR_POOL_PTR_OFF: i32 = 392;
const OPT_FRAME_BYTES: i32 = 408;

/// Signaling-NaN sentinel stored in a `maybe_undef` `num_map` XMM register when the slot entered
/// the loop as `TAG_UNDEFINED`. Never produced by JS literals or x86-64 SSE arithmetic.
const UNDEF_F64_SENTINEL: u64 = 0x7FF0_0000_510B_CAFE;

/// A compiled Tier-2 optimized loop attached to a `FuncProto`.
pub struct OptLoop {
    pub header_pc: u32,
    pub back_pc: u32,
    pub code: CodeBuf,
}

impl OptLoop {
    #[inline(always)]
    pub fn entry_fn(&self) -> JitEntryFn {
        // SAFETY: byte 0 of `self.code` is the `extern "C" fn(*mut JitCtx)` entry point.
        unsafe { std::mem::transmute(self.code.as_ptr()) }
    }
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum MathOp {
    Abs = 0,
    Sqrt = 1,
    Imul = 2,
    Min = 3,
    Max = 4,
    Floor = 5,
    Ceil = 6,
    Trunc = 7,
}

impl MathOp {
    fn from_name(s: &str) -> Option<MathOp> {
        match s {
            "abs" => Some(MathOp::Abs),
            "sqrt" => Some(MathOp::Sqrt),
            "imul" => Some(MathOp::Imul),
            "min" => Some(MathOp::Min),
            "max" => Some(MathOp::Max),
            "floor" => Some(MathOp::Floor),
            "ceil" => Some(MathOp::Ceil),
            "trunc" => Some(MathOp::Trunc),
            _ => None,
        }
    }
    fn arity(self) -> u32 {
        match self {
            MathOp::Abs | MathOp::Sqrt | MathOp::Floor | MathOp::Ceil | MathOp::Trunc => 1,
            MathOp::Imul | MathOp::Min | MathOp::Max => 2,
        }
    }
    fn native_ptr(self, t: &NativeFnTable) -> usize {
        match self {
            MathOp::Abs => t.math_abs,
            MathOp::Sqrt => t.math_sqrt,
            MathOp::Imul => t.math_imul,
            MathOp::Min => t.math_min,
            MathOp::Max => t.math_max,
            MathOp::Floor => t.math_floor,
            MathOp::Ceil => t.math_ceil,
            MathOp::Trunc => t.math_trunc,
        }
    }
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum MapOp {
    Set = 0,
    Get = 1,
    Has = 2,
    Delete = 3,
}

impl MapOp {
    fn from_name(s: &str) -> Option<MapOp> {
        match s {
            "set" => Some(MapOp::Set),
            "get" => Some(MapOp::Get),
            "has" => Some(MapOp::Has),
            "delete" => Some(MapOp::Delete),
            _ => None,
        }
    }
    fn native_ptr(self, t: &NativeFnTable) -> usize {
        match self {
            MapOp::Set => t.map_set,
            MapOp::Get => t.map_get,
            MapOp::Has => t.map_has,
            MapOp::Delete => t.map_delete,
        }
    }
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum SetOp {
    Add = 0,
    Has = 1,
    Delete = 2,
}

impl SetOp {
    fn from_name(s: &str) -> Option<SetOp> {
        match s {
            "add" => Some(SetOp::Add),
            "has" => Some(SetOp::Has),
            "delete" => Some(SetOp::Delete),
            _ => None,
        }
    }
    fn native_ptr(self, t: &NativeFnTable) -> usize {
        match self {
            SetOp::Add => t.set_add,
            SetOp::Has => t.set_has,
            SetOp::Delete => t.set_delete,
        }
    }
}

#[derive(Copy, Clone, Debug)]
struct HasOwnGuard {
    proto_id: u32,
    proto_is_dict: bool,
    proto_token: usize,
    slot: u32,
    fn_id: u32,
}

#[derive(Copy, Clone, Debug)]
enum HoistKind {
    /// Monomorphic shaped ordinary object: pins `vals_ptr` in `gpr_vals` (if any props are read/written).
    ShapedObj {
        shape: usize,
        all_writable_data: bool,
        max_slot: u32,
        /// Bitmask of slots (0..64) read or written inside the loop (verified `Slot::Data` in pre-header).
        access_mask: u64,
        /// Bitmask of slots (0..64) written inside the loop (also verified writable + `TAG_NUMBER`).
        write_mask: u64,
        /// Bitmask of slots (0..64) read by inlined methods (verified `TAG_NUMBER` in pre-header).
        num_read_mask: u64,
        gpr_vals: Option<Reg>,
        has_own: Option<HasOwnGuard>,
    },
    /// Hoisted loop-invariant closure with `UpvalFast::IncReturn` or `UpvalFast::Env`:
    /// guards closure `ObjId` in pre-header and pins `&target_env.slot` in `gpr_slot`.
    UpvalClosure {
        closure_id: u32,
        target_env: u32,
        env_slot: u32,
        inline_one: bool,
        /// `Some(true)` = `c++; return c`, `Some(false)` = `c--; return c`, `None` = `return c`.
        inc_mode: Option<bool>,
        gpr_slot: Reg,
    },
    /// `Float64Array` (non-tracking, non-detached): pins `data_ptr` in `gpr0`, `len` in `gpr1`.
    Float64Array {
        gpr_data: Reg,
        gpr_len: Reg,
    },
    /// `Int32Array` (non-tracking, non-detached): pins `data_ptr` in `gpr0`, `len` in `gpr1`.
    Int32Array {
        gpr_data: Reg,
        gpr_len: Reg,
    },
    /// Dense `Array` of numbers: pins `elems_ptr` in `gpr0`, `elems_len` (`vec_len`) in `gpr1`.
    DenseArray {
        gpr_elems: Reg,
        gpr_len: Reg,
    },
    /// Dense `Array` of monomorphic shaped ordinary objects: pins `elems_ptr` & `elems_len`.
    DenseArrayOfObjs {
        gpr_elems: Reg,
        gpr_len: Reg,
        elem_shape: usize,
        all_writable_data: bool,
        verified_num_mask: u64,
    },
    /// Dense `Array` used with `a.push(num)` / `a.pop()` / `a.length` in a loop: pins `&heap.objs[a_id]` in `gpr_obj`.
    /// When `cached` is `Some((gpr_ptr, gpr_len, gpr_cap))` (push-only, unaliased, 2-3 spare callee-saved GPRs),
    /// `elems.ptr`, `elems.len`, and optionally `elems.cap` stay in registers across iterations and flush to memory at growth/safepoint/exit.
    DenseArrayPush {
        gpr_obj: Reg,
        cached: Option<(Reg, Reg, Option<Reg>)>,
        array_shape: usize,
        proto_id: u32,
        proto_is_dict: bool,
        proto_token: usize,
        push: Option<(u32, u32)>,
        pop: Option<(u32, u32)>,
    },
    /// Hoisted `Math` object (from `GetGlobal` or local reg): verified in pre-header, zero GPRs used!
    MathObj {
        is_global: bool,
        global_obj: u32,
        global_lex_gen: u32,
        global_dict_token: usize,
        global_slot: u32,
        math_id: u32,
        math_is_dict: bool,
        math_token: usize,
        methods: [Option<(u32, u32)>; 8],
    },
    /// Hoisted loop-invariant string used with `str.charCodeAt(i)` / `str.length`: pins `units_ptr` & `len`.
    AsciiStr {
        gpr_units: Reg,
        gpr_len: Reg,
        proto_id: u32,
        proto_is_dict: bool,
        proto_token: usize,
        cca_slot: u32,
        cca_id: u32,
    },
    /// `Map` used with `set`/`get`/`has`/`delete` in a loop: pins `&mut *Box<MapData>` in `gpr_map`.
    MapOps {
        gpr_map: Reg,
        map_shape: usize,
        proto_id: u32,
        proto_is_dict: bool,
        proto_token: usize,
        methods: [Option<(u32, u32)>; 4],
    },
    /// `Set` used with `add`/`has`/`delete` in a loop: pins `&mut *Box<MapData>` in `gpr_set`.
    SetOps {
        gpr_set: Reg,
        set_shape: usize,
        proto_id: u32,
        proto_is_dict: bool,
        proto_token: usize,
        methods: [Option<(u32, u32)>; 3],
    },
}

#[derive(Copy, Clone, Debug)]
struct HoistedObj {
    /// Frame register slot, or `u16::MAX` for global `Math`.
    reg_slot: u16,
    kind: HoistKind,
}

/// Loop-varying shaped object frame register loaded from `DenseArrayOfObjs` via `GetElem` + `SetReg`.
/// `gpr_vals` holds the current object's `PropMap::vals` pointer (0 before first `SetReg`), while
/// `regs_ptr[reg_slot]` stays synced with `Value::Object(obj_id)`.
#[derive(Copy, Clone, Debug)]
struct DynObjReg {
    reg_slot: u16,
    arr_hi: usize,
    gpr_vals: Reg,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum IntRegKind {
    /// Frame register only modified by `IncReg`/`DecReg` (<= 64 sites, no backward internal jumps).
    /// Guarded to `[-2^30, 2^30 - 1]` in pre-header and at every 1024-iteration safepoint,
    /// guaranteeing exact `i32` representation (sign-extended in 64-bit GPR) and never `-0.0`.
    Counter,
    /// Frame register only written by 32-bit signed bitwise ops (`|`, `&`, `^`, `<<`, `>>`, `~`).
    /// Always exact `i32` (sign-extended in 64-bit GPR) and never `-0.0`.
    BitwiseI32,
}

#[derive(Copy, Clone, Debug)]
struct IntReg {
    reg_slot: u16,
    gpr: Reg,
    kind: IntRegKind,
    /// True if this `Counter` is unconditionally initialized via `Int(imm) -> SetReg(r)` before
    /// any read or internal jump in the loop body, so `TAG_UNDEFINED` at loop entry is allowed
    /// (represented by `i64::MIN` sentinel and skipped when boxing if never written).
    maybe_undef: bool,
}

/// Scalar-promoted property of a non-aliased hoisted `ShapedObj` kept in a callee-saved XMM register.
#[derive(Copy, Clone, Debug)]
struct PromotedProp {
    hoist_idx: usize,
    slot: u32,
    gpr_vals: Reg,
    xmm: Xmm,
    is_written: bool,
}

/// Hoisted loop-invariant `f64` constant kept in a free callee-saved XMM register.
#[derive(Copy, Clone, Debug)]
struct HoistedConst {
    bits: u64,
    xmm: Xmm,
    label: Label,
}

#[derive(Copy, Clone, Debug)]
struct GlobalGuard {
    global_obj: u32,
    global_lex_gen: u32,
    global_dict_token: usize,
}

#[derive(Copy, Clone, Debug)]
struct GlobalNum {
    atom: crate::value::Atom,
    slot: u32,
    is_written: bool,
    xmm: Xmm,
}

#[derive(Clone)]
struct GlobalFn {
    atom: crate::value::Atom,
    slot: u32,
    fn_id: u32,
    proto: std::rc::Rc<FuncProto>,
}

#[derive(Clone)]
struct ShapedProtoGuard {
    hoist_idx: usize,
    proto_id: u32,
    proto_is_dict: bool,
    proto_token: usize,
    slots: Vec<(u32, u32)>,
}

#[derive(Clone)]
struct InlinedMethod {
    recv_hi: usize,
    atom: crate::value::Atom,
    fn_id: u32,
    proto: std::rc::Rc<FuncProto>,
}

/// Provable exact integer range of a `VSlot::Gpr` (never `-0.0`, always exact in both `i64` and `f64`).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum IntRange {
    /// Guaranteed in `[-2^31, 2^31 - 1]` (sign-extended in 64-bit GPR).
    I32,
    /// Guaranteed in `[0, 2^32 - 1]` (zero-extended in 64-bit GPR).
    U32,
    /// Guaranteed in `[-2^48, 2^48]`.
    Safe48,
    /// Guaranteed in `[-2^50, 2^50]`.
    Safe50,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum VSlot {
    /// Unboxed `f64` live in `VSTACK_XMMS[depth_idx]`.
    Num(Xmm),
    /// Unboxed boolean (`0` or `1`) live in `VSTACK_GPRS`.
    Bool(Reg),
    /// Compile-time reference to `hoisted[idx]` (uses zero runtime registers!).
    Obj(usize),
    /// Reference to `dyn_obj_regs[idx]` (synced in `regs_ptr`, `vals_ptr` in callee-saved GPR).
    DynObjReg(usize),
    /// Ephemeral dynamic shaped object from `DenseArrayOfObjs` `GetElem`: `vals_ptr` & `obj_id` in `VSTACK_GPRS`.
    DynObjTmp {
        arr_hi: usize,
        gpr_vals: Reg,
        gpr_id: Reg,
    },
    /// Compile-time reference to `Array.prototype.push` bound to `hoisted[idx]`.
    PushFn(usize),
    /// Compile-time reference to `Array.prototype.pop` bound to `hoisted[idx]`.
    PopFn(usize),
    /// Compile-time reference to `String.prototype.charCodeAt` bound to `hoisted[idx]`.
    CharCodeAtFn(usize),
    /// Compile-time reference to `Object.prototype.hasOwnProperty` bound to `hoisted[idx]`.
    HasOwnFn(usize),
    /// Compile-time reference to `Math.<op>` bound to `hoisted[idx]`.
    MathFn(usize, MathOp),
    /// Compile-time reference to `Map.prototype.<op>` bound to `hoisted[idx]`.
    MapFn(usize, MapOp),
    /// Compile-time reference to `Set.prototype.<op>` bound to `hoisted[idx]`.
    SetFn(usize, SetOp),
    /// Compile-time short string constant (`proto.consts[k]`, `len <= 11`).
    StrConst(u32),
    /// Deferred `prefix_const + u32_gpr` string key for `Map`/`Set` operations.
    PrefixU32(u32, Reg),
    /// Live string register slot (guarded `TAG_STRING` at loop entry, used only for `s += prefix + u32`).
    StrReg(u16),
    /// Deferred `s += prefix_const + u32_gpr` awaiting `Op::SetReg(s)` (`(reg_slot, const_idx, key_gpr, add_pc)`).
    StrAppend(u16, u32, Reg, usize),
    /// Exact integer (never `-0.0`) live in a GPR (either a pinned callee-saved GPR or `VSTACK_GPRS`).
    Gpr(Reg, IntRange),
    /// Compile-time `undefined` (typically `this` for bare function calls).
    Undef,
    /// Compile-time reference to `global_fns[idx]`.
    GlobalFn(usize),
    /// Compile-time reference to `inlined_methods[mi]` bound to `hoisted[hi]`.
    JsMethodFn(usize, usize),
}

enum OptCold {
    /// Normal exit or mid-loop deopt: box all dirty unboxed regs + live virtual stack, exit at `pc`.
    Deopt {
        label: Label,
        pc: usize,
        vstack: Vec<VSlot>,
    },
    /// Loop back-edge safepoint: box unboxed regs, call `jit_safepoint`, reload unboxed regs, resume `header`.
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
    MathUnary {
        label: Label,
        resume: Label,
        src: Xmm,
        dst: Xmm,
        fptr: usize,
    },
}

/// Attempts to compile Tier-2 optimized loops for all eligible `Op::Loop`s in `proto`
/// (both innermost loops and nested outer loops), inspecting live `rt` register values
/// (for `Float64Array` / `DenseArray` / shaped object specialization).
pub fn compile_loops(proto: &FuncProto, rt: &Runtime, reg_base: usize) -> Vec<OptLoop> {
    if proto.is_generator || proto.is_async || proto.ops.is_empty() || proto.ops.len() > 32_768 {
        return Vec::new();
    }
    let mut loops = Vec::new();
    let mut seen_headers = Vec::new();
    for (back_pc, &op) in proto.ops.iter().enumerate() {
        let Op::Loop(header_u32) = op else { continue };
        let header_pc = header_u32 as usize;
        if header_pc >= back_pc || seen_headers.contains(&header_pc) {
            continue;
        }
        let has_inner_loop = proto.ops[header_pc..back_pc].iter().any(|o| matches!(o, Op::Loop(_)));
        seen_headers.push(header_pc);
        let opt = try_compile_loop(proto, rt, reg_base, header_pc, back_pc).or_else(|| {
            if !has_inner_loop {
                crate::jit::opt_ea::try_compile_ea_loop(proto, rt, reg_base, header_pc, back_pc)
            } else {
                None
            }
        });
        if let Some(opt) = opt {
            if crate::jit::config().debug {
                eprintln!(
                    "[jit-opt] compiled Tier-2 loop pc {}..={} -> {} bytes",
                    header_pc,
                    back_pc,
                    opt.code.len()
                );
            }
            loops.push(opt);
        }
    }
    loops.sort_by_key(|l| l.header_pc);
    loops
}

/// Returns `true` if `header_pc..=back_pc` contains only Tier-2-supported bytecode ops and is therefore
/// worth a lazy Tier-2 compilation attempt when first entered (in case live register values were not yet
/// initialized during initial `compile_proto`).
pub fn is_lazy_loop_candidate(proto: &FuncProto, header_pc: usize, back_pc: usize) -> bool {
    if proto.is_generator || proto.is_async || proto.ops.is_empty() || proto.ops.len() > 32_768 {
        return false;
    }
    collect_active_pcs(proto, header_pc, back_pc).is_some()
}

/// Attempts to compile a single loop (`header_pc..=back_pc`) lazily on first entry.
pub fn try_compile_single_loop(
    proto: &FuncProto,
    rt: &Runtime,
    reg_base: usize,
    header_pc: usize,
    back_pc: usize,
) -> Option<OptLoop> {
    if proto.is_generator || proto.is_async || proto.ops.is_empty() || proto.ops.len() > 32_768 {
        return None;
    }
    let has_inner_loop = proto.ops[header_pc..back_pc].iter().any(|o| matches!(o, Op::Loop(_)));
    let opt = try_compile_loop(proto, rt, reg_base, header_pc, back_pc).or_else(|| {
        if !has_inner_loop {
            crate::jit::opt_ea::try_compile_ea_loop(proto, rt, reg_base, header_pc, back_pc)
        } else {
            None
        }
    })?;
    if crate::jit::config().debug {
        eprintln!(
            "[jit-opt] lazily compiled Tier-2 loop pc {}..={} -> {} bytes",
            header_pc,
            back_pc,
            opt.code.len()
        );
    }
    Some(opt)
}

/// Walks the active (post-fusion) instructions in `header_pc..=back_pc`.
/// Returns `None` if any unsupported op or mid-fusion jump target is found.
fn collect_active_pcs(proto: &FuncProto, header_pc: usize, back_pc: usize) -> Option<Vec<usize>> {
    let mut active = Vec::new();
    let mut pc = header_pc;
    while pc <= back_pc {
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
            Op::Nop
            | Op::Undef
            | Op::Int(_)
            | Op::Const(_)
            | Op::True
            | Op::False
            | Op::Not
            | Op::Pop
            | Op::SetRet
            | Op::Dup
            | Op::GetReg(_)
            | Op::GetRegChecked { .. }
            | Op::SetReg(_)
            | Op::SetRegChecked { .. }
            | Op::IncReg { .. }
            | Op::DecReg { .. }
            | Op::GetRegProp { .. }
            | Op::GetRegCheckedProp { .. }
            | Op::GetGlobal(_)
            | Op::SetGlobal(_)
            | Op::GetProp(_)
            | Op::GetMethod(_)
            | Op::Call(0)
            | Op::Call(1)
            | Op::Call(2)
            | Op::SetProp(_)
            | Op::SetPropPop(_)
            | Op::GetElem
            | Op::SetElem
            | Op::SetElemPop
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
            | Op::ToNumeric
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
            | Op::Loop(_) => 1,
            _ => return None,
        };
        pc += step;
    }
    if pc != back_pc + 1 {
        return None;
    }
    // Verify every internal jump lands on an active instruction `pc`.
    for &p in &active {
        let target = match proto.ops[p] {
            Op::Jump(t) | Op::Loop(t) | Op::JumpIfFalse(t) | Op::JumpIfTrue(t) | Op::JumpIfNotCmp { target: t, .. } => Some(t as usize),
            Op::CmpRR { .. } | Op::CmpRI { .. } | Op::CmpRK { .. } => match proto.ops[p + 3] {
                Op::JumpIfNotCmp { target, .. } => Some(target as usize),
                _ => None,
            },
            Op::CmpTR { .. } | Op::CmpTI { .. } | Op::CmpTK { .. } => match proto.ops[p + 2] {
                Op::JumpIfNotCmp { target, .. } => Some(target as usize),
                _ => None,
            },
            _ => None,
        };
        if let Some(t) = target {
            if t >= header_pc && t <= back_pc && active.binary_search(&t).is_err() {
                return None;
            }
        }
    }
    Some(active)
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum SimMethodTarget {
    Hoisted(usize),
    GlobalMath(u32),
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum SimSlot {
    Num,
    Bool,
    Undef,
    Obj(usize),
    GlobalMath(u32),
    GlobalFn(usize),
    DynObj(usize),
    Method(SimMethodTarget, u32),
    StrConst(u32),
    PrefixU32(u32),
    StrReg(u16),
    StrAppend(u16, u32),
}

/// If `proto.consts[ci]` is a 1..=3 char Latin-1 string, returns `(prefix_hi_bits, max_n)` so
/// `prefix_hi_bits | (key_u32 as u64)` can be passed directly to `pack_short_prefix_u32`
/// whenever `key_u32 < max_n` (guaranteeing `plen + dlen <= 7`).
fn short_prefix_const_info(proto: &FuncProto, ci: u32) -> Option<(u64, u32)> {
    let Value::String(s) = proto.consts.get(ci as usize)? else {
        return None;
    };
    let units = s.as_slice();
    let plen = units.len();
    if plen == 0 || plen > 3 {
        return None;
    }
    let mut hi = (plen as u64) << 56;
    for (i, &u) in units.iter().enumerate() {
        if u > 0xFF {
            return None;
        }
        hi |= (u as u64) << (32 + i * 8);
    }
    let max_n = match plen {
        1 => 1_000_000,
        2 => 100_000,
        3 => 10_000,
        _ => unreachable!(),
    };
    Some((hi, max_n))
}

fn resolve_holder_method(
    rt: &Runtime,
    holder_id: crate::value::ObjId,
    atom: crate::value::Atom,
    want_ptr: usize,
) -> Option<(bool, usize, u32, u32)> {
    if want_ptr == 0 {
        return None;
    }
    let holder = rt.heap.get(holder_id);
    if holder.has_host_hooks {
        return None;
    }
    let (is_dict, token, slot, fid) = if let Some(d) = &holder.props.dict {
        let slot = d
            .entries
            .iter()
            .position(|e| matches!(e, Some((crate::value::PropKey::Atom(a), _)) if *a == atom))? as u32;
        let Some((_, prop)) = &d.entries[slot as usize] else { return None };
        let crate::heap::Slot::Data(Value::Object(fid)) = prop.slot else { return None };
        (true, d.token, slot, fid)
    } else {
        let sh = holder.props.shaped_token();
        if sh == 0 {
            return None;
        }
        let slot = holder
            .props
            .shape
            .as_ref()?
            .keys()
            .iter()
            .position(|k| *k == crate::value::PropKey::Atom(atom))? as u32;
        let crate::heap::Slot::Data(Value::Object(fid)) = holder.props.vals.get(slot as usize)?.slot else { return None };
        (false, sh, slot, fid)
    };
    let matches_native = matches!(
        &rt.heap.get(fid).kind,
        Kind::Native(nat) if nat.special == 0 && matches!(nat.f, crate::heap::NativeFn::Ptr(p) if p as usize == want_ptr)
    );
    if !matches_native {
        return None;
    }
    Some((is_dict, token, slot, fid.0))
}

fn resolve_ic_slot(
    proto: &FuncProto,
    ic: u32,
    expected_shape: usize,
    props: &crate::heap::PropMap,
    is_write: bool,
) -> Option<u32> {
    if expected_shape == 0 {
        return None;
    }
    let e = proto.ics.get(ic as usize)?;
    let ic_shape = e.shape.get();
    let slot = if ic_shape == expected_shape && e.holder.get() == u32::MAX {
        e.slot.get()
    } else if ic_shape == 0 {
        let s = props.slot_of(crate::value::PropKey::Atom(e.name))?;
        let p = props.shaped_slot(s)?;
        if !matches!(p.slot, crate::heap::Slot::Data(_)) {
            return None;
        }
        if is_write && (p.flags & W) == 0 {
            return None;
        }
        s as u32
    } else {
        return None;
    };
    if slot >= 64 {
        return None;
    }
    Some(slot)
}

fn is_array_index_str(units: &[u16]) -> bool {
    if units.is_empty() || units.len() > 10 {
        return false;
    }
    if units.len() > 1 && units[0] == b'0' as u16 {
        return false;
    }
    let mut n: u64 = 0;
    for &u in units {
        if u < b'0' as u16 || u > b'9' as u16 {
            return false;
        }
        n = n * 10 + (u - b'0' as u16) as u64;
    }
    n < u32::MAX as u64
}

fn resolve_holder_closure(
    rt: &Runtime,
    cur_realm: u16,
    holder_id: crate::value::ObjId,
    atom: crate::value::Atom,
) -> Option<(bool, usize, u32, u32, std::rc::Rc<FuncProto>)> {
    let holder = rt.heap.get(holder_id);
    if holder.has_host_hooks {
        return None;
    }
    let (is_dict, token, slot, fid) = if let Some(d) = &holder.props.dict {
        let slot = d
            .entries
            .iter()
            .position(|e| matches!(e, Some((crate::value::PropKey::Atom(a), _)) if *a == atom))? as u32;
        let Some((_, prop)) = &d.entries[slot as usize] else { return None };
        let crate::heap::Slot::Data(Value::Object(fid)) = prop.slot else { return None };
        (true, d.token, slot, fid)
    } else {
        let sh = holder.props.shaped_token();
        if sh == 0 {
            return None;
        }
        let slot = holder
            .props
            .shape
            .as_ref()?
            .keys()
            .iter()
            .position(|k| *k == crate::value::PropKey::Atom(atom))? as u32;
        let crate::heap::Slot::Data(Value::Object(fid)) = holder.props.vals.get(slot as usize)?.slot else { return None };
        (false, sh, slot, fid)
    };
    let Kind::Closure(cl) = &rt.heap.get(fid).kind else { return None };
    if cl.realm != cur_realm
        || !cl.proto.no_env
        || cl.proto.needs_args
        || cl.proto.is_async
        || cl.proto.is_generator
        || cl.proto.is_class_ctor()
    {
        return None;
    }
    Some((is_dict, token, slot, fid.0, cl.proto.clone()))
}

fn resolve_global_num(rt: &Runtime, atom: crate::value::Atom, need_writable: bool) -> Option<(GlobalGuard, u32)> {
    if rt.global_lex.contains_key(&atom) {
        return None;
    }
    let gobj = rt.heap.get(rt.global);
    if gobj.has_host_hooks || matches!(gobj.kind, Kind::Proxy(_)) {
        return None;
    }
    let gdict = gobj.props.dict.as_ref()?;
    let slot = gdict
        .entries
        .iter()
        .position(|e| matches!(e, Some((crate::value::PropKey::Atom(a), _)) if *a == atom))? as u32;
    let Some((_, gprop)) = &gdict.entries[slot as usize] else { return None };
    if !matches!(gprop.slot, crate::heap::Slot::Data(Value::Number(_))) {
        return None;
    }
    if need_writable && (gprop.flags & W) == 0 {
        return None;
    }
    Some((
        GlobalGuard {
            global_obj: rt.global.0,
            global_lex_gen: rt.global_lex_gen,
            global_dict_token: gdict.token,
        },
        slot,
    ))
}

fn resolve_global_fn(
    rt: &Runtime,
    cur_realm: u16,
    atom: crate::value::Atom,
) -> Option<(GlobalGuard, u32, u32, std::rc::Rc<FuncProto>)> {
    if rt.global_lex.contains_key(&atom) {
        return None;
    }
    let gobj = rt.heap.get(rt.global);
    if gobj.has_host_hooks || matches!(gobj.kind, Kind::Proxy(_)) {
        return None;
    }
    let gdict = gobj.props.dict.as_ref()?;
    let slot = gdict
        .entries
        .iter()
        .position(|e| matches!(e, Some((crate::value::PropKey::Atom(a), _)) if *a == atom))? as u32;
    let Some((_, gprop)) = &gdict.entries[slot as usize] else { return None };
    let crate::heap::Slot::Data(Value::Object(fid)) = gprop.slot else { return None };
    let Kind::Closure(cl) = &rt.heap.get(fid).kind else { return None };
    if cl.realm != cur_realm
        || !cl.proto.no_env
        || cl.proto.needs_args
        || cl.proto.is_async
        || cl.proto.is_generator
        || cl.proto.is_class_ctor()
    {
        return None;
    }
    Some((
        GlobalGuard {
            global_obj: rt.global.0,
            global_lex_gen: rt.global_lex_gen,
            global_dict_token: gdict.token,
        },
        slot,
        fid.0,
        cl.proto.clone(),
    ))
}

fn register_global_num_cand(cands: &mut Vec<(crate::value::Atom, u32, bool)>, atom: crate::value::Atom, slot: u32, written: bool) {
    if let Some(e) = cands.iter_mut().find(|(a, _, _)| *a == atom) {
        if written {
            e.2 = true;
        }
    } else {
        cands.push((atom, slot, written));
    }
}

fn register_global_fn(
    fns: &mut Vec<GlobalFn>,
    atom: crate::value::Atom,
    slot: u32,
    fn_id: u32,
    proto: std::rc::Rc<FuncProto>,
) -> usize {
    if let Some(i) = fns.iter().position(|f| f.atom == atom) {
        i
    } else {
        fns.push(GlobalFn { atom, slot, fn_id, proto });
        fns.len() - 1
    }
}

fn register_shaped_proto_guard(
    guards: &mut Vec<ShapedProtoGuard>,
    hoist_idx: usize,
    proto_id: u32,
    proto_is_dict: bool,
    proto_token: usize,
    proto_slot: u32,
    fn_id: u32,
) -> Option<()> {
    if let Some(g) = guards.iter_mut().find(|g| g.hoist_idx == hoist_idx) {
        if g.proto_id != proto_id || g.proto_is_dict != proto_is_dict || g.proto_token != proto_token {
            return None;
        }
        if !g.slots.contains(&(proto_slot, fn_id)) {
            g.slots.push((proto_slot, fn_id));
        }
    } else {
        guards.push(ShapedProtoGuard {
            hoist_idx,
            proto_id,
            proto_is_dict,
            proto_token,
            slots: vec![(proto_slot, fn_id)],
        });
    }
    Some(())
}

fn register_inlined_method(
    methods: &mut Vec<InlinedMethod>,
    recv_hi: usize,
    atom: crate::value::Atom,
    fn_id: u32,
    proto: std::rc::Rc<FuncProto>,
) -> usize {
    if let Some(i) = methods.iter().position(|m| m.recv_hi == recv_hi && m.atom == atom) {
        i
    } else {
        methods.push(InlinedMethod { recv_hi, atom, fn_id, proto });
        methods.len() - 1
    }
}

fn analyze_inline_global_fn(
    rt: &Runtime,
    cur_realm: u16,
    callee: &FuncProto,
    argc: usize,
    depth: usize,
    global_num_cands: &mut Vec<(crate::value::Atom, u32, bool)>,
    global_fns: &mut Vec<GlobalFn>,
) -> Option<()> {
    if depth > 2 || argc > 2 {
        return None;
    }
    if !callee.no_env
        || callee.needs_args
        || callee.is_async
        || callee.is_generator
        || callee.is_class_ctor()
        || callee.param_slots.len() != argc
        || callee.nregs != argc as u32
        || !callee.param_slots.iter().enumerate().all(|(i, &s)| s == (crate::bytecode::REG_FLAG | i as u16))
    {
        return None;
    }
    #[derive(Copy, Clone, PartialEq, Eq)]
    enum GSim {
        Num,
        Undef,
        Fn(usize),
    }
    let mut sim: Vec<GSim> = Vec::new();
    let mut pc = callee.entry_pc;
    let mut steps = 0usize;
    while pc < callee.ops.len() {
        steps += 1;
        if steps > 64 {
            return None;
        }
        let op = callee.ops[pc];
        match op {
            Op::Nop => pc += 1,
            Op::Undef => {
                sim.push(GSim::Undef);
                pc += 1;
            }
            Op::Int(_) => {
                sim.push(GSim::Num);
                pc += 1;
            }
            Op::Const(k) => {
                if !matches!(callee.consts.get(k as usize), Some(Value::Number(_))) {
                    return None;
                }
                sim.push(GSim::Num);
                pc += 1;
            }
            Op::GetReg(r) | Op::GetRegChecked { slot: r, .. } => {
                if (r as usize) >= argc {
                    return None;
                }
                sim.push(GSim::Num);
                pc += 1;
            }
            Op::Pop => {
                sim.pop()?;
                pc += 1;
            }
            Op::Dup => {
                let t = *sim.last()?;
                sim.push(t);
                pc += 1;
            }
            Op::ToNumeric => {
                if *sim.last()? != GSim::Num {
                    return None;
                }
                pc += 1;
            }
            Op::GetGlobal(ic) => {
                let atom = callee.ics.get(ic as usize)?.name;
                if let Some((_, slot)) = resolve_global_num(rt, atom, false) {
                    register_global_num_cand(global_num_cands, atom, slot, false);
                    sim.push(GSim::Num);
                } else if depth < 2 {
                    let (_, slot, fn_id, sub_proto) = resolve_global_fn(rt, cur_realm, atom)?;
                    let gi = register_global_fn(global_fns, atom, slot, fn_id, sub_proto);
                    sim.push(GSim::Fn(gi));
                } else {
                    return None;
                }
                pc += 1;
            }
            Op::SetGlobal(atom_u32) => {
                if sim.pop()? != GSim::Num {
                    return None;
                }
                let atom = crate::value::Atom(atom_u32);
                let (_, slot) = resolve_global_num(rt, atom, true)?;
                register_global_num_cand(global_num_cands, atom, slot, true);
                pc += 1;
            }
            Op::Add | Op::Sub | Op::Mul | Op::Div | Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr | Op::UShr => {
                if sim.pop()? != GSim::Num || sim.pop()? != GSim::Num {
                    return None;
                }
                sim.push(GSim::Num);
                pc += 1;
            }
            Op::Neg | Op::BitNot | Op::Inc | Op::Dec => {
                if *sim.last()? != GSim::Num {
                    return None;
                }
                pc += 1;
            }
            Op::ArithRR { a, b } => {
                if (a as usize) >= argc
                    || (b as usize) >= argc
                    || !callee.ops.get(pc + 3).is_some_and(|o| is_fast_arith(*o))
                    || matches!(callee.ops.get(pc + 4), Some(Op::SetReg(_) | Op::SetRegChecked { .. }))
                {
                    return None;
                }
                sim.push(GSim::Num);
                pc += 4;
            }
            Op::ArithRI { a, .. } => {
                if (a as usize) >= argc
                    || !callee.ops.get(pc + 3).is_some_and(|o| is_fast_arith(*o))
                    || matches!(callee.ops.get(pc + 4), Some(Op::SetReg(_) | Op::SetRegChecked { .. }))
                {
                    return None;
                }
                sim.push(GSim::Num);
                pc += 4;
            }
            Op::ArithRK { a, k } => {
                if (a as usize) >= argc
                    || !matches!(callee.consts.get(k as usize), Some(Value::Number(_)))
                    || !callee.ops.get(pc + 3).is_some_and(|o| is_fast_arith(*o))
                    || matches!(callee.ops.get(pc + 4), Some(Op::SetReg(_) | Op::SetRegChecked { .. }))
                {
                    return None;
                }
                sim.push(GSim::Num);
                pc += 4;
            }
            Op::ArithTR { b } => {
                if (b as usize) >= argc
                    || *sim.last()? != GSim::Num
                    || !callee.ops.get(pc + 2).is_some_and(|o| is_fast_arith(*o))
                    || matches!(callee.ops.get(pc + 3), Some(Op::SetReg(_) | Op::SetRegChecked { .. }))
                {
                    return None;
                }
                pc += 3;
            }
            Op::ArithTI { .. } => {
                if *sim.last()? != GSim::Num
                    || !callee.ops.get(pc + 2).is_some_and(|o| is_fast_arith(*o))
                    || matches!(callee.ops.get(pc + 3), Some(Op::SetReg(_) | Op::SetRegChecked { .. }))
                {
                    return None;
                }
                pc += 3;
            }
            Op::ArithTK { k } => {
                if *sim.last()? != GSim::Num
                    || !matches!(callee.consts.get(k as usize), Some(Value::Number(_)))
                    || !callee.ops.get(pc + 2).is_some_and(|o| is_fast_arith(*o))
                    || matches!(callee.ops.get(pc + 3), Some(Op::SetReg(_) | Op::SetRegChecked { .. }))
                {
                    return None;
                }
                pc += 3;
            }
            Op::Call(sub_argc) if sub_argc <= 2 && depth < 2 => {
                for _ in 0..sub_argc {
                    if sim.pop()? != GSim::Num {
                        return None;
                    }
                }
                if sim.pop()? != GSim::Undef {
                    return None;
                }
                let GSim::Fn(sub_gi) = sim.pop()? else { return None };
                let sub_proto = global_fns[sub_gi].proto.clone();
                analyze_inline_global_fn(
                    rt,
                    cur_realm,
                    &sub_proto,
                    sub_argc as usize,
                    depth + 1,
                    global_num_cands,
                    global_fns,
                )?;
                sim.push(GSim::Num);
                pc += 1;
            }
            Op::Return => {
                return if sim.len() == 1 && sim[0] == GSim::Num { Some(()) } else { None };
            }
            _ => return None,
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn analyze_inline_method(
    rt: &Runtime,
    cur_realm: u16,
    reg_base: usize,
    hoisted_candidates: &[u16],
    recv_hi: usize,
    callee: &FuncProto,
    arg_kinds: &[SimSlot],
    depth: usize,
    extra_shaped_reads: &mut Vec<(usize, u32)>,
    method_prop_slots: &mut std::collections::HashMap<(usize, crate::value::Atom), u32>,
    shaped_proto_guards: &mut Vec<ShapedProtoGuard>,
    inlined_methods: &mut Vec<InlinedMethod>,
) -> Option<()> {
    let argc = arg_kinds.len();
    if depth > 2 || argc > 2 {
        return None;
    }
    if !callee.no_env
        || callee.needs_args
        || callee.is_async
        || callee.is_generator
        || callee.is_class_ctor()
        || callee.param_slots.len() != argc
        || callee.nregs != argc as u32
        || !callee.param_slots.iter().enumerate().all(|(i, &s)| s == (crate::bytecode::REG_FLAG | i as u16))
    {
        return None;
    }
    #[derive(Copy, Clone, PartialEq, Eq)]
    enum MSim {
        Num,
        Obj(usize),
        Method(usize, usize),
    }
    let resolve_obj_prop = |hi: usize, ic: u32, extra_reads: &mut Vec<(usize, u32)>, pslots: &mut std::collections::HashMap<(usize, crate::value::Atom), u32>| -> Option<()> {
        let reg_slot = *hoisted_candidates.get(hi)?;
        let Some(Some(Value::Object(obj_id))) = rt.heap.reg_stack.get(reg_base + reg_slot as usize) else {
            return None;
        };
        let obj = rt.heap.get(*obj_id);
        if obj.has_host_hooks || !matches!(obj.kind, Kind::Ordinary) {
            return None;
        }
        let shape = obj.props.shaped_token();
        let slot = resolve_ic_slot(callee, ic, shape, &obj.props, false)?;
        if !matches!(obj.props.shaped_slot(slot as usize)?.slot, crate::heap::Slot::Data(Value::Number(_))) {
            return None;
        }
        let atom = callee.ics.get(ic as usize)?.name;
        if let Some(&prev) = pslots.get(&(hi, atom)) {
            if prev != slot {
                return None;
            }
        } else {
            pslots.insert((hi, atom), slot);
        }
        if !extra_reads.contains(&(hi, slot)) {
            extra_reads.push((hi, slot));
        }
        Some(())
    };
    let mut sim: Vec<MSim> = Vec::new();
    let mut pc = callee.entry_pc;
    let mut steps = 0usize;
    while pc < callee.ops.len() {
        steps += 1;
        if steps > 64 {
            return None;
        }
        let op = callee.ops[pc];
        match op {
            Op::Nop => pc += 1,
            Op::LoadThis => {
                sim.push(MSim::Obj(recv_hi));
                pc += 1;
            }
            Op::Int(_) => {
                sim.push(MSim::Num);
                pc += 1;
            }
            Op::Const(k) => {
                if !matches!(callee.consts.get(k as usize), Some(Value::Number(_))) {
                    return None;
                }
                sim.push(MSim::Num);
                pc += 1;
            }
            Op::GetReg(r) | Op::GetRegChecked { slot: r, .. } => {
                match *arg_kinds.get(r as usize)? {
                    SimSlot::Num => sim.push(MSim::Num),
                    SimSlot::Obj(ahi) => sim.push(MSim::Obj(ahi)),
                    _ => return None,
                }
                pc += 1;
            }
            Op::Pop => {
                sim.pop()?;
                pc += 1;
            }
            Op::Dup => {
                let t = *sim.last()?;
                sim.push(t);
                pc += 1;
            }
            Op::ToNumeric => {
                if *sim.last()? != MSim::Num {
                    return None;
                }
                pc += 1;
            }
            Op::GetProp(ic) => {
                let MSim::Obj(hi) = sim.pop()? else { return None };
                resolve_obj_prop(hi, ic, extra_shaped_reads, method_prop_slots)?;
                sim.push(MSim::Num);
                pc += 1;
            }
            Op::GetRegProp { slot: r, name: ic } | Op::GetRegCheckedProp { slot: r, aux: ic } => {
                let real_ic = if matches!(op, Op::GetRegCheckedProp { .. }) {
                    *callee.aux.get(ic as usize + 1)?
                } else {
                    ic
                };
                let SimSlot::Obj(hi) = *arg_kinds.get(r as usize)? else { return None };
                resolve_obj_prop(hi, real_ic, extra_shaped_reads, method_prop_slots)?;
                sim.push(MSim::Num);
                pc += 1;
            }
            Op::GetMethod(ic) if depth < 2 => {
                let MSim::Obj(hi) = sim.pop()? else { return None };
                let atom = callee.ics.get(ic as usize)?.name;
                let reg_slot = *hoisted_candidates.get(hi)?;
                let Some(Some(Value::Object(obj_id))) = rt.heap.reg_stack.get(reg_base + reg_slot as usize) else {
                    return None;
                };
                let obj = rt.heap.get(*obj_id);
                if obj.has_host_hooks
                    || !matches!(obj.kind, Kind::Ordinary)
                    || obj.props.shaped_token() == 0
                    || obj.props.contains(crate::value::PropKey::Atom(atom))
                {
                    return None;
                }
                let proto_id = obj.proto?;
                let (proto_is_dict, proto_token, proto_slot, fn_id, sub_proto) =
                    resolve_holder_closure(rt, cur_realm, proto_id, atom)?;
                register_shaped_proto_guard(
                    shaped_proto_guards,
                    hi,
                    proto_id.0,
                    proto_is_dict,
                    proto_token,
                    proto_slot,
                    fn_id,
                )?;
                let mi = register_inlined_method(inlined_methods, hi, atom, fn_id, sub_proto);
                sim.push(MSim::Method(hi, mi));
                sim.push(MSim::Obj(hi));
                pc += 1;
            }
            Op::Call(sub_argc) if sub_argc <= 2 && depth < 2 => {
                let mut sub_args = Vec::with_capacity(sub_argc as usize);
                for _ in 0..sub_argc {
                    match sim.pop()? {
                        MSim::Num => sub_args.push(SimSlot::Num),
                        MSim::Obj(ahi) => sub_args.push(SimSlot::Obj(ahi)),
                        _ => return None,
                    }
                }
                sub_args.reverse();
                let MSim::Obj(this_hi) = sim.pop()? else { return None };
                let MSim::Method(fn_hi, sub_mi) = sim.pop()? else { return None };
                if fn_hi != this_hi {
                    return None;
                }
                let sub_proto = inlined_methods[sub_mi].proto.clone();
                analyze_inline_method(
                    rt,
                    cur_realm,
                    reg_base,
                    hoisted_candidates,
                    this_hi,
                    &sub_proto,
                    &sub_args,
                    depth + 1,
                    extra_shaped_reads,
                    method_prop_slots,
                    shaped_proto_guards,
                    inlined_methods,
                )?;
                sim.push(MSim::Num);
                pc += 1;
            }
            Op::Add | Op::Sub | Op::Mul | Op::Div | Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr | Op::UShr => {
                if sim.pop()? != MSim::Num || sim.pop()? != MSim::Num {
                    return None;
                }
                sim.push(MSim::Num);
                pc += 1;
            }
            Op::Neg | Op::BitNot | Op::Inc | Op::Dec => {
                if *sim.last()? != MSim::Num {
                    return None;
                }
                pc += 1;
            }
            Op::ArithRR { a, b } => {
                if arg_kinds.get(a as usize) != Some(&SimSlot::Num)
                    || arg_kinds.get(b as usize) != Some(&SimSlot::Num)
                    || !callee.ops.get(pc + 3).is_some_and(|o| is_fast_arith(*o))
                    || matches!(callee.ops.get(pc + 4), Some(Op::SetReg(_) | Op::SetRegChecked { .. }))
                {
                    return None;
                }
                sim.push(MSim::Num);
                pc += 4;
            }
            Op::ArithRI { a, .. } => {
                if arg_kinds.get(a as usize) != Some(&SimSlot::Num)
                    || !callee.ops.get(pc + 3).is_some_and(|o| is_fast_arith(*o))
                    || matches!(callee.ops.get(pc + 4), Some(Op::SetReg(_) | Op::SetRegChecked { .. }))
                {
                    return None;
                }
                sim.push(MSim::Num);
                pc += 4;
            }
            Op::ArithRK { a, k } => {
                if arg_kinds.get(a as usize) != Some(&SimSlot::Num)
                    || !matches!(callee.consts.get(k as usize), Some(Value::Number(_)))
                    || !callee.ops.get(pc + 3).is_some_and(|o| is_fast_arith(*o))
                    || matches!(callee.ops.get(pc + 4), Some(Op::SetReg(_) | Op::SetRegChecked { .. }))
                {
                    return None;
                }
                sim.push(MSim::Num);
                pc += 4;
            }
            Op::ArithTR { b } => {
                if arg_kinds.get(b as usize) != Some(&SimSlot::Num)
                    || *sim.last()? != MSim::Num
                    || !callee.ops.get(pc + 2).is_some_and(|o| is_fast_arith(*o))
                    || matches!(callee.ops.get(pc + 3), Some(Op::SetReg(_) | Op::SetRegChecked { .. }))
                {
                    return None;
                }
                pc += 3;
            }
            Op::ArithTI { .. } => {
                if *sim.last()? != MSim::Num
                    || !callee.ops.get(pc + 2).is_some_and(|o| is_fast_arith(*o))
                    || matches!(callee.ops.get(pc + 3), Some(Op::SetReg(_) | Op::SetRegChecked { .. }))
                {
                    return None;
                }
                pc += 3;
            }
            Op::ArithTK { k } => {
                if *sim.last()? != MSim::Num
                    || !matches!(callee.consts.get(k as usize), Some(Value::Number(_)))
                    || !callee.ops.get(pc + 2).is_some_and(|o| is_fast_arith(*o))
                    || matches!(callee.ops.get(pc + 3), Some(Op::SetReg(_) | Op::SetRegChecked { .. }))
                {
                    return None;
                }
                pc += 3;
            }
            Op::Return => {
                return if sim.len() == 1 && sim[0] == MSim::Num { Some(()) } else { None };
            }
            _ => return None,
        }
    }
    None
}

fn try_compile_loop(proto: &FuncProto, rt: &Runtime, reg_base: usize, header_pc: usize, back_pc: usize) -> Option<OptLoop> {
    let active = collect_active_pcs(proto, header_pc, back_pc)?;
    let cur_realm = rt.frames.last().map(|f| f.realm).unwrap_or(0);

    // Gather read/written register sets and object-access usage.
    let mut written_regs: Vec<u16> = Vec::new();
    let mut arith_num_regs: Vec<u16> = Vec::new();
    let mut all_reg_uses: Vec<u16> = Vec::new();
    let mut prop_obj_regs: Vec<(u16, u32, bool)> = Vec::new(); // (reg_slot, ic_idx, is_write)
    let mut elem_obj_regs: Vec<u16> = Vec::new();
    let mut method_regs: Vec<(u16, u32)> = Vec::new(); // (reg_slot, ic_idx)
    let mut global_math_ics: Vec<u32> = Vec::new();
    let mut global_math_methods: Vec<u32> = Vec::new(); // method ic indices
    let mut global_guard: Option<GlobalGuard> = None;
    let mut global_num_cands: Vec<(crate::value::Atom, u32, bool)> = Vec::new(); // (atom, slot, is_written)
    let mut global_fns: Vec<GlobalFn> = Vec::new();
    let mut has_set_ret = false;

    let add_uniq = |v: &mut Vec<u16>, r: u16| {
        if !v.contains(&r) {
            v.push(r);
        }
    };

    // Pass 1: identify written regs and direct arithmetic/comparison register uses.
    for &pc in &active {
        let op = proto.ops[pc];
        match op {
            Op::SetReg(s) | Op::SetRegChecked { slot: s, .. } => {
                add_uniq(&mut written_regs, s);
                add_uniq(&mut all_reg_uses, s);
            }
            Op::IncReg { slot, .. } | Op::DecReg { slot, .. } => {
                add_uniq(&mut written_regs, slot);
                add_uniq(&mut arith_num_regs, slot);
                add_uniq(&mut all_reg_uses, slot);
            }
            Op::CmpRR { a, b } => {
                add_uniq(&mut arith_num_regs, a);
                add_uniq(&mut arith_num_regs, b);
                add_uniq(&mut all_reg_uses, a);
                add_uniq(&mut all_reg_uses, b);
            }
            Op::CmpRI { a, .. } | Op::CmpRK { a, .. } => {
                add_uniq(&mut arith_num_regs, a);
                add_uniq(&mut all_reg_uses, a);
            }
            Op::CmpTR { b } | Op::ArithTR { b } => {
                add_uniq(&mut arith_num_regs, b);
                add_uniq(&mut all_reg_uses, b);
                if matches!(op, Op::ArithTR { .. }) {
                    if let Some(&Op::SetReg(d) | &Op::SetRegChecked { slot: d, .. }) = proto.ops.get(pc + 3) {
                        add_uniq(&mut written_regs, d);
                        add_uniq(&mut arith_num_regs, d);
                        add_uniq(&mut all_reg_uses, d);
                    }
                }
            }
            Op::ArithTI { .. } | Op::ArithTK { .. } => {
                if let Some(&Op::SetReg(d) | &Op::SetRegChecked { slot: d, .. }) = proto.ops.get(pc + 3) {
                    add_uniq(&mut written_regs, d);
                    add_uniq(&mut arith_num_regs, d);
                    add_uniq(&mut all_reg_uses, d);
                }
            }
            Op::ArithRR { a, b } => {
                add_uniq(&mut arith_num_regs, a);
                add_uniq(&mut arith_num_regs, b);
                add_uniq(&mut all_reg_uses, a);
                add_uniq(&mut all_reg_uses, b);
                if let Some(&Op::SetReg(d) | &Op::SetRegChecked { slot: d, .. }) = proto.ops.get(pc + 4) {
                    add_uniq(&mut written_regs, d);
                    add_uniq(&mut arith_num_regs, d);
                    add_uniq(&mut all_reg_uses, d);
                }
            }
            Op::ArithRI { a, .. } | Op::ArithRK { a, .. } => {
                add_uniq(&mut arith_num_regs, a);
                add_uniq(&mut all_reg_uses, a);
                if let Some(&Op::SetReg(d) | &Op::SetRegChecked { slot: d, .. }) = proto.ops.get(pc + 4) {
                    add_uniq(&mut written_regs, d);
                    add_uniq(&mut arith_num_regs, d);
                    add_uniq(&mut all_reg_uses, d);
                }
            }
            Op::GetReg(s) | Op::GetRegChecked { slot: s, .. } => {
                add_uniq(&mut all_reg_uses, s);
            }
            Op::GetRegProp { slot, .. } | Op::GetRegCheckedProp { slot, .. } => {
                add_uniq(&mut all_reg_uses, slot);
            }
            Op::GetGlobal(ic) => {
                let name = proto.ics.get(ic as usize)?.name;
                if rt.interner.get(name).to_string() == "Math" {
                    if !global_math_ics.contains(&ic) {
                        global_math_ics.push(ic);
                    }
                } else if let Some((gg, slot)) = resolve_global_num(rt, name, false) {
                    global_guard = Some(gg);
                    register_global_num_cand(&mut global_num_cands, name, slot, false);
                } else if let Some((gg, slot, fn_id, fn_proto)) = resolve_global_fn(rt, cur_realm, name) {
                    global_guard = Some(gg);
                    register_global_fn(&mut global_fns, name, slot, fn_id, fn_proto);
                } else {
                    return None;
                }
            }
            Op::SetGlobal(atom_u32) => {
                let name = crate::value::Atom(atom_u32);
                let (gg, slot) = resolve_global_num(rt, name, true)?;
                global_guard = Some(gg);
                register_global_num_cand(&mut global_num_cands, name, slot, true);
            }
            Op::Const(k) => {
                if !matches!(proto.consts.get(k as usize), Some(Value::Number(_)))
                    && !matches!(proto.consts.get(k as usize), Some(Value::String(s)) if s.len() <= 11)
                {
                    return None;
                }
            }
            _ => {}
        }
    }

    // Pass 2: check `GetReg`/`GetRegChecked`/`GetRegProp` uses: if a register is NOT written and NOT used
    // in arithmetic/comparisons, and holds a live Object or String in `rt.heap.reg_stack[reg_base + slot]`,
    // classify it as a candidate hoisted object/string!
    let mut hoisted_candidates: Vec<u16> = Vec::new();
    let mut str_append_regs: Vec<u16> = Vec::new();
    for &slot in &all_reg_uses {
        if (slot as u32) >= proto.nregs {
            return None;
        }
        if arith_num_regs.contains(&slot) {
            continue;
        }
        if written_regs.contains(&slot) {
            let is_live_str = rt
                .heap
                .reg_stack
                .get(reg_base + slot as usize)
                .and_then(|o| o.as_ref())
                .is_some_and(|v| v.is_string());
            if is_live_str {
                add_uniq(&mut str_append_regs, slot);
            }
            continue;
        }
        let is_live_hoistable = rt
            .heap
            .reg_stack
            .get(reg_base + slot as usize)
            .and_then(|o| o.as_ref())
            .is_some_and(|v| v.is_object() || v.is_string());
        if is_live_hoistable {
            add_uniq(&mut hoisted_candidates, slot);
        }
    }

    // Detect candidate `DenseArrayOfObjs` (dense arrays whose live elements are monomorphic shaped Ordinary objects).
    let dense_obj_shapes: Vec<Option<usize>> = hoisted_candidates
        .iter()
        .map(|&slot| {
            let Some(Some(Value::Object(obj_id))) = rt.heap.reg_stack.get(reg_base + slot as usize) else {
                return None;
            };
            let obj = rt.heap.get(*obj_id);
            if obj.has_host_hooks {
                return None;
            }
            let Kind::Array(ad) = &obj.kind else { return None };
            if ad.elems.is_empty() || ad.elems.len() != ad.len as usize {
                return None;
            }
            let Some(Value::Object(first_id)) = ad.elems[0] else { return None };
            let first = rt.heap.get(first_id);
            if first.has_host_hooks || !matches!(first.kind, Kind::Ordinary) || first.props.dict.is_some() {
                return None;
            }
            let sh = first.props.shaped_token();
            if sh == 0 { None } else { Some(sh) }
        })
        .collect();

    // Verify virtual stack depth is consistent at every internal branch target (no unbalanced if/else),
    // and collect `dyn_obj_reg_cands`, `dyn_prop_ics`, `prop_obj_regs`, `method_regs`, `set_elem_cands`.
    let mut sim_stack: Vec<SimSlot> = Vec::new();
    let mut max_vstack_depth = 0usize;
    let mut entry_depths: Vec<Option<usize>> = vec![None; active.len()];
    let mut is_jump_target: Vec<bool> = vec![false; active.len()];
    let mut no_backward_internal_jumps = true;
    let mut no_backward_nonloop_jumps = true;
    let mut has_nonempty_internal_merge = false;
    let mut dyn_obj_reg_cands: Vec<(u16, usize)> = Vec::new(); // (reg_slot, arr_cand_idx)
    let mut dyn_prop_ics: Vec<(usize, u32, bool)> = Vec::new(); // (arr_cand_idx, ic, is_write)
    let mut set_elem_cands: Vec<usize> = Vec::new();
    let mut has_own_cands: Vec<(usize, u32)> = Vec::new(); // (cand_idx, str_const_k)
    let mut upval_call_cands: Vec<usize> = Vec::new(); // hoisted_candidates indices called as `g()`
    let mut global_fn_calls: Vec<(usize, usize)> = Vec::new(); // (global_fns idx, argc)
    let mut js_method_calls: Vec<(usize, u32, Vec<SimSlot>)> = Vec::new(); // (cand_idx, m_ic, arg_kinds)

    let is_live_ordinary_proto_method = |hi: usize, m_ic: u32| -> bool {
        let Some(e) = proto.ics.get(m_ic as usize) else { return false };
        if rt.interner.get(e.name).to_string() == "hasOwnProperty" {
            return false;
        }
        let reg_slot = hoisted_candidates[hi];
        let Some(Some(Value::Object(obj_id))) = rt.heap.reg_stack.get(reg_base + reg_slot as usize) else {
            return false;
        };
        let obj = rt.heap.get(*obj_id);
        !obj.has_host_hooks
            && matches!(obj.kind, Kind::Ordinary)
            && obj.props.shaped_token() != 0
            && !obj.props.contains(crate::value::PropKey::Atom(e.name))
    };

    for (idx, &pc) in active.iter().enumerate() {
        if let Some(expected) = entry_depths[idx] {
            if sim_stack.len() != expected {
                return None;
            }
        } else {
            entry_depths[idx] = Some(sim_stack.len());
        }
        let op = proto.ops[pc];
        match op {
            Op::Undef => sim_stack.push(SimSlot::Undef),
            Op::ToNumeric => {
                if *sim_stack.last()? != SimSlot::Num {
                    return None;
                }
            }
            Op::GetGlobal(ic) => {
                let name = proto.ics.get(ic as usize)?.name;
                if global_math_ics.contains(&ic) {
                    sim_stack.push(SimSlot::GlobalMath(ic));
                } else if let Some(gi) = global_fns.iter().position(|f| f.atom == name) {
                    sim_stack.push(SimSlot::GlobalFn(gi));
                } else if global_num_cands.iter().any(|&(a, _, _)| a == name) {
                    sim_stack.push(SimSlot::Num);
                } else {
                    return None;
                }
            }
            Op::SetGlobal(_) => {
                if sim_stack.pop()? != SimSlot::Num {
                    return None;
                }
            }
            Op::GetReg(s) | Op::GetRegChecked { slot: s, .. } => {
                if let Some(hi) = hoisted_candidates.iter().position(|&r| r == s) {
                    sim_stack.push(SimSlot::Obj(hi));
                } else if str_append_regs.contains(&s) {
                    sim_stack.push(SimSlot::StrReg(s));
                } else if let Some(&(_, arr_hi)) = dyn_obj_reg_cands.iter().find(|&&(r, _)| r == s) {
                    sim_stack.push(SimSlot::DynObj(arr_hi));
                } else {
                    sim_stack.push(SimSlot::Num);
                }
            }
            Op::GetRegProp { slot, name: ic } => {
                if let Some(&(_, arr_hi)) = dyn_obj_reg_cands.iter().find(|&&(r, _)| r == slot) {
                    dyn_prop_ics.push((arr_hi, ic, false));
                } else {
                    prop_obj_regs.push((slot, ic, false));
                }
                sim_stack.push(SimSlot::Num);
            }
            Op::GetRegCheckedProp { slot, aux } => {
                let ic = *proto.aux.get(aux as usize + 1)?;
                if let Some(&(_, arr_hi)) = dyn_obj_reg_cands.iter().find(|&&(r, _)| r == slot) {
                    dyn_prop_ics.push((arr_hi, ic, false));
                } else {
                    prop_obj_regs.push((slot, ic, false));
                }
                sim_stack.push(SimSlot::Num);
            }
            Op::Int(_) => sim_stack.push(SimSlot::Num),
            Op::Const(k) => match proto.consts.get(k as usize) {
                Some(Value::Number(_)) => sim_stack.push(SimSlot::Num),
                Some(Value::String(s)) if s.len() <= 11 => sim_stack.push(SimSlot::StrConst(k)),
                _ => return None,
            },
            Op::True | Op::False => sim_stack.push(SimSlot::Bool),
            Op::Not => {
                if !matches!(sim_stack.pop()?, SimSlot::Num | SimSlot::Bool) {
                    return None;
                }
                sim_stack.push(SimSlot::Bool);
            }
            Op::Dup => {
                let top = *sim_stack.last()?;
                sim_stack.push(top);
            }
            Op::Pop => {
                sim_stack.pop()?;
            }
            Op::SetRet => {
                if sim_stack.pop()? != SimSlot::Num {
                    return None;
                }
                has_set_ret = true;
            }
            Op::SetReg(s) | Op::SetRegChecked { slot: s, .. } => match sim_stack.pop()? {
                SimSlot::Num => {
                    if dyn_obj_reg_cands.iter().any(|&(r, _)| r == s) || str_append_regs.contains(&s) {
                        return None;
                    }
                }
                SimSlot::StrAppend(src_s, _) if src_s == s && str_append_regs.contains(&s) => {}
                SimSlot::DynObj(arr_hi) => {
                    if arith_num_regs.contains(&s) || hoisted_candidates.contains(&s) || str_append_regs.contains(&s) {
                        return None;
                    }
                    if let Some(&(_, prev)) = dyn_obj_reg_cands.iter().find(|&&(r, _)| r == s) {
                        if prev != arr_hi {
                            return None;
                        }
                    } else {
                        dyn_obj_reg_cands.push((s, arr_hi));
                    }
                }
                _ => return None,
            },
            Op::GetProp(ic) => {
                match sim_stack.pop()? {
                    SimSlot::Obj(hi) => prop_obj_regs.push((hoisted_candidates[hi], ic, false)),
                    SimSlot::DynObj(arr_hi) => dyn_prop_ics.push((arr_hi, ic, false)),
                    _ => return None,
                }
                sim_stack.push(SimSlot::Num);
            }
            Op::GetMethod(ic) => match sim_stack.pop()? {
                SimSlot::Obj(hi) => {
                    method_regs.push((hoisted_candidates[hi], ic));
                    sim_stack.push(SimSlot::Method(SimMethodTarget::Hoisted(hi), ic));
                    sim_stack.push(SimSlot::Obj(hi));
                }
                SimSlot::GlobalMath(m_ic) => {
                    if !global_math_methods.contains(&ic) {
                        global_math_methods.push(ic);
                    }
                    sim_stack.push(SimSlot::Method(SimMethodTarget::GlobalMath(m_ic), ic));
                    sim_stack.push(SimSlot::GlobalMath(m_ic));
                }
                _ => return None,
            },
            Op::Call(0) => {
                let this_s = sim_stack.pop()?;
                let fn_s = sim_stack.pop()?;
                match fn_s {
                    SimSlot::Obj(hi) if this_s == SimSlot::Undef => {
                        if !upval_call_cands.contains(&hi) {
                            upval_call_cands.push(hi);
                        }
                        sim_stack.push(SimSlot::Num);
                    }
                    SimSlot::GlobalFn(gi) if this_s == SimSlot::Undef => {
                        global_fn_calls.push((gi, 0));
                        sim_stack.push(SimSlot::Num);
                    }
                    SimSlot::Method(SimMethodTarget::Hoisted(hi), m_ic) if this_s == SimSlot::Obj(hi) => {
                        if is_live_ordinary_proto_method(hi, m_ic) {
                            js_method_calls.push((hi, m_ic, Vec::new()));
                            sim_stack.push(SimSlot::Num);
                        } else {
                            let mname = rt.interner.get(proto.ics.get(m_ic as usize)?.name).to_string();
                            match mname.as_str() {
                                "pop" | "charCodeAt" => sim_stack.push(SimSlot::Num),
                                _ => return None,
                            }
                        }
                    }
                    _ => return None,
                }
            }
            Op::Call(1) => {
                let arg0 = sim_stack.pop()?;
                let this_s = sim_stack.pop()?;
                let fn_s = sim_stack.pop()?;
                match fn_s {
                    SimSlot::GlobalFn(gi) if this_s == SimSlot::Undef && arg0 == SimSlot::Num => {
                        global_fn_calls.push((gi, 1));
                        sim_stack.push(SimSlot::Num);
                    }
                    SimSlot::Method(target, m_ic) => {
                        let mname = rt.interner.get(proto.ics.get(m_ic as usize)?.name).to_string();
                        match target {
                            SimMethodTarget::GlobalMath(m_ic_g) => {
                                if this_s != SimSlot::GlobalMath(m_ic_g) || arg0 != SimSlot::Num {
                                    return None;
                                }
                                let mop = MathOp::from_name(&mname)?;
                                if mop.arity() != 1 {
                                    return None;
                                }
                                sim_stack.push(SimSlot::Num);
                            }
                            SimMethodTarget::Hoisted(hi) => {
                                if this_s != SimSlot::Obj(hi) {
                                    return None;
                                }
                                if is_live_ordinary_proto_method(hi, m_ic) {
                                    if !matches!(arg0, SimSlot::Num | SimSlot::Obj(_)) {
                                        return None;
                                    }
                                    js_method_calls.push((hi, m_ic, vec![arg0]));
                                    sim_stack.push(SimSlot::Num);
                                } else {
                                    match mname.as_str() {
                                        "push" => {
                                            if !matches!(arg0, SimSlot::Num | SimSlot::PrefixU32(_)) {
                                                return None;
                                            }
                                            sim_stack.push(SimSlot::Num);
                                        }
                                        "charCodeAt" => {
                                            if arg0 != SimSlot::Num {
                                                return None;
                                            }
                                            sim_stack.push(SimSlot::Num);
                                        }
                                        "abs" | "sqrt" | "floor" | "ceil" | "trunc" => {
                                            if arg0 != SimSlot::Num {
                                                return None;
                                            }
                                            sim_stack.push(SimSlot::Num);
                                        }
                                        "get" => {
                                            if !matches!(arg0, SimSlot::Num | SimSlot::PrefixU32(_)) {
                                                return None;
                                            }
                                            sim_stack.push(SimSlot::Num);
                                        }
                                        "has" | "delete" => {
                                            if !matches!(arg0, SimSlot::Num | SimSlot::PrefixU32(_)) {
                                                return None;
                                            }
                                            sim_stack.push(SimSlot::Bool);
                                        }
                                        "add" => {
                                            if !matches!(arg0, SimSlot::Num | SimSlot::PrefixU32(_)) {
                                                return None;
                                            }
                                            sim_stack.push(SimSlot::Obj(hi));
                                        }
                                        "hasOwnProperty" => {
                                            let SimSlot::StrConst(ci) = arg0 else { return None };
                                            has_own_cands.push((hi, ci));
                                            sim_stack.push(SimSlot::Bool);
                                        }
                                        _ => return None,
                                    }
                                }
                            }
                        }
                    }
                    _ => return None,
                }
            }
            Op::Call(2) => {
                let arg1 = sim_stack.pop()?;
                let arg0 = sim_stack.pop()?;
                let this_s = sim_stack.pop()?;
                let fn_s = sim_stack.pop()?;
                match fn_s {
                    SimSlot::GlobalFn(gi) if this_s == SimSlot::Undef && arg0 == SimSlot::Num && arg1 == SimSlot::Num => {
                        global_fn_calls.push((gi, 2));
                        sim_stack.push(SimSlot::Num);
                    }
                    SimSlot::Method(target, m_ic) => {
                        let mname = rt.interner.get(proto.ics.get(m_ic as usize)?.name).to_string();
                        match target {
                            SimMethodTarget::GlobalMath(m_ic_g) => {
                                if this_s != SimSlot::GlobalMath(m_ic_g) || arg0 != SimSlot::Num || arg1 != SimSlot::Num {
                                    return None;
                                }
                                let mop = MathOp::from_name(&mname)?;
                                if mop.arity() != 2 {
                                    return None;
                                }
                                sim_stack.push(SimSlot::Num);
                            }
                            SimMethodTarget::Hoisted(hi) => {
                                if this_s != SimSlot::Obj(hi) {
                                    return None;
                                }
                                if is_live_ordinary_proto_method(hi, m_ic) {
                                    if !matches!(arg0, SimSlot::Num | SimSlot::Obj(_))
                                        || !matches!(arg1, SimSlot::Num | SimSlot::Obj(_))
                                    {
                                        return None;
                                    }
                                    js_method_calls.push((hi, m_ic, vec![arg0, arg1]));
                                    sim_stack.push(SimSlot::Num);
                                } else {
                                    match mname.as_str() {
                                        "set" => {
                                            if arg1 != SimSlot::Num || !matches!(arg0, SimSlot::Num | SimSlot::PrefixU32(_)) {
                                                return None;
                                            }
                                            sim_stack.push(SimSlot::Obj(hi));
                                        }
                                        "imul" | "min" | "max" => {
                                            if arg0 != SimSlot::Num || arg1 != SimSlot::Num {
                                                return None;
                                            }
                                            sim_stack.push(SimSlot::Num);
                                        }
                                        _ => return None,
                                    }
                                }
                            }
                        }
                    }
                    _ => return None,
                }
            }
            Op::SetProp(ic) | Op::SetPropPop(ic) => {
                let keep = matches!(op, Op::SetProp(_));
                if sim_stack.pop()? != SimSlot::Num {
                    return None;
                }
                match sim_stack.pop()? {
                    SimSlot::Obj(hi) => prop_obj_regs.push((hoisted_candidates[hi], ic, true)),
                    SimSlot::DynObj(arr_hi) => dyn_prop_ics.push((arr_hi, ic, true)),
                    _ => return None,
                }
                if keep {
                    sim_stack.push(SimSlot::Num);
                }
            }
            Op::GetElem => {
                if sim_stack.pop()? != SimSlot::Num {
                    return None;
                }
                let SimSlot::Obj(hi) = sim_stack.pop()? else { return None };
                add_uniq(&mut elem_obj_regs, hoisted_candidates[hi]);
                if dense_obj_shapes[hi].is_some() {
                    sim_stack.push(SimSlot::DynObj(hi));
                } else {
                    sim_stack.push(SimSlot::Num);
                }
            }
            Op::SetElem | Op::SetElemPop => {
                let keep = matches!(op, Op::SetElem);
                if sim_stack.pop()? != SimSlot::Num {
                    return None;
                }
                if sim_stack.pop()? != SimSlot::Num {
                    return None;
                }
                let SimSlot::Obj(hi) = sim_stack.pop()? else { return None };
                add_uniq(&mut elem_obj_regs, hoisted_candidates[hi]);
                if !set_elem_cands.contains(&hi) {
                    set_elem_cands.push(hi);
                }
                if keep {
                    sim_stack.push(SimSlot::Num);
                }
            }
            Op::Add => {
                let b = sim_stack.pop()?;
                let a = sim_stack.pop()?;
                match (a, b) {
                    (SimSlot::Num, SimSlot::Num) => sim_stack.push(SimSlot::Num),
                    (SimSlot::StrConst(ci), SimSlot::Num) => sim_stack.push(SimSlot::PrefixU32(ci)),
                    (SimSlot::StrReg(s), SimSlot::PrefixU32(ci)) => sim_stack.push(SimSlot::StrAppend(s, ci)),
                    _ => return None,
                }
            }
            Op::Sub | Op::Mul | Op::Div | Op::Mod | Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr | Op::UShr => {
                if sim_stack.pop()? != SimSlot::Num || sim_stack.pop()? != SimSlot::Num {
                    return None;
                }
                sim_stack.push(SimSlot::Num);
            }
            Op::Eq | Op::Ne | Op::StrictEq | Op::StrictNe => {
                let b = sim_stack.pop()?;
                let a = sim_stack.pop()?;
                if !matches!((a, b), (SimSlot::Num, SimSlot::Num) | (SimSlot::Bool, SimSlot::Bool)) {
                    return None;
                }
                sim_stack.push(SimSlot::Bool);
            }
            Op::Lt | Op::Gt | Op::Le | Op::Ge => {
                if sim_stack.pop()? != SimSlot::Num || sim_stack.pop()? != SimSlot::Num {
                    return None;
                }
                sim_stack.push(SimSlot::Bool);
            }
            Op::Neg | Op::BitNot | Op::Inc | Op::Dec => {
                if *sim_stack.last()? != SimSlot::Num {
                    return None;
                }
            }
            Op::ArithRR { .. } | Op::ArithRI { .. } | Op::ArithRK { .. } => {
                let has_store = matches!(proto.ops.get(pc + 4), Some(Op::SetReg(_) | Op::SetRegChecked { .. }));
                if !has_store {
                    sim_stack.push(SimSlot::Num);
                }
            }
            Op::ArithTR { .. } | Op::ArithTI { .. } | Op::ArithTK { .. } => {
                let has_store = matches!(proto.ops.get(pc + 3), Some(Op::SetReg(_) | Op::SetRegChecked { .. }));
                if matches!(op, Op::ArithTR { .. })
                    && !has_store
                    && matches!(proto.ops.get(pc + 2), Some(Op::Add))
                    && matches!(sim_stack.last(), Some(SimSlot::StrConst(_)))
                {
                    if let Some(SimSlot::StrConst(ci)) = sim_stack.pop() {
                        sim_stack.push(SimSlot::PrefixU32(ci));
                    }
                } else {
                    if *sim_stack.last()? != SimSlot::Num {
                        return None;
                    }
                    if has_store {
                        sim_stack.pop()?;
                    }
                }
            }
            Op::CmpTR { .. } | Op::CmpTI { .. } | Op::CmpTK { .. } => {
                if sim_stack.pop()? != SimSlot::Num {
                    return None;
                }
            }
            Op::JumpIfNotCmp { .. } => {
                if sim_stack.pop()? != SimSlot::Num || sim_stack.pop()? != SimSlot::Num {
                    return None;
                }
            }
            Op::JumpIfFalse(_) | Op::JumpIfTrue(_) => {
                if !matches!(sim_stack.pop()?, SimSlot::Num | SimSlot::Bool) {
                    return None;
                }
            }
            Op::CmpRR { .. } | Op::CmpRI { .. } | Op::CmpRK { .. } | Op::IncReg { .. } | Op::DecReg { .. } | Op::Nop | Op::Jump(_) | Op::Loop(_) => {}
            _ => return None,
        }
        max_vstack_depth = max_vstack_depth.max(sim_stack.len());
        // Record depth at any internal jump target.
        let target = match op {
            Op::Jump(t) | Op::Loop(t) | Op::JumpIfFalse(t) | Op::JumpIfTrue(t) | Op::JumpIfNotCmp { target: t, .. } => Some(t as usize),
            Op::CmpRR { .. } | Op::CmpRI { .. } | Op::CmpRK { .. } => match proto.ops[pc + 3] {
                Op::JumpIfNotCmp { target, .. } => Some(target as usize),
                _ => None,
            },
            Op::CmpTR { .. } | Op::CmpTI { .. } | Op::CmpTK { .. } => match proto.ops[pc + 2] {
                Op::JumpIfNotCmp { target, .. } => Some(target as usize),
                _ => None,
            },
            _ => None,
        };
        if let Some(t) = target {
            if (!matches!(op, Op::Loop(_)) || t != header_pc) && t >= header_pc && t <= pc {
                no_backward_internal_jumps = false;
            }
            if !matches!(op, Op::Loop(_)) && t >= header_pc && t <= pc {
                no_backward_nonloop_jumps = false;
            }
            if let Ok(ti) = active.binary_search(&t) {
                is_jump_target[ti] = true;
                if !sim_stack.is_empty() {
                    has_nonempty_internal_merge = true;
                }
                if let Some(prev) = entry_depths[ti] {
                    if prev != sim_stack.len() {
                        return None;
                    }
                } else {
                    entry_depths[ti] = Some(sim_stack.len());
                }
            }
        }
        // Unconditional internal jumps can't leave non-empty stack across dead code in linear order.
        if matches!(op, Op::Jump(_)) && !sim_stack.is_empty() {
            return None;
        }
    }
    if !sim_stack.is_empty() {
        return None;
    }

    // Analyze inlined global function calls (up to 2 levels deep) and ensure no GlobalFn is written.
    for &(gi, argc) in &global_fn_calls {
        let fn_proto = global_fns[gi].proto.clone();
        analyze_inline_global_fn(
            rt,
            cur_realm,
            &fn_proto,
            argc,
            1,
            &mut global_num_cands,
            &mut global_fns,
        )?;
    }
    for gf in &global_fns {
        if global_num_cands.iter().any(|&(a, _, _)| a == gf.atom) {
            return None;
        }
    }

    // Analyze inlined JS method calls on hoisted `ShapedObj`s BEFORE allocating `gpr_vals`.
    let mut extra_shaped_reads: Vec<(usize, u32)> = Vec::new();
    let mut method_prop_slots: std::collections::HashMap<(usize, crate::value::Atom), u32> = std::collections::HashMap::new();
    let mut shaped_proto_guards: Vec<ShapedProtoGuard> = Vec::new();
    let mut inlined_methods: Vec<InlinedMethod> = Vec::new();
    for (hi, m_ic, arg_kinds) in &js_method_calls {
        let atom = proto.ics.get(*m_ic as usize)?.name;
        let reg_slot = hoisted_candidates[*hi];
        let Some(Some(Value::Object(obj_id))) = rt.heap.reg_stack.get(reg_base + reg_slot as usize) else {
            return None;
        };
        let obj = rt.heap.get(*obj_id);
        let proto_id = obj.proto?;
        let (proto_is_dict, proto_token, proto_slot, fn_id, m_proto) =
            resolve_holder_closure(rt, cur_realm, proto_id, atom)?;
        register_shaped_proto_guard(
            &mut shaped_proto_guards,
            *hi,
            proto_id.0,
            proto_is_dict,
            proto_token,
            proto_slot,
            fn_id,
        )?;
        let mi = register_inlined_method(&mut inlined_methods, *hi, atom, fn_id, m_proto);
        let callee_proto = inlined_methods[mi].proto.clone();
        analyze_inline_method(
            rt,
            cur_realm,
            reg_base,
            &hoisted_candidates,
            *hi,
            &callee_proto,
            arg_kinds,
            1,
            &mut extra_shaped_reads,
            &mut method_prop_slots,
            &mut shaped_proto_guards,
            &mut inlined_methods,
        )?;
    }

    // Build `num_regs`: every used register that is neither hoisted, a `DynObjReg`, nor a `str_append_reg`.
    let mut num_regs: Vec<u16> = Vec::new();
    for &r in &all_reg_uses {
        if !hoisted_candidates.contains(&r)
            && !str_append_regs.contains(&r)
            && !dyn_obj_reg_cands.iter().any(|&(dr, _)| dr == r)
        {
            add_uniq(&mut num_regs, r);
        }
    }
    if num_regs.len() > NUM_REG_POOL.len() {
        return None;
    }

    // Build `HoistedObj` descriptors by inspecting live objects & warmed (or cold) `PropIc`s.
    let mut hoisted: Vec<HoistedObj> = Vec::new();
    // Hoisted typed arrays whose `.length` the loop reads: their pre-header checks that `length`
    // is still the intrinsic getter (`baseline::emit_ta_length_guard`).
    let mut ta_len_guard: Vec<u16> = Vec::new();
    let mut resolved_ic_slots: std::collections::HashMap<u32, u32> = std::collections::HashMap::new();
    let mut next_gpr = 0usize;
    let fns = native_fn_table();

    for (cand_idx, &reg_slot) in hoisted_candidates.iter().enumerate() {
        let live_val = rt.heap.reg_stack.get(reg_base + reg_slot as usize).and_then(|o| o.as_ref())?;
        let my_methods: Vec<u32> = method_regs.iter().filter(|&&(r, _)| r == reg_slot).map(|&(_, ic)| ic).collect();

        // Hoisted loop-invariant String (`str.charCodeAt(i)` / `str.length`)
        if let Value::String(_) = live_val {
            if my_methods.is_empty() || elem_obj_regs.contains(&reg_slot) {
                return None;
            }
            for &(r, ic, is_w) in &prop_obj_regs {
                if r == reg_slot && (is_w || proto.ics.get(ic as usize).is_none_or(|e| e.name != atoms::LENGTH)) {
                    return None;
                }
            }
            let cca_atom = proto.ics.get(my_methods[0] as usize)?.name;
            if rt.interner.get(cca_atom).to_string() != "charCodeAt" {
                return None;
            }
            for &ic in &my_methods {
                if proto.ics.get(ic as usize).is_none_or(|e| e.name != cca_atom) {
                    return None;
                }
            }
            let proto_id = rt.intr.string_proto;
            let (proto_is_dict, proto_token, cca_slot, cca_id) =
                resolve_holder_method(rt, proto_id, cca_atom, fns.str_char_code_at)?;
            if next_gpr + 2 > HOIST_GPRS.len() {
                return None;
            }
            let g0 = HOIST_GPRS[next_gpr];
            let g1 = HOIST_GPRS[next_gpr + 1];
            next_gpr += 2;
            hoisted.push(HoistedObj {
                reg_slot,
                kind: HoistKind::AsciiStr {
                    gpr_units: g0,
                    gpr_len: g1,
                    proto_id: proto_id.0,
                    proto_is_dict,
                    proto_token,
                    cca_slot,
                    cca_id,
                },
            });
            continue;
        }

        let Value::Object(obj_id) = *live_val else { return None };
        let obj = rt.heap.get(obj_id);
        if obj.has_host_hooks {
            return None;
        }
        let kind = match &obj.kind {
            Kind::TypedArray(ta)
                if my_methods.is_empty()
                    && !ta.tracking
                    && matches!(ta.kind, TaKind::F64 | TaKind::I32)
                    && matches!(&rt.heap.get(ta.buffer).kind, Kind::ArrayBuffer(b) if b.max.is_none() && !b.detached) =>
            {
                for &(r, ic, is_w) in &prop_obj_regs {
                    if r == reg_slot && (is_w || proto.ics.get(ic as usize).is_none_or(|e| e.name != atoms::LENGTH)) {
                        return None;
                    }
                }
                if prop_obj_regs.iter().any(|&(r, _, _)| r == reg_slot) {
                    // The loop reads `.length`: remember the prototype now if its chain is intact,
                    // so the pre-header's check passes without a trip through the interpreter.
                    rt.note_typed_length_proto(obj_id);
                    ta_len_guard.push(reg_slot);
                }
                if next_gpr + 2 > HOIST_GPRS.len() {
                    return None;
                }
                let g0 = HOIST_GPRS[next_gpr];
                let g1 = HOIST_GPRS[next_gpr + 1];
                next_gpr += 2;
                if ta.kind == TaKind::F64 {
                    HoistKind::Float64Array { gpr_data: g0, gpr_len: g1 }
                } else {
                    HoistKind::Int32Array { gpr_data: g0, gpr_len: g1 }
                }
            }
            Kind::Array(ad) => {
                if !my_methods.is_empty() {
                    // DenseArrayPush: supports `push`, `pop`, and `.length` (no `GetElem`/`SetElem`).
                    if elem_obj_regs.contains(&reg_slot) {
                        return None;
                    }
                    for &(r, ic, is_w) in &prop_obj_regs {
                        if r == reg_slot && (is_w || proto.ics.get(ic as usize).is_none_or(|e| e.name != atoms::LENGTH)) {
                            return None;
                        }
                    }
                    if !obj.extensible || obj.props.dict.is_some() || crate::builtins::array::proto_has_indices(rt, obj_id) {
                        return None;
                    }
                    let array_shape = obj.props.shaped_token();
                    let proto_id = obj.proto?;
                    let mut push_info: Option<(u32, u32)> = None;
                    let mut pop_info: Option<(u32, u32)> = None;
                    let mut proto_meta: Option<(bool, usize)> = None;
                    for &ic in &my_methods {
                        let atom = proto.ics.get(ic as usize)?.name;
                        if obj.props.contains(crate::value::PropKey::Atom(atom)) {
                            return None;
                        }
                        let mname = rt.interner.get(atom).to_string();
                        let (is_dict, tok, slot, fid) = match mname.as_str() {
                            "push" => resolve_holder_method(rt, proto_id, atom, fns.array_push)?,
                            "pop" => resolve_holder_method(rt, proto_id, atom, fns.array_pop)?,
                            _ => return None,
                        };
                        if let Some((pd, pt)) = proto_meta {
                            if pd != is_dict || pt != tok {
                                return None;
                            }
                        } else {
                            proto_meta = Some((is_dict, tok));
                        }
                        if mname == "push" {
                            push_info = Some((slot, fid));
                        } else {
                            pop_info = Some((slot, fid));
                        }
                    }
                    let (proto_is_dict, proto_token) = proto_meta?;
                    if next_gpr + 1 > HOIST_GPRS.len() {
                        return None;
                    }
                    let g0 = HOIST_GPRS[next_gpr];
                    next_gpr += 1;
                    HoistKind::DenseArrayPush {
                        gpr_obj: g0,
                        cached: None,
                        array_shape,
                        proto_id: proto_id.0,
                        proto_is_dict,
                        proto_token,
                        push: push_info,
                        pop: pop_info,
                    }
                } else {
                    for &(r, ic, is_w) in &prop_obj_regs {
                        if r == reg_slot && (is_w || proto.ics.get(ic as usize).is_none_or(|e| e.name != atoms::LENGTH)) {
                            return None;
                        }
                    }
                    if next_gpr + 2 > HOIST_GPRS.len() {
                        return None;
                    }
                    let g0 = HOIST_GPRS[next_gpr];
                    let g1 = HOIST_GPRS[next_gpr + 1];
                    next_gpr += 2;
                    if let Some(elem_shape) = dense_obj_shapes[cand_idx] {
                        if set_elem_cands.contains(&cand_idx) {
                            return None;
                        }
                        let Some(Some(Value::Object(first_id))) = ad.elems.first() else { return None };
                        let first = rt.heap.get(*first_id);
                        if first.props.shaped_token() != elem_shape {
                            return None;
                        }
                        let mut max_slot = 0u32;
                        for &(arr_hi, ic, is_w) in &dyn_prop_ics {
                            if arr_hi != cand_idx {
                                continue;
                            }
                            let slot = resolve_ic_slot(proto, ic, elem_shape, &first.props, is_w)?;
                            if let Some(&prev) = resolved_ic_slots.get(&ic) {
                                if prev != slot {
                                    return None;
                                }
                            } else {
                                resolved_ic_slots.insert(ic, slot);
                            }
                            max_slot = max_slot.max(slot);
                        }
                        if first.props.vals.len() <= max_slot as usize {
                            return None;
                        }
                        let all_writable_data = first.props.shape().is_some_and(|s| s.all_writable_data());
                        HoistKind::DenseArrayOfObjs { gpr_elems: g0, gpr_len: g1, elem_shape, all_writable_data, verified_num_mask: 0 }
                    } else {
                        HoistKind::DenseArray { gpr_elems: g0, gpr_len: g1 }
                    }
                }
            }
            Kind::Map(_) => {
                if my_methods.is_empty()
                    || prop_obj_regs.iter().any(|&(r, _, _)| r == reg_slot)
                    || elem_obj_regs.contains(&reg_slot)
                    || obj.props.dict.is_some()
                {
                    return None;
                }
                let map_shape = obj.props.shaped_token();
                let proto_id = obj.proto?;
                let mut methods = [None; 4];
                let mut proto_meta: Option<(bool, usize)> = None;
                for &ic in &my_methods {
                    let atom = proto.ics.get(ic as usize)?.name;
                    if obj.props.contains(crate::value::PropKey::Atom(atom)) {
                        return None;
                    }
                    let mname = rt.interner.get(atom).to_string();
                    let mop = MapOp::from_name(&mname)?;
                    let (is_dict, tok, slot, fid) = resolve_holder_method(rt, proto_id, atom, mop.native_ptr(fns))?;
                    if let Some((pd, pt)) = proto_meta {
                        if pd != is_dict || pt != tok {
                            return None;
                        }
                    } else {
                        proto_meta = Some((is_dict, tok));
                    }
                    methods[mop as usize] = Some((slot, fid));
                }
                let (proto_is_dict, proto_token) = proto_meta?;
                if next_gpr + 1 > HOIST_GPRS.len() {
                    return None;
                }
                let g0 = HOIST_GPRS[next_gpr];
                next_gpr += 1;
                HoistKind::MapOps {
                    gpr_map: g0,
                    map_shape,
                    proto_id: proto_id.0,
                    proto_is_dict,
                    proto_token,
                    methods,
                }
            }
            Kind::Set(_) => {
                if my_methods.is_empty()
                    || prop_obj_regs.iter().any(|&(r, _, _)| r == reg_slot)
                    || elem_obj_regs.contains(&reg_slot)
                    || obj.props.dict.is_some()
                {
                    return None;
                }
                let set_shape = obj.props.shaped_token();
                let proto_id = obj.proto?;
                let mut methods = [None; 3];
                let mut proto_meta: Option<(bool, usize)> = None;
                for &ic in &my_methods {
                    let atom = proto.ics.get(ic as usize)?.name;
                    if obj.props.contains(crate::value::PropKey::Atom(atom)) {
                        return None;
                    }
                    let mname = rt.interner.get(atom).to_string();
                    let sop = SetOp::from_name(&mname)?;
                    let (is_dict, tok, slot, fid) = resolve_holder_method(rt, proto_id, atom, sop.native_ptr(fns))?;
                    if let Some((pd, pt)) = proto_meta {
                        if pd != is_dict || pt != tok {
                            return None;
                        }
                    } else {
                        proto_meta = Some((is_dict, tok));
                    }
                    methods[sop as usize] = Some((slot, fid));
                }
                let (proto_is_dict, proto_token) = proto_meta?;
                if next_gpr + 1 > HOIST_GPRS.len() {
                    return None;
                }
                let g0 = HOIST_GPRS[next_gpr];
                next_gpr += 1;
                HoistKind::SetOps {
                    gpr_set: g0,
                    set_shape,
                    proto_id: proto_id.0,
                    proto_is_dict,
                    proto_token,
                    methods,
                }
            }
            Kind::Ordinary => {
                if elem_obj_regs.contains(&reg_slot) {
                    return None;
                }
                // Check if this local object is `Math` (used with `Math.*` methods and no prop reads/writes).
                let is_math_methods = !my_methods.is_empty()
                    && prop_obj_regs.iter().all(|&(r, _, _)| r != reg_slot)
                    && my_methods.iter().all(|&ic| {
                        proto
                            .ics
                            .get(ic as usize)
                            .and_then(|e| MathOp::from_name(&rt.interner.get(e.name).to_string()))
                            .is_some()
                    });
                if is_math_methods {
                    let mut methods = [None; 8];
                    let mut meta: Option<(bool, usize)> = None;
                    for &ic in &my_methods {
                        let atom = proto.ics.get(ic as usize)?.name;
                        let mop = MathOp::from_name(&rt.interner.get(atom).to_string())?;
                        let (is_dict, tok, slot, fid) = resolve_holder_method(rt, obj_id, atom, mop.native_ptr(fns))?;
                        if let Some((md, mt)) = meta {
                            if md != is_dict || mt != tok {
                                return None;
                            }
                        } else {
                            meta = Some((is_dict, tok));
                        }
                        methods[mop as usize] = Some((slot, fid));
                    }
                    let (math_is_dict, math_token) = meta?;
                    HoistKind::MathObj {
                        is_global: false,
                        global_obj: 0,
                        global_lex_gen: 0,
                        global_dict_token: 0,
                        global_slot: 0,
                        math_id: obj_id.0,
                        math_is_dict,
                        math_token,
                        methods,
                    }
                } else {
                    let shape = obj.props.shaped_token();
                    if shape == 0 {
                        return None;
                    }
                    let mut has_own: Option<HasOwnGuard> = None;
                    if !my_methods.is_empty() {
                        let proto_id = obj.proto?;
                        for &ic in &my_methods {
                            let atom = proto.ics.get(ic as usize)?.name;
                            if inlined_methods.iter().any(|m| m.recv_hi == cand_idx && m.atom == atom) {
                                continue;
                            }
                            if rt.interner.get(atom).to_string() != "hasOwnProperty" {
                                return None;
                            }
                            if obj.props.contains(crate::value::PropKey::Atom(atom)) {
                                return None;
                            }
                            let (proto_is_dict, proto_token, slot, fn_id) =
                                resolve_holder_method(rt, proto_id, atom, fns.obj_has_own)?;
                            has_own = Some(HasOwnGuard {
                                proto_id: proto_id.0,
                                proto_is_dict,
                                proto_token,
                                slot,
                                fn_id,
                            });
                        }
                        // Verify every `hasOwnProperty(const_str)` key is a non-index string!
                        for &(hi, ci) in &has_own_cands {
                            if hi == cand_idx {
                                let Some(Value::String(s)) = proto.consts.get(ci as usize) else { return None };
                                if is_array_index_str(s.as_slice()) {
                                    return None;
                                }
                            }
                        }
                    }
                    let mut max_slot = 0u32;
                    let mut access_mask = 0u64;
                    let mut write_mask = 0u64;
                    let mut num_read_mask = 0u64;
                    for &(r, ic, is_w) in &prop_obj_regs {
                        if r != reg_slot {
                            continue;
                        }
                        let slot = resolve_ic_slot(proto, ic, shape, &obj.props, is_w)?;
                        if let Some(&prev) = resolved_ic_slots.get(&ic) {
                            if prev != slot {
                                return None;
                            }
                        } else {
                            resolved_ic_slots.insert(ic, slot);
                        }
                        max_slot = max_slot.max(slot);
                        access_mask |= 1u64 << slot;
                        if is_w {
                            write_mask |= 1u64 << slot;
                        }
                    }
                    for &(hi, slot) in &extra_shaped_reads {
                        if hi == cand_idx {
                            max_slot = max_slot.max(slot);
                            access_mask |= 1u64 << slot;
                            num_read_mask |= 1u64 << slot;
                        }
                    }
                    let gpr_vals = if access_mask != 0 {
                        if next_gpr + 1 > HOIST_GPRS.len() {
                            return None;
                        }
                        let g0 = HOIST_GPRS[next_gpr];
                        next_gpr += 1;
                        Some(g0)
                    } else {
                        None
                    };
                    let all_writable_data = obj.props.shape().is_some_and(|s| s.all_writable_data());
                    HoistKind::ShapedObj { shape, all_writable_data, max_slot, access_mask, write_mask, num_read_mask, gpr_vals, has_own }
                }
            }
            Kind::Closure(cl) => {
                if !upval_call_cands.contains(&cand_idx)
                    || !my_methods.is_empty()
                    || elem_obj_regs.contains(&reg_slot)
                    || prop_obj_regs.iter().any(|&(r, _, _)| r == reg_slot)
                    || cl.realm != cur_realm
                {
                    return None;
                }
                let (hops, env_slot, inc_mode) = match cl.proto.upval_fast? {
                    crate::bytecode::UpvalFast::IncReturn { hops, slot, inc } => (hops, slot, Some(inc)),
                    crate::bytecode::UpvalFast::Env { hops, slot, .. } => (hops, slot, None),
                    _ => return None,
                };
                let mut eid = cl.env;
                for _ in 0..hops {
                    eid = rt.heap.envs.get(eid.0 as usize)?.parent?;
                }
                let env = rt.heap.envs.get(eid.0 as usize)?;
                if env.free {
                    return None;
                }
                let inline_one = env.inline_one;
                if inline_one {
                    if env_slot != 0 || !matches!(env.inline, Some(Value::Number(_))) {
                        return None;
                    }
                } else if !matches!(env.slots.get(env_slot as usize), Some(Some(Value::Number(_)))) {
                    return None;
                }
                if next_gpr + 1 > HOIST_GPRS.len() {
                    return None;
                }
                let g0 = HOIST_GPRS[next_gpr];
                next_gpr += 1;
                HoistKind::UpvalClosure {
                    closure_id: obj_id.0,
                    target_env: eid.0,
                    env_slot: env_slot as u32,
                    inline_one,
                    inc_mode,
                    gpr_slot: g0,
                }
            }
            _ => return None,
        };
        hoisted.push(HoistedObj { reg_slot, kind });
    }

    // Hoist global `Math` if `Op::GetGlobal("Math")` was used in the loop!
    let mut global_math_hi: Option<usize> = None;
    if !global_math_ics.is_empty() {
        if global_math_methods.is_empty() {
            return None;
        }
        let math_atom = proto.ics.get(global_math_ics[0] as usize)?.name;
        if rt.global_lex.contains_key(&math_atom) {
            return None;
        }
        let gobj = rt.heap.get(rt.global);
        if gobj.has_host_hooks {
            return None;
        }
        let gdict = gobj.props.dict.as_ref()?;
        let global_slot = gdict
            .entries
            .iter()
            .position(|e| matches!(e, Some((crate::value::PropKey::Atom(a), _)) if *a == math_atom))? as u32;
        let Some((_, gprop)) = &gdict.entries[global_slot as usize] else { return None };
        let crate::heap::Slot::Data(Value::Object(math_id)) = gprop.slot else { return None };
        let mut methods = [None; 8];
        let mut meta: Option<(bool, usize)> = None;
        for &ic in &global_math_methods {
            let atom = proto.ics.get(ic as usize)?.name;
            let mop = MathOp::from_name(&rt.interner.get(atom).to_string())?;
            let (is_dict, tok, slot, fid) = resolve_holder_method(rt, math_id, atom, mop.native_ptr(fns))?;
            if let Some((md, mt)) = meta {
                if md != is_dict || mt != tok {
                    return None;
                }
            } else {
                meta = Some((is_dict, tok));
            }
            methods[mop as usize] = Some((slot, fid));
        }
        let (math_is_dict, math_token) = meta?;
        global_math_hi = Some(hoisted.len());
        hoisted.push(HoistedObj {
            reg_slot: u16::MAX,
            kind: HoistKind::MathObj {
                is_global: true,
                global_obj: rt.global.0,
                global_lex_gen: rt.global_lex_gen,
                global_dict_token: gdict.token,
                global_slot,
                math_id: math_id.0,
                math_is_dict,
                math_token,
                methods,
            },
        });
    }

    // Allocate callee-saved GPRs for `DynObjReg`s (`var p = ps[j]`).
    let mut dyn_obj_regs: Vec<DynObjReg> = Vec::new();
    let mut dyn_obj_deferred: Vec<bool> = Vec::new();
    for &(reg_slot, arr_hi) in &dyn_obj_reg_cands {
        if !matches!(hoisted.get(arr_hi).map(|h| h.kind), Some(HoistKind::DenseArrayOfObjs { .. })) {
            return None;
        }
        if next_gpr + 1 > HOIST_GPRS.len() {
            return None;
        }
        let gpr_vals = HOIST_GPRS[next_gpr];
        next_gpr += 1;
        let di = dyn_obj_regs.len();
        let has_checked_write = active
            .iter()
            .any(|&pc| matches!(proto.ops[pc], Op::SetRegChecked { slot, .. } if slot == reg_slot));
        dyn_obj_regs.push(DynObjReg { reg_slot, arr_hi, gpr_vals });
        dyn_obj_deferred.push(di < 4 && !has_checked_write);
    }

    // Check whether numeric register `r` is unconditionally initialized by `Int(imm) -> SetReg(r)`
    // (or numeric `Const -> SetReg(r)` when `allow_f64_const` is true) before any read or internal
    // jump/loop in the loop body, so `TAG_UNDEFINED` at loop entry can be safely tolerated.
    let is_def_before_use = |r: u16, allow_f64_const: bool| -> bool {
        for (idx, &pc) in active.iter().enumerate() {
            if idx > 0 && is_jump_target[idx] {
                break;
            }
            let op = proto.ops[pc];
            let reads_r = match op {
                Op::GetReg(s)
                | Op::GetRegChecked { slot: s, .. }
                | Op::IncReg { slot: s, .. }
                | Op::DecReg { slot: s, .. }
                | Op::CmpRI { a: s, .. }
                | Op::CmpRK { a: s, .. }
                | Op::CmpTR { b: s }
                | Op::ArithRI { a: s, .. }
                | Op::ArithRK { a: s, .. }
                | Op::ArithTR { b: s }
                | Op::GetRegProp { slot: s, .. }
                | Op::GetRegCheckedProp { slot: s, .. } => s == r,
                Op::CmpRR { a, b } | Op::ArithRR { a, b } => a == r || b == r,
                _ => false,
            };
            if reads_r {
                break;
            }
            if matches!(op, Op::SetReg(s) if s == r) && idx > 0 && !is_jump_target[idx] {
                let prev = proto.ops[active[idx - 1]];
                let ok_init = match prev {
                    Op::Int(imm) => allow_f64_const || (-(1 << 30)..=(1 << 30) - 1).contains(&(imm as i64)),
                    Op::Const(k) if allow_f64_const => matches!(proto.consts.get(k as usize), Some(Value::Number(_))),
                    _ => false,
                };
                if ok_init {
                    return true;
                }
            }
            let jmp_tgt = match op {
                Op::Jump(t) | Op::Loop(t) | Op::JumpIfFalse(t) | Op::JumpIfTrue(t) | Op::JumpIfNotCmp { target: t, .. } => Some(t as usize),
                Op::CmpRR { .. } | Op::CmpRI { .. } | Op::CmpRK { .. } => match proto.ops[pc + 3] {
                    Op::JumpIfNotCmp { target, .. } => Some(target as usize),
                    _ => None,
                },
                Op::CmpTR { .. } | Op::CmpTI { .. } | Op::CmpTK { .. } => match proto.ops[pc + 2] {
                    Op::JumpIfNotCmp { target, .. } => Some(target as usize),
                    _ => None,
                },
                _ => None,
            };
            if let Some(t) = jmp_tgt {
                if t >= header_pc && t <= back_pc {
                    break;
                }
            }
        }
        false
    };

    // Promote eligible integer counters & bitwise-i32 registers into free callee-saved GPRs!
    // Only enabled when internal branch merges have empty stacks so `VSlot` kinds never diverge across joins.
    let allow_int_slots = !has_nonempty_internal_merge;
    let mut int_regs: Vec<IntReg> = Vec::new();
    if allow_int_slots && next_gpr < HOIST_GPRS.len() {
        let mut counter_cands: Vec<(u16, bool)> = Vec::new();
        let mut bitwise_cands: Vec<u16> = Vec::new();
        for &r in &num_regs {
            let mut inc_dec = 0u32;
            let mut step_budget = 0u32;
            let mut const_resets = 0u32;
            let mut bw_writes = 0u32;
            let mut other_writes = 0u32;
            for (idx, &pc) in active.iter().enumerate() {
                let op = proto.ops[pc];
                match op {
                    Op::IncReg { slot, .. } | Op::DecReg { slot, .. } if slot == r => {
                        inc_dec += 1;
                        step_budget = step_budget.saturating_add(1);
                    }
                    Op::SetReg(s) | Op::SetRegChecked { slot: s, .. } if s == r => {
                        let prev_bw = idx > 0
                            && !is_jump_target[idx]
                            && is_i32_bitwise(proto.ops[active[idx - 1]]);
                        let prev_const_reset = matches!(op, Op::SetReg(_))
                            && idx > 0
                            && !is_jump_target[idx]
                            && matches!(
                                proto.ops[active[idx - 1]],
                                Op::Int(imm) if (-(1 << 30)..=(1 << 30) - 1).contains(&(imm as i64))
                            );
                        if prev_bw {
                            bw_writes += 1;
                        } else if prev_const_reset {
                            const_resets += 1;
                        } else {
                            other_writes += 1;
                        }
                    }
                    Op::ArithRR { .. } | Op::ArithRK { .. } => {
                        if matches!(proto.ops.get(pc + 4), Some(&Op::SetReg(d) | &Op::SetRegChecked { slot: d, .. }) if d == r) {
                            if is_i32_bitwise(proto.ops[pc + 3]) {
                                bw_writes += 1;
                            } else {
                                other_writes += 1;
                            }
                        }
                    }
                    Op::ArithRI { a, imm } => {
                        if matches!(proto.ops.get(pc + 4), Some(&Op::SetReg(d) | &Op::SetRegChecked { slot: d, .. }) if d == r) {
                            let aop = proto.ops[pc + 3];
                            if is_i32_bitwise(aop) {
                                bw_writes += 1;
                            } else if a == r
                                && matches!(aop, Op::Add | Op::Sub)
                                && imm.unsigned_abs() <= 64
                            {
                                inc_dec += 1;
                                step_budget = step_budget.saturating_add(imm.unsigned_abs());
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
            if other_writes == 0 && inc_dec > 0 && step_budget <= 64 && bw_writes == 0 && no_backward_nonloop_jumps {
                let def_before_use = const_resets > 0 && is_def_before_use(r, false);
                counter_cands.push((r, def_before_use));
            } else if other_writes == 0 && const_resets == 0 && inc_dec == 0 && bw_writes > 0 {
                bitwise_cands.push(r);
            }
        }
        // Prioritize inner-loop counters (`maybe_undef == true`, reset inside outer loop) over outer-loop
        // counters when `HOIST_GPRS` is tight so the hottest loop counter stays in a GPR.
        counter_cands.sort_by_key(|&(_, mu)| !mu);
        for (r, maybe_undef) in counter_cands {
            if next_gpr >= HOIST_GPRS.len() {
                break;
            }
            int_regs.push(IntReg { reg_slot: r, gpr: HOIST_GPRS[next_gpr], kind: IntRegKind::Counter, maybe_undef });
            next_gpr += 1;
        }
        for r in bitwise_cands {
            if next_gpr >= HOIST_GPRS.len() {
                break;
            }
            int_regs.push(IntReg { reg_slot: r, gpr: HOIST_GPRS[next_gpr], kind: IntRegKind::BitwiseI32, maybe_undef: false });
            next_gpr += 1;
        }
    }

    // Inline x64 `s += short_prefix + u32` fast path when there is a single `str_append` register.
    let inline_str_append: Option<u16> = if str_append_regs.len() == 1 { Some(str_append_regs[0]) } else { None };
    // Pin `(cur.ptr, cur.len, cur.cap_limit)` (and `DEC2_U16_PACKED` base) in spare callee-saved GPRs!
    let str_cur_gprs: Option<(Reg, Reg, Reg)> = if inline_str_append.is_some() && next_gpr + 3 <= HOIST_GPRS.len() {
        let g = (HOIST_GPRS[next_gpr], HOIST_GPRS[next_gpr + 1], HOIST_GPRS[next_gpr + 2]);
        next_gpr += 3;
        Some(g)
    } else {
        None
    };
    let str_tbl_gpr: Option<Reg> = if str_cur_gprs.is_some() && next_gpr < HOIST_GPRS.len() {
        let g = HOIST_GPRS[next_gpr];
        next_gpr += 1;
        Some(g)
    } else {
        None
    };

    // Side-effect-free loops (no JS/helper calls, no allocations, no GC) can:
    // 1. Pre-verify `DenseArrayOfObjs` elements into a flat `(vals_ptr, obj_id)` table at entry;
    // 2. Pin `tick` in `Reg::Rsi` on SysV without consuming a `HOIST_GPRS` slot (when `Op::Mod` is absent).
    let loop_has_no_calls = str_append_regs.is_empty()
        && global_fns.is_empty()
        && inlined_methods.is_empty()
        && hoisted.iter().all(|h| {
            !matches!(
                h.kind,
                HoistKind::DenseArrayPush { .. }
                    | HoistKind::MapOps { .. }
                    | HoistKind::SetOps { .. }
                    | HoistKind::UpvalClosure { .. }
            )
        });

    // Allocate a dedicated register for `tick` if available (eliminates memory RMW on every iteration!).
    // On Windows, `Rsi` is already callee-saved in `OPT_SAVED_GPRS` and unused elsewhere.
    // On SysV, `Rsi` is also unused in the loop body and preserved across `ToInt32`/`ToUint32`/`MathUnary`
    // cold stubs and reloaded after `Safepoint`, so call-free loops without `Op::Mod` can safely pin `tick` in `Rsi`.
    #[cfg(windows)]
    let tick_reg: Option<Reg> = Some(Reg::Rsi);
    #[cfg(not(windows))]
    let tick_reg: Option<Reg> = {
        let has_mod = active.iter().any(|&p| {
            matches!(proto.ops[p], Op::Mod)
                || (matches!(proto.ops[p], Op::ArithRR { .. } | Op::ArithRI { .. } | Op::ArithRK { .. })
                    && matches!(proto.ops.get(p + 3), Some(Op::Mod)))
                || (matches!(proto.ops[p], Op::ArithTR { .. } | Op::ArithTI { .. } | Op::ArithTK { .. })
                    && matches!(proto.ops.get(p + 2), Some(Op::Mod)))
        });
        if loop_has_no_calls && !has_mod {
            Some(Reg::Rsi)
        } else if let Some(&g) = HOIST_GPRS.get(next_gpr) {
            next_gpr += 1;
            Some(g)
        } else {
            None
        }
    };

    // If a push-only unaliased `DenseArrayPush` loop has 2-3 spare callee-saved GPRs, keep
    // `(elems.ptr, elems.len, elems.cap)` in registers to eliminate the per-push memory store-to-load chain.
    if hoisted.len() == 1 && next_gpr + 2 <= HOIST_GPRS.len() {
        if let HoistKind::DenseArrayPush { pop: None, push: Some(_), cached, .. } = &mut hoisted[0].kind {
            let cap_reg = if next_gpr + 3 <= HOIST_GPRS.len() { Some(HOIST_GPRS[next_gpr + 2]) } else { None };
            *cached = Some((HOIST_GPRS[next_gpr], HOIST_GPRS[next_gpr + 1], cap_reg));
        }
    }

    // For side-effect-free loops with `DenseArrayOfObjs`, pre-verify all `0..len` elements at
    // loop entry (for at most one array per loop, sharing the thread-local `DENSE_OBJ_CACHE`)
    // so the inner loop loads `vals_ptr` directly in 1 instruction without `imul`, pointer chasing,
    // or per-iteration `obj_id` stack stores (recovering `obj_id` only on cold exit/deopt).
    if loop_has_no_calls {
        let mut verified_dense_obj_used = false;
        for (hi, h) in hoisted.iter_mut().enumerate() {
            if verified_dense_obj_used {
                break;
            }
            if !dyn_obj_regs.iter().enumerate().all(|(di, dr)| dr.arr_hi != hi || dyn_obj_deferred[di]) {
                continue;
            }
            if let HoistKind::DenseArrayOfObjs { all_writable_data: true, verified_num_mask, .. } = &mut h.kind {
                let mut mask = 0u64;
                let mut ok = true;
                for &(arr_hi, ic, _) in &dyn_prop_ics {
                    if arr_hi != hi {
                        continue;
                    }
                    if let Some(&slot) = resolved_ic_slots.get(&ic) {
                        if slot < 64 {
                            mask |= 1u64 << slot;
                        } else {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok && mask != 0 {
                    *verified_num_mask = mask;
                    verified_dense_obj_used = true;
                }
            }
        }
    }

    // Build mapping: remaining numeric frame registers -> XMM registers (`xmm6..xmm15`).
    let num_map: Vec<(u16, Xmm)> = num_regs
        .iter()
        .copied()
        .filter(|r| !int_regs.iter().any(|ir| ir.reg_slot == *r))
        .enumerate()
        .map(|(i, r)| (r, NUM_REG_POOL[i]))
        .collect();
    let num_maybe_undef: Vec<bool> = num_map.iter().map(|&(r, _)| is_def_before_use(r, true)).collect();
    let mut next_xmm = num_map.len();

    // Allocate callee-saved XMM registers for hoisted numeric globals (`GlobalNum`).
    if next_xmm + global_num_cands.len() > NUM_REG_POOL.len() {
        return None;
    }
    let mut global_nums: Vec<GlobalNum> = Vec::with_capacity(global_num_cands.len());
    for &(atom, slot, is_written) in &global_num_cands {
        global_nums.push(GlobalNum { atom, slot, is_written, xmm: NUM_REG_POOL[next_xmm] });
        next_xmm += 1;
    }

    // Scalar-promote accessed slots of a single non-aliased `ShapedObj` into free callee-saved XMMs!
    let mut promoted_props: Vec<PromotedProp> = Vec::new();
    let shaped_count = hoisted.iter().filter(|h| matches!(h.kind, HoistKind::ShapedObj { gpr_vals: Some(_), .. })).count();
    if shaped_count == 1 {
        if let Some((hi, h)) = hoisted.iter().enumerate().find(|(_, h)| matches!(h.kind, HoistKind::ShapedObj { gpr_vals: Some(_), .. })) {
            if let HoistKind::ShapedObj { access_mask, write_mask, gpr_vals: Some(gpr_vals), .. } = h.kind {
                for s in 0..64u32 {
                    if (access_mask & (1u64 << s)) != 0 && next_xmm < NUM_REG_POOL.len() {
                        promoted_props.push(PromotedProp {
                            hoist_idx: hi,
                            slot: s,
                            gpr_vals,
                            xmm: NUM_REG_POOL[next_xmm],
                            is_written: (write_mask & (1u64 << s)) != 0,
                        });
                        next_xmm += 1;
                    }
                }
            }
        }
    }

    // ---- Code Generation ----
    let layout = heap_layout();
    let extra = extra_layout();
    let mut a = Asm::new();

    // Hoist loop-invariant non-i32 `f64` constants into remaining free callee-saved XMMs!
    let mut hoisted_consts: Vec<HoistedConst> = Vec::new();
    for &pc in &active {
        let k_opt = match proto.ops[pc] {
            Op::Const(k) | Op::ArithRK { k, .. } | Op::ArithTK { k } => Some(k),
            _ => None,
        };
        if let Some(k) = k_opt {
            if let Some(&Value::Number(v)) = proto.consts.get(k as usize) {
                if exact_i32_from_f64(v).is_none() && next_xmm < NUM_REG_POOL.len() {
                    let bits = v.to_bits();
                    if !hoisted_consts.iter().any(|c| c.bits == bits) {
                        let label = a.const_f64(v);
                        hoisted_consts.push(HoistedConst { bits, xmm: NUM_REG_POOL[next_xmm], label });
                        next_xmm += 1;
                    }
                }
            }
        }
    }

    // Detect provably in-bounds `(counter_gpr, hoist_idx)` pairs for Bounds-Check Elimination (BCE)!
    // Conditions:
    // 1. `counter` is a `Counter` IntReg with NO `DecReg` anywhere in the loop.
    // 2. The header starts directly with `counter < hoisted[hi].length` exiting outside the loop.
    // 3. Every `IncReg(counter)` occurs strictly AFTER all `GetElem`/`SetElem` in `active`.
    let mut bce_pairs: Vec<(u16, Reg, usize)> = Vec::new(); // (reg_slot, gpr_i, hoist_idx)
    if allow_int_slots && no_backward_internal_jumps {
        let last_elem_idx = active
            .iter()
            .rposition(|&p| matches!(proto.ops[p], Op::GetElem | Op::SetElem | Op::SetElemPop));
        if let Some(last_elem) = last_elem_idx {
            for ir in &int_regs {
                if ir.kind != IntRegKind::Counter || ir.maybe_undef {
                    continue;
                }
                let has_non_inc_write = active.iter().any(|&p| {
                    matches!(
                        proto.ops[p],
                        Op::DecReg { slot, .. } | Op::SetReg(slot) | Op::SetRegChecked { slot, .. }
                            if slot == ir.reg_slot
                    ) || (matches!(proto.ops[p], Op::ArithRI { .. })
                        && matches!(proto.ops.get(p + 4), Some(&Op::SetReg(d) | &Op::SetRegChecked { slot: d, .. }) if d == ir.reg_slot))
                });
                if has_non_inc_write {
                    continue;
                }
                let inc_after_all_elems = active
                    .iter()
                    .enumerate()
                    .filter(|&(_, &p)| matches!(proto.ops[p], Op::IncReg { slot, .. } if slot == ir.reg_slot))
                    .all(|(i, _)| i > last_elem);
                if !inc_after_all_elems {
                    continue;
                }
                // Check header pattern:
                // Pattern A: `active[0] = GetReg(i)` (or Checked), `active[1] = GetRegProp(a.length)`, `active[2] = JumpIfNotCmp { cmp: 0 (<), target outside }`
                // Pattern A2: `active[0] = GetReg(i)`, `active[1] = GetReg(a)`, `active[2] = GetProp(length)`, `active[3] = JumpIfNotCmp { cmp: 0 (<), target outside }`
                // Pattern B: `active[0] = GetRegProp(a.length)`, `active[1] = CmpTR { b: i } + JumpIfNotCmp { cmp: 1 (>), target outside }`
                let mut matched_hi: Option<usize> = None;
                let prop_len_hi = |op: Op| -> Option<usize> {
                    match op {
                        Op::GetRegProp { slot, name: ic } => {
                            hoist_idx_in(&hoisted, slot).filter(|&hi| hoisted_length_gpr(proto, &hoisted[hi], ic).is_some())
                        }
                        Op::GetRegCheckedProp { slot, aux } => {
                            let ic = proto.aux[aux as usize + 1];
                            hoist_idx_in(&hoisted, slot).filter(|&hi| hoisted_length_gpr(proto, &hoisted[hi], ic).is_some())
                        }
                        _ => None,
                    }
                };
                if active.len() >= 3 {
                    let p0 = active[0];
                    let p1 = active[1];
                    let p2 = active[2];
                    let is_get_i = matches!(proto.ops[p0], Op::GetReg(s) | Op::GetRegChecked { slot: s, .. } if s == ir.reg_slot);
                    if is_get_i {
                        if let Some(hi) = prop_len_hi(proto.ops[p1]) {
                            if let Op::JumpIfNotCmp { cmp: 0, target } = proto.ops[p2] {
                                let t = target as usize;
                                if t < header_pc || t > back_pc {
                                    matched_hi = Some(hi);
                                }
                            }
                        } else if active.len() >= 4 {
                            let p3 = active[3];
                            if let Op::GetReg(a_slot) | Op::GetRegChecked { slot: a_slot, .. } = proto.ops[p1] {
                                if let Op::GetProp(ic) = proto.ops[p2] {
                                    if let Some(hi) = hoist_idx_in(&hoisted, a_slot)
                                        .filter(|&hi| hoisted_length_gpr(proto, &hoisted[hi], ic).is_some())
                                    {
                                        if let Op::JumpIfNotCmp { cmp: 0, target } = proto.ops[p3] {
                                            let t = target as usize;
                                            if t < header_pc || t > back_pc {
                                                matched_hi = Some(hi);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                if matched_hi.is_none() && active.len() >= 2 {
                    let p0 = active[0];
                    let p1 = active[1];
                    if let Some(hi) = prop_len_hi(proto.ops[p0]) {
                        if matches!(proto.ops[p1], Op::CmpTR { b } if b == ir.reg_slot) {
                            if let Some(&Op::JumpIfNotCmp { cmp: 1, target }) = proto.ops.get(p1 + 2) {
                                let t = target as usize;
                                if t < header_pc || t > back_pc {
                                    matched_hi = Some(hi);
                                }
                            }
                        }
                    }
                }
                if let Some(hi) = matched_hi {
                    bce_pairs.push((ir.reg_slot, ir.gpr, hi));
                }
            }
        }
    }

    // Inner-loop constant-bound BCE for nested loops (`for (var j = 0; j < C; j++) { ... arr[j] ... }`):
    // proves `0 <= j < C <= arr.len` by emitting a single `cmp gpr_len, C; jb pre_miss` in the pre-header.
    let mut bce_const_guards: Vec<(usize, i32)> = Vec::new(); // (hoist_idx, min_len)
    let mut bce_const_slots: Vec<u16> = Vec::new();
    if allow_int_slots && no_backward_nonloop_jumps {
        let mut inner_loops = active.iter().enumerate().filter_map(|(idx, &p)| {
            if p != back_pc {
                if let Op::Loop(t) = proto.ops[p] {
                    return Some((idx, t as usize));
                }
            }
            None
        });
        if let (Some((ib_idx, ih_pc)), None) = (inner_loops.next(), inner_loops.next()) {
            if let Ok(ih_idx) = active.binary_search(&ih_pc) {
                if ih_idx >= 2
                    && ih_idx < ib_idx
                    && !is_jump_target[ih_idx - 1]
                    && (ih_idx + 1..=ib_idx).all(|k| !is_jump_target[k])
                {
                    if let Op::CmpRI { a: slot, imm: limit } = proto.ops[ih_pc] {
                        if limit > 0
                            && matches!(
                                proto.ops.get(ih_pc + 3),
                                Some(&Op::JumpIfNotCmp { cmp: 0, target }) if (target as usize) > active[ib_idx]
                            )
                            && matches!(proto.ops[active[ih_idx - 2]], Op::Int(0))
                            && matches!(proto.ops[active[ih_idx - 1]], Op::SetReg(s) if s == slot)
                        {
                            if let Some(ir) = int_regs
                                .iter()
                                .find(|ir| ir.reg_slot == slot && ir.kind == IntRegKind::Counter)
                            {
                                let mut first_inc: Option<usize> = None;
                                let mut writes_ok = true;
                                for (idx, &p) in active.iter().enumerate() {
                                    match proto.ops[p] {
                                        Op::IncReg { slot: s, .. } if s == slot => {
                                            if idx > ih_idx && idx < ib_idx {
                                                first_inc = Some(first_inc.map_or(idx, |m| m.min(idx)));
                                            } else {
                                                writes_ok = false;
                                                break;
                                            }
                                        }
                                        Op::SetReg(s) if s == slot && idx == ih_idx - 1 => {}
                                        Op::DecReg { slot: s, .. }
                                        | Op::SetReg(s)
                                        | Op::SetRegChecked { slot: s, .. }
                                            if s == slot =>
                                        {
                                            writes_ok = false;
                                            break;
                                        }
                                        Op::ArithRI { .. }
                                            if matches!(
                                                proto.ops.get(p + 4),
                                                Some(&Op::SetReg(d) | &Op::SetRegChecked { slot: d, .. }) if d == slot
                                            ) =>
                                        {
                                            writes_ok = false;
                                            break;
                                        }
                                        _ => {}
                                    }
                                }
                                if let Some(inc_idx) = first_inc.filter(|_| writes_ok) {
                                    let all_elems_in_inner = active.iter().enumerate().all(|(idx, &p)| {
                                        !matches!(proto.ops[p], Op::GetElem | Op::SetElem | Op::SetElemPop)
                                            || (idx > ih_idx && idx < inc_idx)
                                    });
                                    if all_elems_in_inner {
                                        for (hi, h) in hoisted.iter().enumerate() {
                                            if matches!(
                                                h.kind,
                                                HoistKind::DenseArray { .. }
                                                    | HoistKind::DenseArrayOfObjs { .. }
                                                    | HoistKind::Float64Array { .. }
                                                    | HoistKind::Int32Array { .. }
                                            ) && !bce_pairs.iter().any(|&(s, _, h_i)| s == slot && h_i == hi)
                                            {
                                                bce_pairs.push((slot, ir.gpr, hi));
                                                bce_const_guards.push((hi, limit));
                                                if !bce_const_slots.contains(&slot) {
                                                    bce_const_slots.push(slot);
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Create labels for every active pc + exit targets.
    let mut pc_labels: Vec<(usize, Label)> = active.iter().map(|&p| (p, a.label())).collect();
    let label_of = |pc_labels: &[(usize, Label)], p: usize| -> Option<Label> {
        pc_labels.binary_search_by_key(&p, |&(k, _)| k).ok().map(|i| pc_labels[i].1)
    };

    let epilogue = a.label();
    let pre_miss = a.label();
    let mut cold: Vec<OptCold> = Vec::new();
    let c_one = a.const_f64(1.0);
    let c_nan = a.const_f64(f64::NAN);
    let c_tag_num = a.const_u64(TAG_NUMBER as u64);
    let c_undef_f64 = a.const_u64(UNDEF_F64_SENTINEL);
    let c_neg_mask = a.const_u128(0x8000_0000_0000_0000, 0);
    let c_abs_mask = a.const_u128(0x7FFF_FFFF_FFFF_FFFF, 0);

    let has_dense_push = hoisted.iter().any(|h| matches!(h.kind, HoistKind::DenseArrayPush { push: Some(_), .. }));
    let tag_num_xmm = if has_dense_push && next_xmm < NUM_REG_POOL.len() {
        let x = NUM_REG_POOL[next_xmm];
        hoisted_consts.push(HoistedConst { bits: TAG_NUMBER as u64, xmm: x, label: c_tag_num });
        Some(x)
    } else {
        None
    };

    // 1. Prologue: save callee-saved GPRs + xmm6..xmm15.
    for &r in OPT_SAVED_GPRS {
        a.push(r);
    }
    a.sub_r_imm32(Reg::Rsp, OPT_FRAME_BYTES);
    for (i, &x) in NUM_REG_POOL.iter().enumerate() {
        a.movdqu_mx(Mem::Base(Reg::Rsp, XMM_SAVE_OFF + (i as i32) * 16), x);
    }
    a.mov_rr(R_CTX, C_ARG_REGS[0]);
    if has_set_ret {
        a.mov_m32_imm32(Mem::Base(Reg::Rsp, SET_RET_FLAG_OFF), 0);
    }

    // Ensure `val_stack` has enough capacity for worst-case deopt BEFORE entering loop!
    // (If not enough capacity, just miss pre-header so Tier-1 grows it once.)
    let min_val_headroom = max_vstack_depth.max(VSTACK_XMMS.len() + 2) as i32;
    a.mov_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_VAL_LEN));
    a.add_r_imm32(Reg::Rax, min_val_headroom);
    a.cmp_r_m64(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_VAL_CAP));
    a.jcc(Cond::A, pre_miss);

    // 2. Pre-header guards & hoisting:
    // Guard any mutable string-append registers (`s += prefix + u32`) as `TAG_STRING`.
    if let Some(s) = inline_str_append {
        a.mov_rr(C_ARG_REGS[0], R_CTX);
        a.mov_r_imm64(C_ARG_REGS[1], s as u64);
        a.lea(C_ARG_REGS[2], Mem::Base(Reg::Rsp, STR_CUR_PTR_OFF));
        a.mov_r_imm64(Reg::Rax, jit_str_append_begin as *const () as usize as u64);
        a.call_r(Reg::Rax);
        a.test32_rr(Reg::Rax, Reg::Rax);
        a.jcc(Cond::E, pre_miss);
        if let Some((gpr_ptr, gpr_len, gpr_cap)) = str_cur_gprs {
            a.mov_rm(gpr_ptr, Mem::Base(Reg::Rsp, STR_CUR_PTR_OFF));
            a.mov_rm(gpr_len, Mem::Base(Reg::Rsp, STR_CUR_LEN_OFF));
            a.mov_rm(gpr_cap, Mem::Base(Reg::Rsp, STR_CUR_CAP_OFF));
        }
        if let Some(gpr_tbl) = str_tbl_gpr {
            a.mov_r_imm64(gpr_tbl, DEC2_U16_PACKED.as_ptr() as usize as u64);
        }
    } else if !str_append_regs.is_empty() {
        a.mov_rm(Reg::Rcx, Mem::Base(R_CTX, CTX_OFF_REGS_PTR));
        for &s in &str_append_regs {
            let roff = (s as i32) * VALUE_SIZE;
            a.cmp_m8_imm8(Mem::Base(Reg::Rcx, roff + VAL_OFF_TAG), TAG_STRING);
            a.jcc(Cond::Ne, pre_miss);
        }
    }
    // Cache thread-local `STR_POOL` pointer once in pre-header (before unboxing `num_map`) if this loop has `DenseArrayPush`.
    if has_dense_push {
        a.mov_r_imm64(Reg::Rax, jit_str_pool_ptr as *const () as usize as u64);
        a.call_r(Reg::Rax);
        a.mov_mr(Mem::Base(Reg::Rsp, STR_POOL_PTR_OFF), Reg::Rax);
    }
    // Run hoisted object/string guards FIRST (before unboxing `num_map` into `xmm6..xmm15`) so
    // `HoistKind::AsciiStr`'s pre-header `jit_str_units_ptr` call never clobbers `xmm6..xmm15` on SysV!
    for (hi, h) in hoisted.iter().enumerate() {
        // Special cases that do NOT load an `Object` from `regs[h.reg_slot]`:
        match h.kind {
            HoistKind::AsciiStr { gpr_units, gpr_len, proto_id, proto_is_dict, proto_token, cca_slot, cca_id } => {
                let roff = (h.reg_slot as i32) * VALUE_SIZE;
                a.mov_rm(Reg::Rcx, Mem::Base(R_CTX, CTX_OFF_REGS_PTR));
                a.cmp_m8_imm8(Mem::Base(Reg::Rcx, roff + VAL_OFF_TAG), TAG_STRING);
                a.jcc(Cond::Ne, pre_miss);
                a.mov_rm(Reg::R11, Mem::Base(R_CTX, CTX_OFF_OBJS_PTR));
                emit_guard_holder_methods(&mut a, layout, proto_id, proto_is_dict, proto_token, &[(cca_slot, cca_id)], pre_miss);
                // Flatten `JsStr` once in the pre-header and extract `(units_ptr, len)`.
                a.mov_rm(C_ARG_REGS[0], Mem::Base(R_CTX, CTX_OFF_REGS_PTR));
                if roff != 0 {
                    a.add_r_imm32(C_ARG_REGS[0], roff);
                }
                a.lea(C_ARG_REGS[1], Mem::Base(Reg::Rsp, CALL_OUT_OFF));
                a.mov_r_imm64(Reg::Rax, jit_str_units_ptr as *const () as usize as u64);
                a.call_r(Reg::Rax);
                a.test32_rr(Reg::Rax, Reg::Rax);
                a.jcc(Cond::E, pre_miss);
                a.mov_rm(gpr_units, Mem::Base(Reg::Rsp, CALL_OUT_OFF));
                a.mov_rm(gpr_len, Mem::Base(Reg::Rsp, CALL_OUT_OFF + 8));
                continue;
            }
            HoistKind::MathObj {
                is_global: true,
                global_obj,
                global_lex_gen,
                global_dict_token,
                global_slot,
                math_id,
                math_is_dict,
                math_token,
                methods,
            } => {
                a.cmp_m32_imm32(Mem::Base(R_CTX, CTX_OFF_GLOBAL_LEX_GEN), global_lex_gen);
                a.jcc(Cond::Ne, pre_miss);
                a.cmp_m32_imm32(Mem::Base(R_CTX, CTX_OFF_GLOBAL_OBJ), global_obj);
                a.jcc(Cond::Ne, pre_miss);
                a.mov_rm(Reg::R11, Mem::Base(R_CTX, CTX_OFF_OBJS_PTR));
                emit_guard_holder_methods(
                    &mut a,
                    layout,
                    global_obj,
                    true,
                    global_dict_token,
                    &[(global_slot, math_id)],
                    pre_miss,
                );
                let mut mslots: Vec<(u32, u32)> = Vec::new();
                for m in methods.iter().flatten() {
                    mslots.push(*m);
                }
                emit_guard_holder_methods(&mut a, layout, math_id, math_is_dict, math_token, &mslots, pre_miss);
                continue;
            }
            _ => {}
        }

        let roff = (h.reg_slot as i32) * VALUE_SIZE;
        a.mov_rm(Reg::Rcx, Mem::Base(R_CTX, CTX_OFF_REGS_PTR));
        a.cmp_m8_imm8(Mem::Base(Reg::Rcx, roff + VAL_OFF_TAG), TAG_OBJECT);
        a.jcc(Cond::Ne, pre_miss);
        a.mov32_rm(Reg::Rax, Mem::Base(Reg::Rcx, roff + VAL_OFF_OBJ));
        a.cmp_r_m64(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_OBJS_LEN));
        a.jcc(Cond::Ae, pre_miss);
        a.imul_r_imm32(Reg::Rdx, Reg::Rax, layout.obj_size);
        a.mov_rm(Reg::R11, Mem::Base(R_CTX, CTX_OFF_OBJS_PTR));
        a.add_rr(Reg::Rdx, Reg::R11);
        // Must have no host hooks and not be Proxy.
        a.cmp_m8_imm8(Mem::Base(Reg::Rdx, layout.obj_has_host_hooks), 0);
        a.jcc(Cond::Ne, pre_miss);

        match h.kind {
            HoistKind::ShapedObj { shape, all_writable_data, max_slot, access_mask, write_mask, num_read_mask, gpr_vals, has_own } => {
                a.cmp_m8_imm8(Mem::Base(Reg::Rdx, layout.obj_kind + layout.kind_tag_off), layout.kind_tag_ordinary);
                a.jcc(Cond::Ne, pre_miss);
                // Dictionary maps have `shape == None` (0), and shaped maps satisfy
                // `vals.len() == shape.len() > max_slot`, so a single `pmap_shape == expected_rc`
                // check proves shaped mode, exact shape, and `vals_len >= max_slot + 1`.
                let expected_rc = (shape as u64).wrapping_sub(layout.rc_data_off as i64 as u64);
                a.mov_r_imm64(Reg::R10, expected_rc);
                a.cmp_m64_r(Mem::Base(Reg::Rdx, layout.obj_props + layout.pmap_shape), Reg::R10);
                a.jcc(Cond::Ne, pre_miss);
                if let Some(gpr_vals) = gpr_vals {
                    let _ = max_slot;
                    a.mov_rm(gpr_vals, Mem::Base(Reg::Rdx, layout.obj_props + layout.pmap_vals_ptr));
                    for s in 0..64u32 {
                        if (access_mask & (1u64 << s)) != 0 {
                            let poff = (s as i32) * layout.prop_size;
                            if !all_writable_data {
                                a.cmp_m8_imm8(Mem::Base(gpr_vals, poff + layout.prop_slot + layout.slot_tag_off), layout.slot_tag_data);
                                a.jcc(Cond::Ne, pre_miss);
                                if (write_mask & (1u64 << s)) != 0 {
                                    a.test_m8_imm8(Mem::Base(gpr_vals, poff + layout.prop_flags), W);
                                    a.jcc(Cond::E, pre_miss);
                                }
                            }
                            if ((write_mask | num_read_mask) & (1u64 << s)) != 0 {
                                a.cmp_m8_imm8(
                                    Mem::Base(gpr_vals, poff + layout.prop_slot + layout.slot_data_val_off + VAL_OFF_TAG),
                                    TAG_NUMBER,
                                );
                                a.jcc(Cond::Ne, pre_miss);
                            }
                        }
                    }
                }
                if let Some(ho) = has_own {
                    a.cmp_m8_imm8(Mem::Base(Reg::Rdx, layout.obj_proto + layout.opt_obj_tag_off), layout.opt_obj_tag_some);
                    a.jcc(Cond::Ne, pre_miss);
                    a.cmp_m32_imm32(Mem::Base(Reg::Rdx, layout.obj_proto + layout.opt_obj_val_off), ho.proto_id);
                    a.jcc(Cond::Ne, pre_miss);
                    emit_guard_holder_methods(
                        &mut a,
                        layout,
                        ho.proto_id,
                        ho.proto_is_dict,
                        ho.proto_token,
                        &[(ho.slot, ho.fn_id)],
                        pre_miss,
                    );
                }
                if let Some(pg) = shaped_proto_guards.iter().find(|g| g.hoist_idx == hi) {
                    a.cmp_m8_imm8(Mem::Base(Reg::Rdx, layout.obj_proto + layout.opt_obj_tag_off), layout.opt_obj_tag_some);
                    a.jcc(Cond::Ne, pre_miss);
                    a.cmp_m32_imm32(Mem::Base(Reg::Rdx, layout.obj_proto + layout.opt_obj_val_off), pg.proto_id);
                    a.jcc(Cond::Ne, pre_miss);
                    emit_guard_holder_methods(
                        &mut a,
                        layout,
                        pg.proto_id,
                        pg.proto_is_dict,
                        pg.proto_token,
                        &pg.slots,
                        pre_miss,
                    );
                }
            }
            HoistKind::UpvalClosure { closure_id, target_env, env_slot, inline_one, gpr_slot, .. } => {
                a.cmp32_r_imm32(Reg::Rax, closure_id as i32);
                a.jcc(Cond::Ne, pre_miss);
                a.mov_r_imm64(Reg::R9, target_env as u64);
                a.cmp_r_m64(Reg::R9, Mem::Base(R_CTX, CTX_OFF_ENVS_LEN));
                a.jcc(Cond::Ae, pre_miss);
                a.imul_r_imm32(Reg::R9, Reg::R9, layout.env_size);
                a.mov_rm(Reg::R10, Mem::Base(R_CTX, CTX_OFF_ENVS_PTR));
                a.add_rr(Reg::R9, Reg::R10);
                if inline_one {
                    a.cmp_m8_imm8(Mem::Base(Reg::R9, layout.env_inline_one), 0);
                    a.jcc(Cond::E, pre_miss);
                    a.lea(gpr_slot, Mem::Base(Reg::R9, layout.env_inline));
                } else {
                    a.cmp_m8_imm8(Mem::Base(Reg::R9, layout.env_inline_one), 0);
                    a.jcc(Cond::Ne, pre_miss);
                    a.mov_r_imm64(Reg::R10, (env_slot as u64) + 1);
                    a.cmp_r_m64(Reg::R10, Mem::Base(Reg::R9, layout.env_slots + layout.vec_len));
                    a.jcc(Cond::A, pre_miss);
                    a.mov_rm(gpr_slot, Mem::Base(Reg::R9, layout.env_slots + layout.vec_ptr));
                    if env_slot != 0 {
                        a.add_r_imm32(gpr_slot, (env_slot as i32) * VALUE_SIZE);
                    }
                }
                a.cmp_m8_imm8(Mem::Base(gpr_slot, VAL_OFF_TAG), TAG_NUMBER);
                a.jcc(Cond::Ne, pre_miss);
            }
            HoistKind::MathObj { is_global: false, math_id, math_is_dict, math_token, methods, .. } => {
                a.cmp32_r_imm32(Reg::Rax, math_id as i32);
                a.jcc(Cond::Ne, pre_miss);
                let mut mslots: Vec<(u32, u32)> = Vec::new();
                for m in methods.iter().flatten() {
                    mslots.push(*m);
                }
                emit_guard_holder_methods(&mut a, layout, math_id, math_is_dict, math_token, &mslots, pre_miss);
            }
            HoistKind::Float64Array { gpr_data, gpr_len } | HoistKind::Int32Array { gpr_data, gpr_len } => {
                let (want_kind, elem_shift) = match h.kind {
                    HoistKind::Float64Array { .. } => (layout.ta_kind_f64, 3u8),
                    HoistKind::Int32Array { .. } => (layout.ta_kind_i32, 2u8),
                    _ => unreachable!(),
                };
                a.cmp_m8_imm8(Mem::Base(Reg::Rdx, layout.obj_kind + layout.kind_tag_off), layout.kind_tag_typed_array);
                a.jcc(Cond::Ne, pre_miss);
                if ta_len_guard.contains(&h.reg_slot) {
                    super::baseline::emit_ta_length_guard(&mut a, layout, Reg::Rdx, Reg::R9, Reg::R10, pre_miss);
                }
                a.mov_rm(Reg::R9, Mem::Base(Reg::Rdx, layout.obj_kind + layout.kind_ta_box_off));
                a.cmp_m8_imm8(Mem::Base(Reg::R9, layout.ta_tracking), 0);
                a.jcc(Cond::Ne, pre_miss);
                a.cmp_m8_imm8(Mem::Base(Reg::R9, layout.ta_kind), want_kind);
                a.jcc(Cond::Ne, pre_miss);
                a.mov32_rm(Reg::R10, Mem::Base(Reg::R9, layout.ta_buffer));
                a.cmp_r_m64(Reg::R10, Mem::Base(R_CTX, CTX_OFF_OBJS_LEN));
                a.jcc(Cond::Ae, pre_miss);
                a.imul_r_imm32(Reg::R10, Reg::R10, layout.obj_size);
                a.add_rr(Reg::R10, Reg::R11);
                a.cmp_m8_imm8(Mem::Base(Reg::R10, layout.obj_kind + layout.kind_tag_off), layout.kind_tag_array_buffer);
                a.jcc(Cond::Ne, pre_miss);
                a.mov_rm(Reg::R10, Mem::Base(Reg::R10, layout.obj_kind + layout.kind_ab_box_off));
                a.cmp_m8_imm8(Mem::Base(Reg::R10, layout.buf_detached), 0);
                a.jcc(Cond::Ne, pre_miss);
                a.mov_rm(gpr_len, Mem::Base(Reg::R9, layout.ta_len));
                a.mov_rr(Reg::Rax, gpr_len);
                a.shl_r_imm8(Reg::Rax, elem_shift);
                a.mov_rm(Reg::R8, Mem::Base(Reg::R9, layout.ta_offset));
                a.add_rr(Reg::Rax, Reg::R8);
                a.cmp_r_m64(Reg::Rax, Mem::Base(Reg::R10, layout.buf_bytes + layout.vec_len));
                a.jcc(Cond::A, pre_miss);
                a.mov_rm(gpr_data, Mem::Base(Reg::R10, layout.buf_bytes + layout.vec_ptr));
                a.add_rr(gpr_data, Reg::R8);
            }
            HoistKind::DenseArray { gpr_elems, gpr_len } => {
                a.cmp_m8_imm8(Mem::Base(Reg::Rdx, layout.obj_kind + layout.kind_tag_off), layout.kind_tag_array);
                a.jcc(Cond::Ne, pre_miss);
                let elems_base = layout.obj_kind + layout.kind_array_off + layout.arr_elems;
                a.mov_rm(gpr_elems, Mem::Base(Reg::Rdx, elems_base + layout.vec_ptr));
                a.mov_rm(gpr_len, Mem::Base(Reg::Rdx, elems_base + layout.vec_len));
                a.mov32_rm(Reg::Rax, Mem::Base(Reg::Rdx, layout.obj_kind + layout.kind_array_off + layout.arr_len));
                a.cmp_rr(Reg::Rax, gpr_len);
                a.jcc(Cond::Ne, pre_miss);
            }
            HoistKind::DenseArrayOfObjs { gpr_elems, gpr_len, elem_shape, verified_num_mask, .. } => {
                a.cmp_m8_imm8(Mem::Base(Reg::Rdx, layout.obj_kind + layout.kind_tag_off), layout.kind_tag_array);
                a.jcc(Cond::Ne, pre_miss);
                let elems_base = layout.obj_kind + layout.kind_array_off + layout.arr_elems;
                a.mov_rm(gpr_elems, Mem::Base(Reg::Rdx, elems_base + layout.vec_ptr));
                a.mov_rm(gpr_len, Mem::Base(Reg::Rdx, elems_base + layout.vec_len));
                a.mov32_rm(Reg::Rax, Mem::Base(Reg::Rdx, layout.obj_kind + layout.kind_array_off + layout.arr_len));
                a.cmp_rr(Reg::Rax, gpr_len);
                a.jcc(Cond::Ne, pre_miss);
                if verified_num_mask != 0 {
                    a.mov_rr(C_ARG_REGS[0], R_CTX);
                    a.mov_r_imm64(C_ARG_REGS[1], h.reg_slot as u64);
                    a.mov_r_imm64(C_ARG_REGS[2], elem_shape as u64);
                    a.mov_r_imm64(C_ARG_REGS[3], verified_num_mask);
                    a.mov_r_imm64(Reg::Rax, jit_verify_dense_obj_array as *const () as usize as u64);
                    a.call_r(Reg::Rax);
                    a.test_rr(Reg::Rax, Reg::Rax);
                    a.jcc(Cond::E, pre_miss);
                    a.mov_rr(gpr_elems, Reg::Rax);
                }
            }
            HoistKind::DenseArrayPush { gpr_obj, cached, array_shape, proto_id, proto_is_dict, proto_token, push, pop } => {
                a.cmp_m8_imm8(Mem::Base(Reg::Rdx, layout.obj_extensible), 0);
                a.jcc(Cond::E, pre_miss);
                a.cmp_m8_imm8(Mem::Base(Reg::Rdx, layout.obj_kind + layout.kind_tag_off), layout.kind_tag_array);
                a.jcc(Cond::Ne, pre_miss);
                let arr_base = layout.obj_kind + layout.kind_array_off;
                a.cmp_m32_imm32(Mem::Base(Reg::Rdx, arr_base + layout.arr_sparse), 0);
                a.jcc(Cond::Ne, pre_miss);
                a.cmp_m8_imm8(Mem::Base(Reg::Rdx, arr_base + layout.arr_len_writable), 0);
                a.jcc(Cond::E, pre_miss);
                a.mov32_rm(Reg::Rax, Mem::Base(Reg::Rdx, arr_base + layout.arr_len));
                a.cmp_r_m64(Reg::Rax, Mem::Base(Reg::Rdx, arr_base + layout.arr_elems + layout.vec_len));
                a.jcc(Cond::Ne, pre_miss);
                a.mov_r_imm64(Reg::R10, (u32::MAX - 1) as u64);
                a.cmp_r_m64(Reg::R10, Mem::Base(Reg::Rdx, arr_base + layout.arr_elems + layout.vec_cap));
                a.jcc(Cond::Be, pre_miss);
                a.cmp_m64_imm32(Mem::Base(Reg::Rdx, layout.obj_props + layout.pmap_dict), 0);
                a.jcc(Cond::Ne, pre_miss);
                if array_shape == 0 {
                    a.cmp_m64_imm32(Mem::Base(Reg::Rdx, layout.obj_props + layout.pmap_shape), 0);
                    a.jcc(Cond::Ne, pre_miss);
                } else {
                    a.mov_rm(Reg::R9, Mem::Base(Reg::Rdx, layout.obj_props + layout.pmap_shape));
                    a.test_rr(Reg::R9, Reg::R9);
                    a.jcc(Cond::E, pre_miss);
                    a.add_r_imm32(Reg::R9, layout.rc_data_off);
                    a.mov_r_imm64(Reg::R10, array_shape as u64);
                    a.cmp_rr(Reg::R9, Reg::R10);
                    a.jcc(Cond::Ne, pre_miss);
                }
                a.cmp_m8_imm8(Mem::Base(Reg::Rdx, layout.obj_proto + layout.opt_obj_tag_off), layout.opt_obj_tag_some);
                a.jcc(Cond::Ne, pre_miss);
                a.cmp_m32_imm32(Mem::Base(Reg::Rdx, layout.obj_proto + layout.opt_obj_val_off), proto_id);
                a.jcc(Cond::Ne, pre_miss);
                a.mov_rr(gpr_obj, Reg::Rdx);
                if let Some((gpr_ptr, gpr_len, gpr_cap)) = cached {
                    a.mov_rm(gpr_ptr, Mem::Base(gpr_obj, arr_base + layout.arr_elems + layout.vec_ptr));
                    a.mov_rm(gpr_len, Mem::Base(gpr_obj, arr_base + layout.arr_elems + layout.vec_len));
                    if let Some(gc) = gpr_cap {
                        a.mov_rm(gc, Mem::Base(gpr_obj, arr_base + layout.arr_elems + layout.vec_cap));
                    }
                }
                let mut mslots: Vec<(u32, u32)> = Vec::new();
                if let Some(p) = push {
                    mslots.push(p);
                }
                if let Some(p) = pop {
                    mslots.push(p);
                }
                emit_guard_holder_methods(&mut a, layout, proto_id, proto_is_dict, proto_token, &mslots, pre_miss);
            }
            HoistKind::MapOps { gpr_map, map_shape, proto_id, proto_is_dict, proto_token, methods } => {
                a.cmp_m8_imm8(Mem::Base(Reg::Rdx, layout.obj_kind + layout.kind_tag_off), layout.kind_tag_map);
                a.jcc(Cond::Ne, pre_miss);
                a.cmp_m64_imm32(Mem::Base(Reg::Rdx, layout.obj_props + layout.pmap_dict), 0);
                a.jcc(Cond::Ne, pre_miss);
                if map_shape == 0 {
                    a.cmp_m64_imm32(Mem::Base(Reg::Rdx, layout.obj_props + layout.pmap_shape), 0);
                    a.jcc(Cond::Ne, pre_miss);
                } else {
                    a.mov_rm(Reg::R9, Mem::Base(Reg::Rdx, layout.obj_props + layout.pmap_shape));
                    a.test_rr(Reg::R9, Reg::R9);
                    a.jcc(Cond::E, pre_miss);
                    a.add_r_imm32(Reg::R9, layout.rc_data_off);
                    a.mov_r_imm64(Reg::R10, map_shape as u64);
                    a.cmp_rr(Reg::R9, Reg::R10);
                    a.jcc(Cond::Ne, pre_miss);
                }
                a.cmp_m8_imm8(Mem::Base(Reg::Rdx, layout.obj_proto + layout.opt_obj_tag_off), layout.opt_obj_tag_some);
                a.jcc(Cond::Ne, pre_miss);
                a.cmp_m32_imm32(Mem::Base(Reg::Rdx, layout.obj_proto + layout.opt_obj_val_off), proto_id);
                a.jcc(Cond::Ne, pre_miss);
                a.mov_rm(gpr_map, Mem::Base(Reg::Rdx, layout.obj_kind + layout.kind_map_box_off));
                let mut mslots: Vec<(u32, u32)> = Vec::new();
                for m in methods.iter().flatten() {
                    mslots.push(*m);
                }
                emit_guard_holder_methods(&mut a, layout, proto_id, proto_is_dict, proto_token, &mslots, pre_miss);
            }
            HoistKind::SetOps { gpr_set, set_shape, proto_id, proto_is_dict, proto_token, methods } => {
                a.cmp_m8_imm8(Mem::Base(Reg::Rdx, layout.obj_kind + layout.kind_tag_off), extra.kind_tag_set);
                a.jcc(Cond::Ne, pre_miss);
                a.cmp_m64_imm32(Mem::Base(Reg::Rdx, layout.obj_props + layout.pmap_dict), 0);
                a.jcc(Cond::Ne, pre_miss);
                if set_shape == 0 {
                    a.cmp_m64_imm32(Mem::Base(Reg::Rdx, layout.obj_props + layout.pmap_shape), 0);
                    a.jcc(Cond::Ne, pre_miss);
                } else {
                    a.mov_rm(Reg::R9, Mem::Base(Reg::Rdx, layout.obj_props + layout.pmap_shape));
                    a.test_rr(Reg::R9, Reg::R9);
                    a.jcc(Cond::E, pre_miss);
                    a.add_r_imm32(Reg::R9, layout.rc_data_off);
                    a.mov_r_imm64(Reg::R10, set_shape as u64);
                    a.cmp_rr(Reg::R9, Reg::R10);
                    a.jcc(Cond::Ne, pre_miss);
                }
                a.cmp_m8_imm8(Mem::Base(Reg::Rdx, layout.obj_proto + layout.opt_obj_tag_off), layout.opt_obj_tag_some);
                a.jcc(Cond::Ne, pre_miss);
                a.cmp_m32_imm32(Mem::Base(Reg::Rdx, layout.obj_proto + layout.opt_obj_val_off), proto_id);
                a.jcc(Cond::Ne, pre_miss);
                a.mov_rm(gpr_set, Mem::Base(Reg::Rdx, layout.obj_kind + extra.kind_set_box_off));
                let mut mslots: Vec<(u32, u32)> = Vec::new();
                for m in methods.iter().flatten() {
                    mslots.push(*m);
                }
                emit_guard_holder_methods(&mut a, layout, proto_id, proto_is_dict, proto_token, &mslots, pre_miss);
            }
            HoistKind::AsciiStr { .. } | HoistKind::MathObj { is_global: true, .. } => unreachable!(),
        }
    }

    // Pre-header length guards for inner-loop constant-bound BCE (`arr.len >= min_len`).
    for &(hi, min_len) in &bce_const_guards {
        let gpr_len = match hoisted[hi].kind {
            HoistKind::DenseArray { gpr_len, .. }
            | HoistKind::DenseArrayOfObjs { gpr_len, .. }
            | HoistKind::Float64Array { gpr_len, .. }
            | HoistKind::Int32Array { gpr_len, .. } => gpr_len,
            _ => unreachable!(),
        };
        a.cmp_r_imm32(gpr_len, min_len);
        a.jcc(Cond::B, pre_miss);
    }

    // Load `regs_ptr` into `rcx` for numeric, integer, and `DynObjReg` pre-header checks.
    a.mov_rm(Reg::Rcx, Mem::Base(R_CTX, CTX_OFF_REGS_PTR));
    for dr in &dyn_obj_regs {
        let roff = (dr.reg_slot as i32) * VALUE_SIZE;
        // Never overwrite an existing `String` or `BigInt` Rc without dropping!
        a.cmp_m8_imm8(Mem::Base(Reg::Rcx, roff + VAL_OFF_TAG), TAG_STRING);
        a.jcc(Cond::E, pre_miss);
        a.cmp_m8_imm8(Mem::Base(Reg::Rcx, roff + VAL_OFF_TAG), TAG_BIGINT);
        a.jcc(Cond::E, pre_miss);
        a.xor32_rr(dr.gpr_vals, dr.gpr_vals);
    }
    for (ni, &(r, xmm)) in num_map.iter().enumerate() {
        let off = (r as i32) * VALUE_SIZE;
        if num_maybe_undef[ni] {
            let is_num = a.label();
            let is_undef = a.label();
            let done_num = a.label();
            a.cmp_m8_imm8(Mem::Base(Reg::Rcx, off + VAL_OFF_TAG), TAG_NUMBER);
            a.jcc(Cond::E, is_num);
            a.cmp_m8_imm8(Mem::Base(Reg::Rcx, off + VAL_OFF_TAG), TAG_UNDEFINED);
            a.jcc(Cond::E, is_undef);
            a.cmp_m8_imm8(Mem::Base(Reg::Rcx, off + VAL_OFF_TAG), TAG_NONE);
            a.jcc(Cond::Ne, pre_miss);
            a.bind(is_undef);
            a.movsd_x_label(xmm, c_undef_f64);
            a.jmp(done_num);
            a.bind(is_num);
            a.movsd_xm(xmm, Mem::Base(Reg::Rcx, off + VAL_OFF_NUM));
            a.bind(done_num);
        } else {
            a.cmp_m8_imm8(Mem::Base(Reg::Rcx, off + VAL_OFF_TAG), TAG_NUMBER);
            a.jcc(Cond::Ne, pre_miss);
            a.movsd_xm(xmm, Mem::Base(Reg::Rcx, off + VAL_OFF_NUM));
        }
    }

    // Pre-header guards & XMM loads for hoisted globals (`GlobalNum` and `GlobalFn`).
    if let Some(gg) = global_guard {
        if !global_nums.is_empty() || !global_fns.is_empty() {
            a.cmp_m32_imm32(Mem::Base(R_CTX, CTX_OFF_GLOBAL_LEX_GEN), gg.global_lex_gen);
            a.jcc(Cond::Ne, pre_miss);
            a.cmp_m32_imm32(Mem::Base(R_CTX, CTX_OFF_GLOBAL_OBJ), gg.global_obj);
            a.jcc(Cond::Ne, pre_miss);
            a.mov_rm(Reg::R11, Mem::Base(R_CTX, CTX_OFF_OBJS_PTR));
            let fn_slots: Vec<(u32, u32)> = global_fns.iter().map(|f| (f.slot, f.fn_id)).collect();
            emit_guard_holder_methods(
                &mut a,
                layout,
                gg.global_obj,
                true,
                gg.global_dict_token,
                &fn_slots,
                pre_miss,
            );
            // `emit_guard_holder_methods` leaves `entries_ptr` in `Reg::R9` for dict holders!
            for gn in &global_nums {
                let eoff = (gn.slot as i32) * layout.dict_entry_size;
                a.cmp_m8_imm8(Mem::Base(Reg::R9, eoff + layout.dict_entry_tag_off), layout.dict_entry_tag_some);
                a.jcc(Cond::Ne, pre_miss);
                let prop_off = eoff + layout.dict_entry_prop_off;
                let slot_off = prop_off + layout.prop_slot;
                a.cmp_m8_imm8(Mem::Base(Reg::R9, slot_off + layout.slot_tag_off), layout.slot_tag_data);
                a.jcc(Cond::Ne, pre_miss);
                if gn.is_written {
                    a.test_m8_imm8(Mem::Base(Reg::R9, prop_off + layout.prop_flags), W);
                    a.jcc(Cond::E, pre_miss);
                }
                let val_off = slot_off + layout.slot_data_val_off;
                a.cmp_m8_imm8(Mem::Base(Reg::R9, val_off + VAL_OFF_TAG), TAG_NUMBER);
                a.jcc(Cond::Ne, pre_miss);
                a.movsd_xm(gn.xmm, Mem::Base(Reg::R9, val_off + VAL_OFF_NUM));
            }
            // Restore `regs_ptr` in `rcx` for subsequent `int_regs` checks.
            a.mov_rm(Reg::Rcx, Mem::Base(R_CTX, CTX_OFF_REGS_PTR));
        }
    }

    // Pre-header guards for promoted integer GPR registers (`Counter` and `BitwiseI32`).
    const OPT_TICK_BATCH: u32 = 4096;
    if int_regs.iter().any(|ir| ir.kind == IntRegKind::Counter) {
        a.cmp_m32_imm32(Mem::Base(R_CTX, CTX_OFF_TICK), OPT_TICK_BATCH);
        a.jcc(Cond::G, pre_miss);
    }
    for ir in &int_regs {
        let off = (ir.reg_slot as i32) * VALUE_SIZE;
        let done_ir = a.label();
        if ir.maybe_undef {
            let is_num = a.label();
            let is_undef = a.label();
            a.cmp_m8_imm8(Mem::Base(Reg::Rcx, off + VAL_OFF_TAG), TAG_NUMBER);
            a.jcc(Cond::E, is_num);
            a.cmp_m8_imm8(Mem::Base(Reg::Rcx, off + VAL_OFF_TAG), TAG_UNDEFINED);
            a.jcc(Cond::E, is_undef);
            a.cmp_m8_imm8(Mem::Base(Reg::Rcx, off + VAL_OFF_TAG), TAG_NONE);
            a.jcc(Cond::Ne, pre_miss);
            a.bind(is_undef);
            a.mov_r_imm64(ir.gpr, i64::MIN as u64);
            a.jmp(done_ir);
            a.bind(is_num);
        } else {
            a.cmp_m8_imm8(Mem::Base(Reg::Rcx, off + VAL_OFF_TAG), TAG_NUMBER);
            a.jcc(Cond::Ne, pre_miss);
        }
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
                if bce_pairs.iter().any(|&(slot, _, _)| slot == ir.reg_slot)
                    && !bce_const_slots.contains(&ir.reg_slot)
                {
                    a.test_rr(ir.gpr, ir.gpr);
                    a.jcc(Cond::S, pre_miss);
                }
            }
            IntRegKind::BitwiseI32 => {
                a.movsxd_rr(Reg::Rax, ir.gpr);
                a.cmp_rr(Reg::Rax, ir.gpr);
                a.jcc(Cond::Ne, pre_miss);
            }
        }
        a.bind(done_ir);
    }

    // Pre-header load for scalar-promoted ShapedObj properties & hoisted f64 constants!
    for pp in &promoted_props {
        let base_off = (pp.slot as i32) * layout.prop_size + layout.prop_slot + layout.slot_data_val_off;
        a.cmp_m8_imm8(Mem::Base(pp.gpr_vals, base_off + VAL_OFF_TAG), TAG_NUMBER);
        a.jcc(Cond::Ne, pre_miss);
        a.movsd_xm(pp.xmm, Mem::Base(pp.gpr_vals, base_off + VAL_OFF_NUM));
    }
    for hc in &hoisted_consts {
        a.movsd_x_label(hc.xmm, hc.label);
    }
    // Load `tick` into `tick_reg` AFTER all pre-header guards have succeeded!
    if let Some(rtick) = tick_reg {
        a.movsxd_rm(rtick, Mem::Base(R_CTX, CTX_OFF_TICK));
    }

    // 3. Emit loop body instructions!
    let mut vstack: Vec<VSlot> = Vec::new();
    let num_xmm = |slot: u16| -> Option<Xmm> {
        num_map.iter().find(|&&(r, _)| r == slot).map(|&(_, x)| x)
    };
    let int_reg_gpr = |slot: u16| -> Option<Reg> {
        int_regs.iter().find(|ir| ir.reg_slot == slot).map(|ir| ir.gpr)
    };
    let dyn_reg_idx = |slot: u16| -> Option<usize> {
        dyn_obj_regs.iter().position(|dr| dr.reg_slot == slot)
    };
    let hoist_idx = |slot: u16| -> Option<usize> {
        hoisted.iter().position(|h| h.reg_slot == slot)
    };
    let is_verified_dense_arr = |arr_hi: usize| -> bool {
        matches!(
            hoisted.get(arr_hi).map(|h| h.kind),
            Some(HoistKind::DenseArrayOfObjs { verified_num_mask, .. }) if verified_num_mask != 0
        )
    };
    let next_num_xmm = |vs: &[VSlot]| -> Option<Xmm> {
        VSTACK_XMMS.iter().copied().find(|&x| !vs.iter().any(|s| matches!(s, VSlot::Num(vx) if *vx == x)))
    };
    let gpr_in_vstack = |vs: &[VSlot], g: Reg| -> bool {
        vs.iter().any(|s| match *s {
            VSlot::Gpr(vg, _) | VSlot::Bool(vg) | VSlot::PrefixU32(_, vg) | VSlot::StrAppend(_, _, vg, _) => vg == g,
            VSlot::DynObjTmp { gpr_vals, gpr_id, .. } => gpr_vals == g || gpr_id == g,
            _ => false,
        })
    };
    let next_vstack_gpr = |vs: &[VSlot]| -> Option<Reg> {
        VSTACK_GPRS.iter().copied().find(|&g| !gpr_in_vstack(vs, g))
    };

    // Unalias any `vstack` slot referencing `target_gpr` before mutating `target_gpr` in place!
    let unalias_gpr = |a: &mut Asm, vs: &mut [VSlot], target_gpr: Reg| -> Option<()> {
        for idx in 0..vs.len() {
            match vs[idx] {
                VSlot::Gpr(g, range) if g == target_gpr => {
                    if let Some(scratch) = VSTACK_GPRS.iter().copied().find(|&cg| !gpr_in_vstack(vs, cg)) {
                        a.mov_rr(scratch, target_gpr);
                        vs[idx] = VSlot::Gpr(scratch, range);
                    } else {
                        let xmm = VSTACK_XMMS
                            .iter()
                            .copied()
                            .find(|&x| !vs.iter().any(|s| matches!(s, VSlot::Num(vx) if *vx == x)))?;
                        a.cvtsi2sd64(xmm, target_gpr);
                        vs[idx] = VSlot::Num(xmm);
                    }
                }
                VSlot::PrefixU32(ci, g) if g == target_gpr => {
                    let scratch = VSTACK_GPRS.iter().copied().find(|&cg| !gpr_in_vstack(vs, cg))?;
                    a.mov_rr(scratch, target_gpr);
                    vs[idx] = VSlot::PrefixU32(ci, scratch);
                }
                VSlot::StrAppend(s, ci, g, add_pc) if g == target_gpr => {
                    let scratch = VSTACK_GPRS.iter().copied().find(|&cg| !gpr_in_vstack(vs, cg))?;
                    a.mov_rr(scratch, target_gpr);
                    vs[idx] = VSlot::StrAppend(s, ci, scratch, add_pc);
                }
                _ => {}
            }
        }
        Some(())
    };

    let make_deopt = |a: &mut Asm, cold: &mut Vec<OptCold>, pc: usize, vs: &[VSlot]| -> Label {
        let l = a.label();
        cold.push(OptCold::Deopt { label: l, pc, vstack: vs.to_vec() });
        l
    };

    // Map branch target -> Label (either internal active pc label or a deopt exit label!).
    let mut exit_labels: Vec<(usize, Label)> = Vec::new();
    let get_branch_label = |a: &mut Asm, cold: &mut Vec<OptCold>, pc_labels: &[(usize, Label)], exit_labels: &mut Vec<(usize, Label)>, target: usize, vs: &[VSlot]| -> Label {
        if let Some(l) = label_of(pc_labels, target) {
            l
        } else if vs.is_empty() {
            if let Some(&(_, l)) = exit_labels.iter().find(|&&(t, _)| t == target) {
                l
            } else {
                let l = a.label();
                cold.push(OptCold::Deopt { label: l, pc: target, vstack: Vec::new() });
                exit_labels.push((target, l));
                l
            }
        } else {
            make_deopt(a, cold, target, vs)
        }
    };

    let emit_slot_to_xmm = |a: &mut Asm, slot: VSlot, tmp: Xmm| -> Option<Xmm> {
        match slot {
            VSlot::Num(x) => Some(x),
            VSlot::Gpr(g, _) => {
                a.cvtsi2sd64(tmp, g);
                Some(tmp)
            }
            _ => None,
        }
    };

    // Per-basic-block CSE state for `DynObjReg` guards (cleared at jump targets and calls).
    let mut dyn_non_null: Vec<bool> = vec![false; dyn_obj_regs.len()];
    let mut dyn_num_slots: Vec<(usize, i32)> = Vec::new();
    // Per-basic-block CSE state for `DenseArray` `(hoist_idx, pinned_idx_gpr)` proven in-bounds & `TAG_NUMBER`.
    let mut dense_num_elems: Vec<(usize, Reg)> = Vec::new();
    // Tracks when `Reg::Rax` still holds `gpr_elems + (idx_reg << 4)` from a prior `DenseArray` `GetElem`.
    let mut last_dense_rax: Option<(usize, Reg)> = None;

    // Collect all loop-header PCs (outer + any inner loops) so each loop header starts on a 32-byte boundary
    // for optimal I-cache / DSB (uOP cache) fetch alignment.
    let loop_headers: Vec<usize> = active
        .iter()
        .filter_map(|&p| match proto.ops[p] {
            Op::Loop(t) => Some(t as usize),
            _ => None,
        })
        .collect();

    for (active_idx, &pc) in active.iter().enumerate() {
        if active_idx == 0 || is_jump_target[active_idx] {
            dyn_non_null.fill(false);
            dyn_num_slots.clear();
            dense_num_elems.clear();
            last_dense_rax = None;
        }
        if loop_headers.contains(&pc) {
            a.align_nop(32);
        }
        let lbl = label_of(&pc_labels, pc).unwrap();
        a.bind(lbl);
        let op = proto.ops[pc];
        if matches!(op, Op::Call(_)) {
            dyn_non_null.fill(false);
            dyn_num_slots.clear();
        }
        if !matches!(
            op,
            Op::Nop
                | Op::Int(_)
                | Op::Const(_)
                | Op::GetReg(_)
                | Op::GetRegChecked { .. }
                | Op::GetElem
                | Op::SetElem
                | Op::SetElemPop
                | Op::Add
                | Op::Sub
                | Op::Mul
                | Op::Div
                | Op::Mod
                | Op::Neg
                | Op::BitAnd
                | Op::BitOr
                | Op::BitXor
                | Op::Shl
                | Op::Shr
                | Op::UShr
                | Op::ArithRR { .. }
                | Op::ArithRI { .. }
                | Op::ArithRK { .. }
                | Op::ArithTR { .. }
                | Op::ArithTI { .. }
                | Op::ArithTK { .. }
                | Op::Dup
                | Op::Pop
        ) {
            dense_num_elems.clear();
        }
        let rax_clean_fp_op = match op {
            Op::Nop | Op::Const(_) | Op::SetElem | Op::SetElemPop => true,
            Op::Add | Op::Sub | Op::Mul | Op::Div | Op::ArithTI { .. } | Op::ArithTK { .. } => {
                matches!(vstack.last(), Some(VSlot::Num(_)))
            }
            _ => false,
        };
        if !rax_clean_fp_op {
            last_dense_rax = None;
        }
        match op {
            Op::Nop => {}

            Op::Undef => {
                vstack.push(VSlot::Undef);
            }

            Op::ToNumeric => {
                if !matches!(vstack.last()?, VSlot::Num(_) | VSlot::Gpr(_, _)) {
                    return None;
                }
            }

            Op::GetGlobal(ic) => {
                let atom = proto.ics.get(ic as usize)?.name;
                if global_math_ics.contains(&ic) {
                    let hi = global_math_hi?;
                    vstack.push(VSlot::Obj(hi));
                } else if let Some(gi) = global_fns.iter().position(|f| f.atom == atom) {
                    vstack.push(VSlot::GlobalFn(gi));
                } else if let Some(gn) = global_nums.iter().find(|g| g.atom == atom) {
                    let dst = next_num_xmm(&vstack)?;
                    a.movsd_xx(dst, gn.xmm);
                    vstack.push(VSlot::Num(dst));
                } else {
                    return None;
                }
            }

            Op::SetGlobal(atom_u32) => {
                let atom = crate::value::Atom(atom_u32);
                let gn = global_nums.iter().find(|g| g.atom == atom && g.is_written)?;
                let src = vstack.pop()?;
                match src {
                    VSlot::Num(x) => a.movsd_xx(gn.xmm, x),
                    VSlot::Gpr(g, _) => a.cvtsi2sd64(gn.xmm, g),
                    _ => return None,
                }
            }

            Op::Int(i) => {
                if allow_int_slots {
                    if let Some(g) = next_vstack_gpr(&vstack) {
                        a.mov_r_imm64(g, (i as i64) as u64);
                        vstack.push(VSlot::Gpr(g, IntRange::I32));
                        continue;
                    }
                }
                let dst = next_num_xmm(&vstack)?;
                let c = a.const_f64(i as f64);
                a.movsd_x_label(dst, c);
                vstack.push(VSlot::Num(dst));
            }

            Op::Const(k) => match proto.consts.get(k as usize) {
                Some(Value::Number(v)) => {
                    let dst = next_num_xmm(&vstack)?;
                    if let Some(hc) = hoisted_consts.iter().find(|c| c.bits == v.to_bits()) {
                        a.movsd_xx(dst, hc.xmm);
                    } else {
                        let c = a.const_f64(*v);
                        a.movsd_x_label(dst, c);
                    }
                    vstack.push(VSlot::Num(dst));
                }
                Some(Value::String(s)) if s.len() <= 11 => {
                    vstack.push(VSlot::StrConst(k));
                }
                _ => return None,
            },

            Op::True => {
                let dst_g = next_vstack_gpr(&vstack)?;
                a.mov_r_imm32(dst_g, 1);
                vstack.push(VSlot::Bool(dst_g));
            }

            Op::False => {
                let dst_g = next_vstack_gpr(&vstack)?;
                a.xor32_rr(dst_g, dst_g);
                vstack.push(VSlot::Bool(dst_g));
            }

            Op::Not => {
                let top = vstack.pop()?;
                match top {
                    VSlot::Bool(g) => {
                        let dst_g = if VSTACK_GPRS.contains(&g) {
                            g
                        } else {
                            let dg = next_vstack_gpr(&vstack)?;
                            a.mov32_rr(dg, g);
                            dg
                        };
                        a.xor32_r_imm32(dst_g, 1);
                        vstack.push(VSlot::Bool(dst_g));
                    }
                    VSlot::Gpr(g, _) => {
                        let dst_g = next_vstack_gpr(&vstack)?;
                        a.test_rr(g, g);
                        a.xor32_rr(Reg::Rax, Reg::Rax);
                        a.setcc(Cond::E, Reg::Rax);
                        a.mov32_rr(dst_g, Reg::Rax);
                        vstack.push(VSlot::Bool(dst_g));
                    }
                    VSlot::Num(x) => {
                        let dst_g = next_vstack_gpr(&vstack)?;
                        let done = a.label();
                        a.xorpd_xx(XMM_TMP1, XMM_TMP1);
                        a.ucomisd_xx(x, XMM_TMP1);
                        a.mov_r_imm32(dst_g, 1);
                        a.jcc(Cond::P, done);
                        a.jcc(Cond::E, done);
                        a.xor32_rr(dst_g, dst_g);
                        a.bind(done);
                        vstack.push(VSlot::Bool(dst_g));
                    }
                    _ => return None,
                }
            }

            Op::Pop => {
                vstack.pop()?;
            }

            Op::SetRet => {
                let val = vstack.pop()?;
                let x = emit_slot_to_xmm(&mut a, val, XMM_TMP1)?;
                a.movsd_mx(Mem::Base(Reg::Rsp, SET_RET_VAL_OFF), x);
                a.mov_m32_imm32(Mem::Base(Reg::Rsp, SET_RET_FLAG_OFF), 1);
            }

            Op::Dup => {
                let top = *vstack.last()?;
                match top {
                    VSlot::Num(x) => {
                        let dst = next_num_xmm(&vstack)?;
                        a.movsd_xx(dst, x);
                        vstack.push(VSlot::Num(dst));
                    }
                    VSlot::Bool(g) => {
                        let dst_g = next_vstack_gpr(&vstack)?;
                        a.mov32_rr(dst_g, g);
                        vstack.push(VSlot::Bool(dst_g));
                    }
                    VSlot::Obj(hi) => vstack.push(VSlot::Obj(hi)),
                    VSlot::DynObjReg(di) => vstack.push(VSlot::DynObjReg(di)),
                    VSlot::PushFn(hi) => vstack.push(VSlot::PushFn(hi)),
                    VSlot::PopFn(hi) => vstack.push(VSlot::PopFn(hi)),
                    VSlot::CharCodeAtFn(hi) => vstack.push(VSlot::CharCodeAtFn(hi)),
                    VSlot::HasOwnFn(hi) => vstack.push(VSlot::HasOwnFn(hi)),
                    VSlot::MathFn(hi, mop) => vstack.push(VSlot::MathFn(hi, mop)),
                    VSlot::MapFn(hi, mop) => vstack.push(VSlot::MapFn(hi, mop)),
                    VSlot::SetFn(hi, sop) => vstack.push(VSlot::SetFn(hi, sop)),
                    VSlot::StrConst(ci) => vstack.push(VSlot::StrConst(ci)),
                    VSlot::Undef => vstack.push(VSlot::Undef),
                    VSlot::GlobalFn(gi) => vstack.push(VSlot::GlobalFn(gi)),
                    VSlot::JsMethodFn(hi, mi) => vstack.push(VSlot::JsMethodFn(hi, mi)),
                    VSlot::PrefixU32(..) | VSlot::StrReg(_) | VSlot::StrAppend(..) | VSlot::DynObjTmp { .. } => return None,
                    VSlot::Gpr(g, range) => {
                        if VSTACK_GPRS.contains(&g) {
                            if let Some(dst_g) = next_vstack_gpr(&vstack) {
                                a.mov_rr(dst_g, g);
                                vstack.push(VSlot::Gpr(dst_g, range));
                            } else {
                                let dst = next_num_xmm(&vstack)?;
                                a.cvtsi2sd64(dst, g);
                                vstack.push(VSlot::Num(dst));
                            }
                        } else {
                            // Pinned read-only alias (callee-saved GPR); `unalias_gpr` protects against mutation.
                            vstack.push(VSlot::Gpr(g, range));
                        }
                    }
                }
            }

            Op::GetReg(s) | Op::GetRegChecked { slot: s, .. } => {
                if let Some(hi) = hoist_idx(s) {
                    vstack.push(VSlot::Obj(hi));
                } else if str_append_regs.contains(&s) {
                    vstack.push(VSlot::StrReg(s));
                } else if let Some(di) = dyn_reg_idx(s) {
                    vstack.push(VSlot::DynObjReg(di));
                } else if let Some(g) = int_reg_gpr(s) {
                    vstack.push(VSlot::Gpr(g, IntRange::I32));
                } else {
                    let src = num_xmm(s)?;
                    if allow_int_slots {
                        vstack.push(VSlot::Num(src));
                    } else {
                        let dst = next_num_xmm(&vstack)?;
                        a.movsd_xx(dst, src);
                        vstack.push(VSlot::Num(dst));
                    }
                }
            }

            Op::SetReg(s) | Op::SetRegChecked { slot: s, .. } => {
                if str_append_regs.contains(&s) {
                    let VSlot::StrAppend(src_s, ci, key_g, add_pc) = vstack.pop()? else { return None };
                    if src_s != s {
                        return None;
                    }
                    let mut deopt_vs = vstack.clone();
                    deopt_vs.push(VSlot::StrReg(s));
                    deopt_vs.push(VSlot::PrefixU32(ci, key_g));
                    let deopt = make_deopt(&mut a, &mut cold, add_pc, &deopt_vs);
                    let (save_xmms, save_gprs) =
                        collect_call_saves(&num_map, &global_nums, &promoted_props, &hoisted_consts, &deopt_vs);
                    a.mov32_rr(Reg::R10, key_g);
                    if inline_str_append == Some(s) {
                        if let Some((prefix_hi, _)) = short_prefix_const_info(proto, ci) {
                            let plen = (prefix_hi >> 56) as usize;
                            let p0 = ((prefix_hi >> 32) & 0xFF) as u32;
                            let p1 = ((prefix_hi >> 40) & 0xFF) as u32;
                            let p2 = ((prefix_hi >> 48) & 0xFF) as u32;
                            let slow_call = a.label();
                            let lt_10000 = a.label();
                            let lt_100 = a.label();
                            let is_3digits = a.label();
                            let is_1digit = a.label();
                            let done_fast = a.label();
                            let done_all = a.label();
                            let tbl_addr = DEC2_U16_PACKED.as_ptr() as usize as u64;
                            a.cmp32_r_imm32(Reg::R10, 100_000);
                            a.jcc(Cond::Ae, slow_call);
                            let len_reg = if let Some((gpr_ptr, gpr_len, gpr_cap)) = str_cur_gprs {
                                a.lea(Reg::Rax, Mem::Base(gpr_len, (plen + 5) as i32));
                                a.cmp_rr(Reg::Rax, gpr_cap);
                                a.jcc(Cond::A, slow_call);
                                a.lea(Reg::Rcx, Mem::Scaled(gpr_ptr, gpr_len, 2, 0));
                                gpr_len
                            } else {
                                a.mov_rm(Reg::R8, Mem::Base(Reg::Rsp, STR_CUR_LEN_OFF));
                                a.lea(Reg::Rax, Mem::Base(Reg::R8, (plen + 5) as i32));
                                a.cmp_r_m64(Reg::Rax, Mem::Base(Reg::Rsp, STR_CUR_CAP_OFF));
                                a.jcc(Cond::A, slow_call);
                                a.mov_rm(Reg::Rcx, Mem::Base(Reg::Rsp, STR_CUR_PTR_OFF));
                                a.lea(Reg::Rcx, Mem::Scaled(Reg::Rcx, Reg::R8, 2, 0));
                                Reg::R8
                            };
                            match plen {
                                1 => {
                                    a.mov_m32_imm32(Mem::Base(Reg::Rcx, 0), p0);
                                }
                                2 => {
                                    a.mov_m32_imm32(Mem::Base(Reg::Rcx, 0), p0 | (p1 << 16));
                                }
                                3 => {
                                    a.mov_m32_imm32(Mem::Base(Reg::Rcx, 0), p0 | (p1 << 16));
                                    a.mov_m32_imm32(Mem::Base(Reg::Rcx, 4), p2);
                                }
                                _ => unreachable!(),
                            }
                            a.add_r_imm32(Reg::Rcx, (plen * 2) as i32);
                            a.cmp32_r_imm32(Reg::R10, 10_000);
                            a.jcc(Cond::B, lt_10000);
                            // 5 digits: 10_000..=99_999
                            a.imul_r_imm32(Reg::Rax, Reg::R10, 0x68DB_8BADu32 as i32);
                            a.shr_r_imm8(Reg::Rax, 44);
                            a.imul_r_imm32(Reg::R9, Reg::Rax, 10_000);
                            a.sub_rr(Reg::R10, Reg::R9);
                            a.add_r_imm32(Reg::Rax, b'0' as i32);
                            a.mov32_mr(Mem::Base(Reg::Rcx, 0), Reg::Rax);
                            a.imul_r_imm32(Reg::Rax, Reg::R10, 0x51EB_851Fu32 as i32);
                            a.shr_r_imm8(Reg::Rax, 37);
                            a.imul_r_imm32(Reg::R9, Reg::Rax, 100);
                            a.sub_rr(Reg::R10, Reg::R9);
                            let tbl_reg = if let Some(gt) = str_tbl_gpr {
                                gt
                            } else {
                                a.mov_r_imm64(Reg::R9, tbl_addr);
                                Reg::R9
                            };
                            a.mov32_rm(Reg::Rax, Mem::Scaled(tbl_reg, Reg::Rax, 4, 0));
                            a.mov32_mr(Mem::Base(Reg::Rcx, 2), Reg::Rax);
                            a.mov32_rm(Reg::Rax, Mem::Scaled(tbl_reg, Reg::R10, 4, 0));
                            a.mov32_mr(Mem::Base(Reg::Rcx, 6), Reg::Rax);
                            a.add_r_imm32(len_reg, (plen + 5) as i32);
                            a.jmp(done_fast);
                            a.bind(lt_10000);
                            a.cmp32_r_imm32(Reg::R10, 100);
                            a.jcc(Cond::B, lt_100);
                            // 3 or 4 digits: 100..=9_999
                            a.imul_r_imm32(Reg::Rax, Reg::R10, 0x51EB_851Fu32 as i32);
                            a.shr_r_imm8(Reg::Rax, 37);
                            a.imul_r_imm32(Reg::R9, Reg::Rax, 100);
                            a.sub_rr(Reg::R10, Reg::R9);
                            let tbl_reg = if let Some(gt) = str_tbl_gpr {
                                gt
                            } else {
                                a.mov_r_imm64(Reg::R9, tbl_addr);
                                Reg::R9
                            };
                            a.cmp32_r_imm32(Reg::Rax, 10);
                            a.jcc(Cond::B, is_3digits);
                            a.mov32_rm(Reg::Rax, Mem::Scaled(tbl_reg, Reg::Rax, 4, 0));
                            a.mov32_mr(Mem::Base(Reg::Rcx, 0), Reg::Rax);
                            a.mov32_rm(Reg::Rax, Mem::Scaled(tbl_reg, Reg::R10, 4, 0));
                            a.mov32_mr(Mem::Base(Reg::Rcx, 4), Reg::Rax);
                            a.add_r_imm32(len_reg, (plen + 4) as i32);
                            a.jmp(done_fast);
                            a.bind(is_3digits);
                            a.add_r_imm32(Reg::Rax, b'0' as i32);
                            a.mov32_mr(Mem::Base(Reg::Rcx, 0), Reg::Rax);
                            a.mov32_rm(Reg::Rax, Mem::Scaled(tbl_reg, Reg::R10, 4, 0));
                            a.mov32_mr(Mem::Base(Reg::Rcx, 2), Reg::Rax);
                            a.add_r_imm32(len_reg, (plen + 3) as i32);
                            a.jmp(done_fast);
                            a.bind(lt_100);
                            a.cmp32_r_imm32(Reg::R10, 10);
                            a.jcc(Cond::B, is_1digit);
                            let tbl_reg = if let Some(gt) = str_tbl_gpr {
                                gt
                            } else {
                                a.mov_r_imm64(Reg::R9, tbl_addr);
                                Reg::R9
                            };
                            a.mov32_rm(Reg::Rax, Mem::Scaled(tbl_reg, Reg::R10, 4, 0));
                            a.mov32_mr(Mem::Base(Reg::Rcx, 0), Reg::Rax);
                            a.add_r_imm32(len_reg, (plen + 2) as i32);
                            a.jmp(done_fast);
                            a.bind(is_1digit);
                            a.add_r_imm32(Reg::R10, b'0' as i32);
                            a.mov32_mr(Mem::Base(Reg::Rcx, 0), Reg::R10);
                            a.add_r_imm32(len_reg, (plen + 1) as i32);
                            a.bind(done_fast);
                            if str_cur_gprs.is_none() {
                                a.mov_mr(Mem::Base(Reg::Rsp, STR_CUR_LEN_OFF), len_reg);
                            }
                            a.jmp(done_all);
                            a.bind(slow_call);
                            if let Some((_, gpr_len, _)) = str_cur_gprs {
                                a.mov_mr(Mem::Base(Reg::Rsp, STR_CUR_LEN_OFF), gpr_len);
                            }
                            a.mov_r_imm64(Reg::Rax, prefix_hi);
                            a.or_rr(Reg::R10, Reg::Rax);
                            emit_save_for_c_call(&mut a, &save_xmms, &save_gprs);
                            a.mov_rr(C_ARG_REGS[0], R_CTX);
                            a.mov_r_imm64(C_ARG_REGS[1], s as u64);
                            a.lea(C_ARG_REGS[2], Mem::Base(Reg::Rsp, STR_CUR_PTR_OFF));
                            a.mov_rr(C_ARG_REGS[3], Reg::R10);
                            a.mov_r_imm64(Reg::Rax, jit_str_append_grow_short as *const () as usize as u64);
                            a.call_r(Reg::Rax);
                            emit_restore_after_c_call(&mut a, &save_xmms, &save_gprs);
                            a.test32_rr(Reg::Rax, Reg::Rax);
                            a.jcc(Cond::Ne, deopt);
                            if let Some((gpr_ptr, gpr_len, gpr_cap)) = str_cur_gprs {
                                a.mov_rm(gpr_ptr, Mem::Base(Reg::Rsp, STR_CUR_PTR_OFF));
                                a.mov_rm(gpr_len, Mem::Base(Reg::Rsp, STR_CUR_LEN_OFF));
                                a.mov_rm(gpr_cap, Mem::Base(Reg::Rsp, STR_CUR_CAP_OFF));
                            }
                            a.bind(done_all);
                        } else {
                            if let Some((_, gpr_len, _)) = str_cur_gprs {
                                a.mov_mr(Mem::Base(Reg::Rsp, STR_CUR_LEN_OFF), gpr_len);
                            }
                            a.mov_r_imm64(Reg::Rax, (ci as u64) << 32);
                            a.or_rr(Reg::R10, Reg::Rax);
                            emit_save_for_c_call(&mut a, &save_xmms, &save_gprs);
                            a.mov_rr(C_ARG_REGS[0], R_CTX);
                            a.mov_r_imm64(C_ARG_REGS[1], s as u64);
                            a.lea(C_ARG_REGS[2], Mem::Base(Reg::Rsp, STR_CUR_PTR_OFF));
                            a.mov_rr(C_ARG_REGS[3], Reg::R10);
                            a.mov_r_imm64(Reg::Rax, jit_str_append_grow_const as *const () as usize as u64);
                            a.call_r(Reg::Rax);
                            emit_restore_after_c_call(&mut a, &save_xmms, &save_gprs);
                            a.test32_rr(Reg::Rax, Reg::Rax);
                            a.jcc(Cond::Ne, deopt);
                            if let Some((gpr_ptr, gpr_len, gpr_cap)) = str_cur_gprs {
                                a.mov_rm(gpr_ptr, Mem::Base(Reg::Rsp, STR_CUR_PTR_OFF));
                                a.mov_rm(gpr_len, Mem::Base(Reg::Rsp, STR_CUR_LEN_OFF));
                                a.mov_rm(gpr_cap, Mem::Base(Reg::Rsp, STR_CUR_CAP_OFF));
                            }
                        }
                        continue;
                    }
                    let (hi_bits, fptr) = if let Some((prefix_hi, _)) = short_prefix_const_info(proto, ci) {
                        (prefix_hi, jit_str_append_short_prefix_u32 as *const () as usize as u64)
                    } else {
                        ((ci as u64) << 32, jit_str_append_prefix_u32 as *const () as usize as u64)
                    };
                    a.mov_r_imm64(Reg::Rax, hi_bits);
                    a.or_rr(Reg::R10, Reg::Rax);
                    emit_save_for_c_call(&mut a, &save_xmms, &save_gprs);
                    a.mov_rr(C_ARG_REGS[0], R_CTX);
                    a.mov_r_imm64(C_ARG_REGS[1], s as u64);
                    a.mov_rr(C_ARG_REGS[2], Reg::R10);
                    a.mov_r_imm64(Reg::Rax, fptr);
                    a.call_r(Reg::Rax);
                    emit_restore_after_c_call(&mut a, &save_xmms, &save_gprs);
                    a.test32_rr(Reg::Rax, Reg::Rax);
                    a.jcc(Cond::Ne, deopt);
                    continue;
                }
                if let Some(di) = dyn_reg_idx(s) {
                    let deopt = if matches!(op, Op::SetRegChecked { .. }) {
                        Some(make_deopt(&mut a, &mut cold, pc, &vstack))
                    } else {
                        None
                    };
                    let VSlot::DynObjTmp { arr_hi, gpr_vals, gpr_id } = vstack.pop()? else { return None };
                    let dr = dyn_obj_regs[di];
                    if arr_hi != dr.arr_hi {
                        return None;
                    }
                    if dyn_obj_deferred[di] && deopt.is_none() {
                        if gpr_vals != dr.gpr_vals {
                            a.mov_rr(dr.gpr_vals, gpr_vals);
                        }
                        if !is_verified_dense_arr(dr.arr_hi) {
                            a.mov32_mr(Mem::Base(Reg::Rsp, DYN_OBJ_ID_OFF + (di as i32) * 4), gpr_id);
                        }
                    } else {
                        let roff = (s as i32) * VALUE_SIZE;
                        a.mov_rm(Reg::Rcx, Mem::Base(R_CTX, CTX_OFF_REGS_PTR));
                        if let Some(d) = deopt {
                            a.cmp_m8_imm8(Mem::Base(Reg::Rcx, roff + VAL_OFF_TAG), TAG_NONE);
                            a.jcc(Cond::E, d);
                        }
                        a.mov_rr(dr.gpr_vals, gpr_vals);
                        a.mov_m32_imm32(Mem::Base(Reg::Rcx, roff + VAL_OFF_TAG), TAG_OBJECT as u32);
                        a.mov32_mr(Mem::Base(Reg::Rcx, roff + VAL_OFF_OBJ), gpr_id);
                    }
                    // `DynObjTmp` came from `DenseArrayOfObjs` with `vals_len >= max_slot + 1 > 0`,
                    // so `dr.gpr_vals` is guaranteed non-null until the next jump target or call.
                    dyn_non_null[di] = true;
                    dyn_num_slots.retain(|&(d, _)| d != di);
                    continue;
                }
                let src = vstack.pop()?;
                if let Some(dst_g) = int_reg_gpr(s) {
                    unalias_gpr(&mut a, &mut vstack, dst_g)?;
                    match src {
                        VSlot::Gpr(g, IntRange::I32) => {
                            if g != dst_g {
                                a.mov_rr(dst_g, g);
                            }
                        }
                        VSlot::Gpr(g, _) => a.movsxd_rr(dst_g, g),
                        VSlot::Num(x) => {
                            a.cvttsd2si32(dst_g, x);
                            a.movsxd_rr(dst_g, dst_g);
                        }
                        _ => return None,
                    }
                } else {
                    let dst = num_xmm(s)?;
                    let excl: &[Xmm] = match src {
                        VSlot::Num(x) => &[x],
                        _ => &[],
                    };
                    unalias_xmm(&mut a, &mut vstack, dst, excl)?;
                    match src {
                        VSlot::Num(x) => {
                            if x != dst {
                                a.movsd_xx(dst, x);
                            }
                        }
                        VSlot::Gpr(g, _) => a.cvtsi2sd64(dst, g),
                        _ => return None,
                    }
                }
            }

            Op::IncReg { slot, .. } | Op::DecReg { slot, .. } => {
                if let Some(dst_g) = int_reg_gpr(slot) {
                    unalias_gpr(&mut a, &mut vstack, dst_g)?;
                    if matches!(op, Op::IncReg { .. }) {
                        a.add_r_imm32(dst_g, 1);
                    } else {
                        a.sub_r_imm32(dst_g, 1);
                    }
                } else {
                    let dst = num_xmm(slot)?;
                    unalias_xmm(&mut a, &mut vstack, dst, &[])?;
                    if matches!(op, Op::IncReg { .. }) {
                        a.addsd_x_label(dst, c_one);
                    } else {
                        a.movsd_x_label(XMM_TMP1, c_one);
                        a.subsd_xx(dst, XMM_TMP1);
                    }
                }
            }

            // ---- Fused comparisons ----
            Op::CmpRR { a: ra, b: rb } => {
                let Op::JumpIfNotCmp { cmp, target } = proto.ops[pc + 3] else { return None };
                let tgt = get_branch_label(&mut a, &mut cold, &pc_labels, &mut exit_labels, target as usize, &vstack);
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
                    (None, None) => {
                        emit_opt_jncmp(&mut a, cmp, num_xmm(ra)?, num_xmm(rb)?, tgt);
                    }
                }
            }
            Op::CmpRI { a: ra, imm } => {
                let Op::JumpIfNotCmp { cmp, target } = proto.ops[pc + 3] else { return None };
                let tgt = get_branch_label(&mut a, &mut cold, &pc_labels, &mut exit_labels, target as usize, &vstack);
                if let Some(ga) = int_reg_gpr(ra) {
                    a.cmp_r_imm32(ga, imm);
                    emit_int_jncmp(&mut a, cmp, tgt);
                } else {
                    let xa = num_xmm(ra)?;
                    let c = a.const_f64(imm as f64);
                    a.movsd_x_label(XMM_TMP1, c);
                    emit_opt_jncmp(&mut a, cmp, xa, XMM_TMP1, tgt);
                }
            }
            Op::CmpRK { a: ra, k } => {
                let Op::JumpIfNotCmp { cmp, target } = proto.ops[pc + 3] else { return None };
                let Some(Value::Number(v)) = proto.consts.get(k as usize) else { return None };
                let tgt = get_branch_label(&mut a, &mut cold, &pc_labels, &mut exit_labels, target as usize, &vstack);
                if let Some(ga) = int_reg_gpr(ra) {
                    if let Some(imm32) = exact_i32_from_f64(*v) {
                        a.cmp_r_imm32(ga, imm32);
                        emit_int_jncmp(&mut a, cmp, tgt);
                    } else {
                        a.cvtsi2sd64(XMM_TMP2, ga);
                        let c = a.const_f64(*v);
                        a.movsd_x_label(XMM_TMP1, c);
                        emit_opt_jncmp(&mut a, cmp, XMM_TMP2, XMM_TMP1, tgt);
                    }
                } else {
                    let xa = num_xmm(ra)?;
                    let c = a.const_f64(*v);
                    a.movsd_x_label(XMM_TMP1, c);
                    emit_opt_jncmp(&mut a, cmp, xa, XMM_TMP1, tgt);
                }
            }
            Op::CmpTR { b: rb } => {
                let Op::JumpIfNotCmp { cmp, target } = proto.ops[pc + 2] else { return None };
                let sa = vstack.pop()?;
                let tgt = get_branch_label(&mut a, &mut cold, &pc_labels, &mut exit_labels, target as usize, &vstack);
                match (sa, int_reg_gpr(rb)) {
                    (VSlot::Gpr(ga, _), Some(gb)) => {
                        a.cmp_rr(ga, gb);
                        emit_int_jncmp(&mut a, cmp, tgt);
                    }
                    (_, Some(gb)) => {
                        let xa = emit_slot_to_xmm(&mut a, sa, XMM_TMP1)?;
                        a.cvtsi2sd64(XMM_TMP2, gb);
                        emit_opt_jncmp(&mut a, cmp, xa, XMM_TMP2, tgt);
                    }
                    (_, None) => {
                        let xa = emit_slot_to_xmm(&mut a, sa, XMM_TMP1)?;
                        let xb = num_xmm(rb)?;
                        emit_opt_jncmp(&mut a, cmp, xa, xb, tgt);
                    }
                }
            }
            Op::CmpTI { imm } => {
                let Op::JumpIfNotCmp { cmp, target } = proto.ops[pc + 2] else { return None };
                let sa = vstack.pop()?;
                let tgt = get_branch_label(&mut a, &mut cold, &pc_labels, &mut exit_labels, target as usize, &vstack);
                if let VSlot::Gpr(ga, _) = sa {
                    a.cmp_r_imm32(ga, imm);
                    emit_int_jncmp(&mut a, cmp, tgt);
                } else {
                    let xa = emit_slot_to_xmm(&mut a, sa, XMM_TMP2)?;
                    let c = a.const_f64(imm as f64);
                    a.movsd_x_label(XMM_TMP1, c);
                    emit_opt_jncmp(&mut a, cmp, xa, XMM_TMP1, tgt);
                }
            }
            Op::CmpTK { k } => {
                let Op::JumpIfNotCmp { cmp, target } = proto.ops[pc + 2] else { return None };
                let Some(Value::Number(v)) = proto.consts.get(k as usize) else { return None };
                let sa = vstack.pop()?;
                let tgt = get_branch_label(&mut a, &mut cold, &pc_labels, &mut exit_labels, target as usize, &vstack);
                if let VSlot::Gpr(ga, _) = sa {
                    if let Some(imm32) = exact_i32_from_f64(*v) {
                        a.cmp_r_imm32(ga, imm32);
                        emit_int_jncmp(&mut a, cmp, tgt);
                        continue;
                    }
                }
                let xa = emit_slot_to_xmm(&mut a, sa, XMM_TMP2)?;
                let c = a.const_f64(*v);
                a.movsd_x_label(XMM_TMP1, c);
                emit_opt_jncmp(&mut a, cmp, xa, XMM_TMP1, tgt);
            }
            Op::JumpIfNotCmp { cmp, target } => {
                let sb = vstack.pop()?;
                let sa = vstack.pop()?;
                let tgt = get_branch_label(&mut a, &mut cold, &pc_labels, &mut exit_labels, target as usize, &vstack);
                match (sa, sb) {
                    (VSlot::Gpr(ga, _), VSlot::Gpr(gb, _)) => {
                        a.cmp_rr(ga, gb);
                        emit_int_jncmp(&mut a, cmp, tgt);
                    }
                    _ => {
                        let xa = emit_slot_to_xmm(&mut a, sa, XMM_TMP1)?;
                        let xb = emit_slot_to_xmm(&mut a, sb, XMM_TMP2)?;
                        emit_opt_jncmp(&mut a, cmp, xa, xb, tgt);
                    }
                }
            }

            // ---- Fused arithmetic ----
            Op::ArithRR { a: ra, .. } | Op::ArithRI { a: ra, .. } | Op::ArithRK { a: ra, .. } => {
                let arith_op = proto.ops[pc + 3];
                let lhs = if let Some(ga) = int_reg_gpr(ra) {
                    ArithOperand::Gpr(ga, IntRange::I32)
                } else {
                    ArithOperand::Xmm(num_xmm(ra)?)
                };
                let rhs = match op {
                    Op::ArithRR { b, .. } => {
                        if let Some(gb) = int_reg_gpr(b) {
                            ArithOperand::Gpr(gb, IntRange::I32)
                        } else {
                            ArithOperand::Xmm(num_xmm(b)?)
                        }
                    }
                    Op::ArithRI { imm, .. } => ArithOperand::Imm(imm),
                    Op::ArithRK { k, .. } => {
                        let Some(Value::Number(v)) = proto.consts.get(k as usize) else { return None };
                        if let Some(imm) = exact_i32_from_f64(*v) {
                            ArithOperand::Imm(imm)
                        } else if let Some(hc) = hoisted_consts.iter().find(|c| c.bits == v.to_bits()) {
                            ArithOperand::Xmm(hc.xmm)
                        } else {
                            ArithOperand::F64(*v)
                        }
                    }
                    _ => unreachable!(),
                };
                let store_slot = match proto.ops.get(pc + 4) {
                    Some(&Op::SetReg(d) | &Op::SetRegChecked { slot: d, .. }) => Some(d),
                    _ => None,
                };
                emit_unified_arith(
                    &mut a,
                    &mut cold,
                    &mut vstack,
                    allow_int_slots,
                    arith_op,
                    lhs,
                    rhs,
                    store_slot,
                    &num_map,
                    &int_regs,
                    &unalias_gpr,
                    &next_num_xmm,
                    &next_vstack_gpr,
                )?;
            }

            Op::ArithTR { .. } | Op::ArithTI { .. } | Op::ArithTK { .. } => {
                let arith_op = proto.ops[pc + 2];
                let store_slot = match proto.ops.get(pc + 3) {
                    Some(&Op::SetReg(d) | &Op::SetRegChecked { slot: d, .. }) => Some(d),
                    _ => None,
                };
                let sa = vstack.pop()?;
                if let (Op::ArithTR { b }, Op::Add, None, VSlot::StrConst(ci)) = (op, arith_op, store_slot, sa) {
                    let mut deopt_vs = vstack.clone();
                    deopt_vs.push(sa);
                    let deopt = make_deopt(&mut a, &mut cold, pc, &deopt_vs);
                    if let Some(gb) = int_reg_gpr(b) {
                        a.test_rr(gb, gb);
                        a.jcc(Cond::S, deopt);
                        vstack.push(VSlot::PrefixU32(ci, gb));
                        continue;
                    }
                    let xb = num_xmm(b)?;
                    let dst_g = next_vstack_gpr(&vstack)?;
                    // Reject negative numbers and `-0.0` (sign bit 63 == 1).
                    a.movq_rx(Reg::Rax, xb);
                    a.test_rr(Reg::Rax, Reg::Rax);
                    a.jcc(Cond::S, deopt);
                    a.cvttsd2si64(Reg::Rax, xb);
                    a.cvtsi2sd64(XMM_TMP1, Reg::Rax);
                    a.ucomisd_xx(xb, XMM_TMP1);
                    a.jcc(Cond::P, deopt);
                    a.jcc(Cond::Ne, deopt);
                    a.mov_rr(Reg::Rcx, Reg::Rax);
                    a.shr_r_imm8(Reg::Rcx, 32);
                    a.test_rr(Reg::Rcx, Reg::Rcx);
                    a.jcc(Cond::Ne, deopt);
                    a.mov32_rr(dst_g, Reg::Rax);
                    vstack.push(VSlot::PrefixU32(ci, dst_g));
                    continue;
                }
                let lhs = match sa {
                    VSlot::Gpr(ga, r) => ArithOperand::Gpr(ga, r),
                    VSlot::Num(xa) => ArithOperand::Xmm(xa),
                    _ => return None,
                };
                let rhs = match op {
                    Op::ArithTR { b } => {
                        if let Some(gb) = int_reg_gpr(b) {
                            ArithOperand::Gpr(gb, IntRange::I32)
                        } else {
                            ArithOperand::Xmm(num_xmm(b)?)
                        }
                    }
                    Op::ArithTI { imm } => ArithOperand::Imm(imm),
                    Op::ArithTK { k } => {
                        let Some(Value::Number(v)) = proto.consts.get(k as usize) else { return None };
                        if let Some(imm) = exact_i32_from_f64(*v) {
                            ArithOperand::Imm(imm)
                        } else if let Some(hc) = hoisted_consts.iter().find(|c| c.bits == v.to_bits()) {
                            ArithOperand::Xmm(hc.xmm)
                        } else {
                            ArithOperand::F64(*v)
                        }
                    }
                    _ => unreachable!(),
                };
                emit_unified_arith(
                    &mut a,
                    &mut cold,
                    &mut vstack,
                    allow_int_slots,
                    arith_op,
                    lhs,
                    rhs,
                    store_slot,
                    &num_map,
                    &int_regs,
                    &unalias_gpr,
                    &next_num_xmm,
                    &next_vstack_gpr,
                )?;
            }

            // ---- Stack binary & unary arithmetic ----
            Op::Add | Op::Sub | Op::Mul | Op::Div | Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr | Op::UShr => {
                let sb = vstack.pop()?;
                let sa = vstack.pop()?;
                if matches!(op, Op::Add) {
                    if let (VSlot::StrReg(s), VSlot::PrefixU32(ci, key_g)) = (sa, sb) {
                        vstack.push(VSlot::StrAppend(s, ci, key_g, pc));
                        continue;
                    }
                    if let (VSlot::StrConst(ci), VSlot::Gpr(gb, IntRange::U32)) = (sa, sb) {
                        vstack.push(VSlot::PrefixU32(ci, gb));
                        continue;
                    }
                    if let (VSlot::StrConst(ci), VSlot::Gpr(gb, IntRange::I32)) = (sa, sb) {
                        let mut deopt_vs = vstack.clone();
                        deopt_vs.push(sa);
                        deopt_vs.push(sb);
                        let deopt = make_deopt(&mut a, &mut cold, pc, &deopt_vs);
                        a.test_rr(gb, gb);
                        a.jcc(Cond::S, deopt);
                        vstack.push(VSlot::PrefixU32(ci, gb));
                        continue;
                    }
                    if let (VSlot::StrConst(ci), VSlot::Num(xb)) = (sa, sb) {
                        let dst_g = next_vstack_gpr(&vstack)?;
                        let mut deopt_vs = vstack.clone();
                        deopt_vs.push(sa);
                        deopt_vs.push(sb);
                        let deopt = make_deopt(&mut a, &mut cold, pc, &deopt_vs);
                        // Reject negative numbers and `-0.0` (sign bit 63 == 1).
                        a.movq_rx(Reg::Rax, xb);
                        a.test_rr(Reg::Rax, Reg::Rax);
                        a.jcc(Cond::S, deopt);
                        a.cvttsd2si64(Reg::Rax, xb);
                        a.cvtsi2sd64(XMM_TMP1, Reg::Rax);
                        a.ucomisd_xx(xb, XMM_TMP1);
                        a.jcc(Cond::P, deopt);
                        a.jcc(Cond::Ne, deopt);
                        a.mov_rr(Reg::Rcx, Reg::Rax);
                        a.shr_r_imm8(Reg::Rcx, 32);
                        a.test_rr(Reg::Rcx, Reg::Rcx);
                        a.jcc(Cond::Ne, deopt);
                        a.mov32_rr(dst_g, Reg::Rax);
                        vstack.push(VSlot::PrefixU32(ci, dst_g));
                        continue;
                    }
                }
                let lhs = match sa {
                    VSlot::Gpr(ga, r) => ArithOperand::Gpr(ga, r),
                    VSlot::Num(xa) => ArithOperand::Xmm(xa),
                    _ => return None,
                };
                let rhs = match sb {
                    VSlot::Gpr(gb, r) => ArithOperand::Gpr(gb, r),
                    VSlot::Num(xb) => ArithOperand::Xmm(xb),
                    _ => return None,
                };
                let direct_store: Option<(u16, Xmm)> = if allow_int_slots
                    && matches!(op, Op::Add | Op::Sub | Op::Mul | Op::Div)
                {
                    active.get(active_idx + 1).and_then(|&np| {
                        if is_jump_target[active_idx + 1] {
                            return None;
                        }
                        if let Op::SetReg(dst_s) = proto.ops[np] {
                            let dst_x = num_xmm(dst_s)?;
                            if !vstack.iter().any(|sl| matches!(sl, VSlot::Num(vx) if *vx == dst_x)) {
                                return Some((dst_s, dst_x));
                            }
                        }
                        None
                    })
                } else {
                    None
                };
                emit_unified_arith(
                    &mut a,
                    &mut cold,
                    &mut vstack,
                    allow_int_slots,
                    op,
                    lhs,
                    rhs,
                    direct_store.map(|(s, _)| s),
                    &num_map,
                    &int_regs,
                    &unalias_gpr,
                    &next_num_xmm,
                    &next_vstack_gpr,
                )?;
                if let Some((_, dst_x)) = direct_store {
                    vstack.push(VSlot::Num(dst_x));
                }
            }

            Op::Mod => {
                let sb = vstack.pop()?;
                let sa = vstack.pop()?;
                if allow_int_slots {
                    if let (VSlot::Gpr(ga, IntRange::I32 | IntRange::U32), VSlot::Gpr(gb, IntRange::I32 | IntRange::U32)) = (sa, sb) {
                        if let Some(dst_g) = next_vstack_gpr(&vstack) {
                            let mut deopt_vs = vstack.clone();
                            deopt_vs.push(sa);
                            deopt_vs.push(sb);
                            let deopt = make_deopt(&mut a, &mut cold, pc, &deopt_vs);
                            a.test32_rr(ga, ga);
                            a.jcc(Cond::S, deopt);
                            a.test32_rr(gb, gb);
                            a.jcc(Cond::Le, deopt);
                            a.mov32_rr(Reg::Rcx, gb);
                            a.mov32_rr(Reg::Rax, ga);
                            a.xor32_rr(Reg::Rdx, Reg::Rdx);
                            a.div32_r(Reg::Rcx);
                            if dst_g != Reg::Rdx {
                                a.mov32_rr(dst_g, Reg::Rdx);
                            }
                            vstack.push(VSlot::Gpr(dst_g, IntRange::U32));
                            continue;
                        }
                    }
                }
                // General f64 `%`: preserve caller-saved XMMs/GPRs across `jit_js_mod`.
                let (save_xmms, save_gprs) = collect_call_saves(&num_map, &global_nums, &promoted_props, &hoisted_consts, &vstack);
                let xa_src = emit_slot_to_xmm(&mut a, sa, XMM_TMP1)?;
                let xb_src = emit_slot_to_xmm(&mut a, sb, XMM_TMP2)?;
                a.movsd_xx(XMM_TMP1, xa_src);
                a.movsd_xx(XMM_TMP2, xb_src);
                emit_save_for_c_call(&mut a, &save_xmms, &save_gprs);
                a.movsd_xx(Xmm::Xmm0, XMM_TMP1);
                a.movsd_xx(Xmm::Xmm1, XMM_TMP2);
                a.mov_r_imm64(Reg::Rax, jit_js_mod as *const () as usize as u64);
                a.call_r(Reg::Rax);
                a.movsd_mx(Mem::Base(Reg::Rsp, CALL_OUT_OFF), Xmm::Xmm0);
                emit_restore_after_c_call(&mut a, &save_xmms, &save_gprs);
                let dst = next_num_xmm(&vstack)?;
                a.movsd_xm(dst, Mem::Base(Reg::Rsp, CALL_OUT_OFF));
                vstack.push(VSlot::Num(dst));
            }

            Op::Eq | Op::Ne | Op::StrictEq | Op::StrictNe | Op::Lt | Op::Gt | Op::Le | Op::Ge => {
                let sb = vstack.pop()?;
                let sa = vstack.pop()?;
                let dst_g = next_vstack_gpr(&vstack)?;
                match (sa, sb) {
                    (VSlot::Bool(ga), VSlot::Bool(gb)) if matches!(op, Op::Eq | Op::StrictEq | Op::Ne | Op::StrictNe) => {
                        a.cmp32_rr(ga, gb);
                        a.xor32_rr(Reg::Rax, Reg::Rax);
                        a.setcc(if matches!(op, Op::Eq | Op::StrictEq) { Cond::E } else { Cond::Ne }, Reg::Rax);
                        a.mov32_rr(dst_g, Reg::Rax);
                    }
                    (VSlot::Gpr(ga, _), VSlot::Gpr(gb, _)) => {
                        a.cmp_rr(ga, gb);
                        a.xor32_rr(Reg::Rax, Reg::Rax);
                        let cc = match op {
                            Op::Lt => Cond::L,
                            Op::Le => Cond::Le,
                            Op::Gt => Cond::G,
                            Op::Ge => Cond::Ge,
                            Op::Eq | Op::StrictEq => Cond::E,
                            Op::Ne | Op::StrictNe => Cond::Ne,
                            _ => unreachable!(),
                        };
                        a.setcc(cc, Reg::Rax);
                        a.mov32_rr(dst_g, Reg::Rax);
                    }
                    _ => {
                        let xa = emit_slot_to_xmm(&mut a, sa, XMM_TMP1)?;
                        let xb = emit_slot_to_xmm(&mut a, sb, XMM_TMP2)?;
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
                        a.xor32_rr(dst_g, dst_g);
                        a.jmp(done);
                        a.bind(is_true);
                        a.mov_r_imm32(dst_g, 1);
                        a.bind(done);
                    }
                }
                vstack.push(VSlot::Bool(dst_g));
            }

            Op::JumpIfFalse(t) => {
                let cond = vstack.pop()?;
                let tgt = get_branch_label(&mut a, &mut cold, &pc_labels, &mut exit_labels, t as usize, &vstack);
                match cond {
                    VSlot::Bool(g) => {
                        a.test32_rr(g, g);
                        a.jcc(Cond::E, tgt);
                    }
                    VSlot::Gpr(g, _) => {
                        a.test_rr(g, g);
                        a.jcc(Cond::E, tgt);
                    }
                    VSlot::Num(x) => {
                        a.xorpd_xx(XMM_TMP1, XMM_TMP1);
                        a.ucomisd_xx(x, XMM_TMP1);
                        a.jcc(Cond::P, tgt);
                        a.jcc(Cond::E, tgt);
                    }
                    _ => return None,
                }
            }

            Op::JumpIfTrue(t) => {
                let cond = vstack.pop()?;
                let tgt = get_branch_label(&mut a, &mut cold, &pc_labels, &mut exit_labels, t as usize, &vstack);
                match cond {
                    VSlot::Bool(g) => {
                        a.test32_rr(g, g);
                        a.jcc(Cond::Ne, tgt);
                    }
                    VSlot::Gpr(g, _) => {
                        a.test_rr(g, g);
                        a.jcc(Cond::Ne, tgt);
                    }
                    VSlot::Num(x) => {
                        let skip = a.label();
                        a.xorpd_xx(XMM_TMP1, XMM_TMP1);
                        a.ucomisd_xx(x, XMM_TMP1);
                        a.jcc(Cond::P, skip);
                        a.jcc(Cond::Ne, tgt);
                        a.bind(skip);
                    }
                    _ => return None,
                }
            }

            Op::Neg => {
                let top = vstack.pop()?;
                let dst = next_num_xmm(&vstack)?;
                match top {
                    VSlot::Num(xa) => {
                        a.movsd_xx(dst, xa);
                        a.xorpd_x_label(dst, c_neg_mask);
                    }
                    VSlot::Gpr(ga, _) => {
                        a.cvtsi2sd64(dst, ga);
                        a.xorpd_x_label(dst, c_neg_mask);
                    }
                    _ => return None,
                }
                vstack.push(VSlot::Num(dst));
            }
            Op::Inc => {
                let top = vstack.pop()?;
                match top {
                    VSlot::Gpr(ga, IntRange::I32 | IntRange::U32) if allow_int_slots => {
                        if let Some(dst_g) = next_vstack_gpr(&vstack) {
                            a.mov_rr(dst_g, ga);
                            a.add_r_imm32(dst_g, 1);
                            vstack.push(VSlot::Gpr(dst_g, IntRange::Safe48));
                            continue;
                        }
                    }
                    _ => {}
                }
                let dst = next_num_xmm(&vstack)?;
                match top {
                    VSlot::Num(xa) => a.movsd_xx(dst, xa),
                    VSlot::Gpr(ga, _) => a.cvtsi2sd64(dst, ga),
                    _ => return None,
                }
                a.addsd_x_label(dst, c_one);
                vstack.push(VSlot::Num(dst));
            }
            Op::Dec => {
                let top = vstack.pop()?;
                match top {
                    VSlot::Gpr(ga, IntRange::I32 | IntRange::U32) if allow_int_slots => {
                        if let Some(dst_g) = next_vstack_gpr(&vstack) {
                            a.mov_rr(dst_g, ga);
                            a.sub_r_imm32(dst_g, 1);
                            vstack.push(VSlot::Gpr(dst_g, IntRange::Safe48));
                            continue;
                        }
                    }
                    _ => {}
                }
                let dst = next_num_xmm(&vstack)?;
                match top {
                    VSlot::Num(xa) => a.movsd_xx(dst, xa),
                    VSlot::Gpr(ga, _) => a.cvtsi2sd64(dst, ga),
                    _ => return None,
                }
                a.movsd_x_label(XMM_TMP1, c_one);
                a.subsd_xx(dst, XMM_TMP1);
                vstack.push(VSlot::Num(dst));
            }
            Op::BitNot => {
                let top = vstack.pop()?;
                match top {
                    VSlot::Gpr(ga, _) => {
                        a.mov32_rr(Reg::Rax, ga);
                        a.not32_r(Reg::Rax);
                        if allow_int_slots {
                            if let Some(dst_g) = next_vstack_gpr(&vstack) {
                                a.movsxd_rr(dst_g, Reg::Rax);
                                vstack.push(VSlot::Gpr(dst_g, IntRange::I32));
                                continue;
                            }
                        }
                        let dst = next_num_xmm(&vstack)?;
                        a.cvtsi2sd32(dst, Reg::Rax);
                        vstack.push(VSlot::Num(dst));
                    }
                    VSlot::Num(xa) => {
                        emit_opt_to_int32(&mut a, &mut cold, Reg::Rax, xa);
                        a.not32_r(Reg::Rax);
                        if allow_int_slots {
                            if let Some(dst_g) = next_vstack_gpr(&vstack) {
                                a.movsxd_rr(dst_g, Reg::Rax);
                                vstack.push(VSlot::Gpr(dst_g, IntRange::I32));
                                continue;
                            }
                        }
                        let dst = next_num_xmm(&vstack)?;
                        a.cvtsi2sd32(dst, Reg::Rax);
                        vstack.push(VSlot::Num(dst));
                    }
                    _ => return None,
                }
            }

            // ---- Hoisted & Dynamic property reads & writes ----
            Op::GetRegProp { slot, name: ic } | Op::GetRegCheckedProp { slot, aux: ic } => {
                let real_ic = if matches!(op, Op::GetRegCheckedProp { .. }) {
                    proto.aux[ic as usize + 1]
                } else {
                    ic
                };
                if let Some(di) = dyn_reg_idx(slot) {
                    let dr = dyn_obj_regs[di];
                    let pslot = *resolved_ic_slots.get(&real_ic)? as i32;
                    let dst = next_num_xmm(&vstack)?;
                    let all_wd = matches!(
                        hoisted[dr.arr_hi].kind,
                        HoistKind::DenseArrayOfObjs { all_writable_data: true, .. }
                    );
                    let pre_verified = matches!(
                        hoisted[dr.arr_hi].kind,
                        HoistKind::DenseArrayOfObjs { verified_num_mask, .. }
                            if (pslot as u32) < 64 && (verified_num_mask & (1u64 << pslot)) != 0
                    );
                    let need_nn = !dyn_non_null[di];
                    let need_tag = !pre_verified && !dyn_num_slots.contains(&(di, pslot));
                    if need_nn || need_tag {
                        let deopt = make_deopt(&mut a, &mut cold, pc, &vstack);
                        if need_nn {
                            a.test_rr(dr.gpr_vals, dr.gpr_vals);
                            a.jcc(Cond::E, deopt);
                            dyn_non_null[di] = true;
                        }
                        if need_tag {
                            let poff = pslot * layout.prop_size + layout.prop_slot;
                            if !all_wd {
                                a.cmp_m8_imm8(Mem::Base(dr.gpr_vals, poff + layout.slot_tag_off), layout.slot_tag_data);
                                a.jcc(Cond::Ne, deopt);
                            }
                            let voff = poff + layout.slot_data_val_off;
                            a.cmp_m8_imm8(Mem::Base(dr.gpr_vals, voff + VAL_OFF_TAG), TAG_NUMBER);
                            a.jcc(Cond::Ne, deopt);
                            dyn_num_slots.push((di, pslot));
                        }
                    }
                    let voff = pslot * layout.prop_size + layout.prop_slot + layout.slot_data_val_off;
                    a.movsd_xm(dst, Mem::Base(dr.gpr_vals, voff + VAL_OFF_NUM));
                    vstack.push(VSlot::Num(dst));
                    continue;
                }
                let hi = hoist_idx(slot)?;
                if allow_int_slots {
                    if let Some(gpr_len) = hoisted_length_gpr(proto, &hoisted[hi], real_ic) {
                        vstack.push(VSlot::Gpr(gpr_len, IntRange::U32));
                        continue;
                    }
                    if let HoistKind::DenseArrayPush { gpr_obj, cached, .. } = hoisted[hi].kind {
                        if proto.ics.get(real_ic as usize).is_some_and(|e| e.name == atoms::LENGTH) {
                            if let Some(vg) = next_vstack_gpr(&vstack) {
                                if let Some((_, gpr_len, _)) = cached {
                                    a.mov32_rr(vg, gpr_len);
                                } else {
                                    let arr_len_off = layout.obj_kind + layout.kind_array_off + layout.arr_len;
                                    a.mov32_rm(vg, Mem::Base(gpr_obj, arr_len_off));
                                }
                                vstack.push(VSlot::Gpr(vg, IntRange::U32));
                                continue;
                            }
                        }
                    }
                }
                if let Some(&pslot) = resolved_ic_slots.get(&real_ic) {
                    if let Some(pp) = promoted_props.iter().find(|p| p.hoist_idx == hi && p.slot == pslot) {
                        let dst = next_num_xmm(&vstack)?;
                        a.movsd_xx(dst, pp.xmm);
                        vstack.push(VSlot::Num(dst));
                        continue;
                    }
                }
                let dst = next_num_xmm(&vstack)?;
                let deopt = make_deopt(&mut a, &mut cold, pc, &vstack);
                emit_hoisted_prop_read(&mut a, layout, proto, &resolved_ic_slots, &hoisted[hi], real_ic, dst, deopt)?;
                vstack.push(VSlot::Num(dst));
            }

            Op::GetMethod(ic) => {
                let VSlot::Obj(hi) = vstack.pop()? else { return None };
                let atom = proto.ics.get(ic as usize)?.name;
                let mname = rt.interner.get(atom).to_string();
                let fn_slot = match hoisted[hi].kind {
                    HoistKind::DenseArrayPush { push, pop, .. } => match mname.as_str() {
                        "push" if push.is_some() => VSlot::PushFn(hi),
                        "pop" if pop.is_some() => VSlot::PopFn(hi),
                        _ => return None,
                    },
                    HoistKind::AsciiStr { .. } if mname == "charCodeAt" => VSlot::CharCodeAtFn(hi),
                    HoistKind::ShapedObj { has_own, .. } => {
                        if let Some(mi) = inlined_methods.iter().position(|m| m.recv_hi == hi && m.atom == atom) {
                            VSlot::JsMethodFn(hi, mi)
                        } else if has_own.is_some() && mname == "hasOwnProperty" {
                            VSlot::HasOwnFn(hi)
                        } else {
                            return None;
                        }
                    }
                    HoistKind::MathObj { methods, .. } => {
                        let mop = MathOp::from_name(&mname)?;
                        methods[mop as usize]?;
                        VSlot::MathFn(hi, mop)
                    }
                    HoistKind::MapOps { methods, .. } => {
                        let mop = MapOp::from_name(&mname)?;
                        methods[mop as usize]?;
                        VSlot::MapFn(hi, mop)
                    }
                    HoistKind::SetOps { methods, .. } => {
                        let sop = SetOp::from_name(&mname)?;
                        methods[sop as usize]?;
                        VSlot::SetFn(hi, sop)
                    }
                    _ => return None,
                };
                vstack.push(fn_slot);
                vstack.push(VSlot::Obj(hi));
            }

            Op::Call(0) => {
                let pre_call_vstack = vstack.clone();
                let this_slot = vstack.pop()?;
                let fn_slot = vstack.pop()?;
                match (fn_slot, this_slot) {
                    (VSlot::Obj(hi), VSlot::Undef) => {
                        let HoistKind::UpvalClosure { inc_mode, gpr_slot, .. } = hoisted[hi].kind else {
                            return None;
                        };
                        let dst = next_num_xmm(&vstack)?;
                        a.movsd_xm(dst, Mem::Base(gpr_slot, VAL_OFF_NUM));
                        match inc_mode {
                            Some(true) => {
                                a.addsd_x_label(dst, c_one);
                                a.movsd_mx(Mem::Base(gpr_slot, VAL_OFF_NUM), dst);
                            }
                            Some(false) => {
                                a.movsd_x_label(XMM_TMP1, c_one);
                                a.subsd_xx(dst, XMM_TMP1);
                                a.movsd_mx(Mem::Base(gpr_slot, VAL_OFF_NUM), dst);
                            }
                            None => {}
                        }
                        vstack.push(VSlot::Num(dst));
                    }
                    (VSlot::GlobalFn(gi), VSlot::Undef) => {
                        emit_inlined_global_fn(
                            &mut a,
                            &mut cold,
                            &mut vstack,
                            &global_fns[gi].proto,
                            &[],
                            0,
                            &global_nums,
                            &global_fns,
                            c_one,
                            c_neg_mask,
                        )?;
                    }
                    (VSlot::JsMethodFn(hi_fn, mi), VSlot::Obj(hi_this)) if hi_fn == hi_this => {
                        emit_inlined_method(
                            &mut a,
                            &mut cold,
                            &mut vstack,
                            layout,
                            hi_this,
                            &inlined_methods[mi].proto,
                            &[],
                            0,
                            &hoisted,
                            &method_prop_slots,
                            &inlined_methods,
                            c_one,
                            c_neg_mask,
                        )?;
                    }
                    (VSlot::PopFn(hi_fn), VSlot::Obj(hi_this)) if hi_fn == hi_this => {
                        let deopt = make_deopt(&mut a, &mut cold, pc, &pre_call_vstack);
                        let HoistKind::DenseArrayPush { gpr_obj, .. } = hoisted[hi_this].kind else { return None };
                        let arr_base = layout.obj_kind + layout.kind_array_off;
                        let elems_base = arr_base + layout.arr_elems;
                        let dst = next_num_xmm(&vstack)?;
                        a.mov_rm(Reg::Rax, Mem::Base(gpr_obj, elems_base + layout.vec_len));
                        a.test_rr(Reg::Rax, Reg::Rax);
                        a.jcc(Cond::E, deopt);
                        a.sub_r_imm32(Reg::Rax, 1);
                        a.mov_rm(Reg::Rcx, Mem::Base(gpr_obj, elems_base + layout.vec_ptr));
                        a.mov_rr(Reg::R8, Reg::Rax);
                        a.shl_r_imm8(Reg::R8, 4);
                        a.add_rr(Reg::R8, Reg::Rcx);
                        a.cmp_m8_imm8(Mem::Base(Reg::R8, VAL_OFF_TAG), TAG_NUMBER);
                        a.jcc(Cond::Ne, deopt);
                        a.movsd_xm(dst, Mem::Base(Reg::R8, VAL_OFF_NUM));
                        a.mov_mr(Mem::Base(gpr_obj, elems_base + layout.vec_len), Reg::Rax);
                        a.mov32_mr(Mem::Base(gpr_obj, arr_base + layout.arr_len), Reg::Rax);
                        vstack.push(VSlot::Num(dst));
                    }
                    (VSlot::CharCodeAtFn(hi_fn), VSlot::Obj(hi_this)) if hi_fn == hi_this => {
                        let HoistKind::AsciiStr { gpr_units, gpr_len, .. } = hoisted[hi_this].kind else { return None };
                        let dst = next_num_xmm(&vstack)?;
                        let oob = a.label();
                        let done = a.label();
                        a.test_rr(gpr_len, gpr_len);
                        a.jcc(Cond::E, oob);
                        a.movzx_r_m16(Reg::Rax, Mem::Base(gpr_units, 0));
                        a.cvtsi2sd32(dst, Reg::Rax);
                        a.jmp(done);
                        a.bind(oob);
                        a.movsd_x_label(dst, c_nan);
                        a.bind(done);
                        vstack.push(VSlot::Num(dst));
                    }
                    _ => return None,
                }
            }

            Op::Call(1) => {
                let pre_call_vstack = vstack.clone();
                let arg0 = vstack.pop()?;
                let this_slot = vstack.pop()?;
                let fn_slot = vstack.pop()?;
                if let (VSlot::GlobalFn(gi), VSlot::Undef) = (fn_slot, this_slot) {
                    emit_inlined_global_fn(
                        &mut a,
                        &mut cold,
                        &mut vstack,
                        &global_fns[gi].proto,
                        &[arg0],
                        0,
                        &global_nums,
                        &global_fns,
                        c_one,
                        c_neg_mask,
                    )?;
                    continue;
                }
                let VSlot::Obj(hi_this) = this_slot else { return None };
                if let VSlot::JsMethodFn(hi_fn, mi) = fn_slot {
                    if hi_fn != hi_this {
                        return None;
                    }
                    emit_inlined_method(
                        &mut a,
                        &mut cold,
                        &mut vstack,
                        layout,
                        hi_this,
                        &inlined_methods[mi].proto,
                        &[arg0],
                        0,
                        &hoisted,
                        &method_prop_slots,
                        &inlined_methods,
                        c_one,
                        c_neg_mask,
                    )?;
                    continue;
                }
                match fn_slot {
                    VSlot::PushFn(hi_fn) if hi_fn == hi_this => {
                        let deopt = make_deopt(&mut a, &mut cold, pc, &pre_call_vstack);
                        let HoistKind::DenseArrayPush { gpr_obj, cached, .. } = hoisted[hi_this].kind else { return None };
                        let arr_base = layout.obj_kind + layout.kind_array_off;
                        let elems_base = arr_base + layout.arr_elems;
                        if let VSlot::PrefixU32(ci, key_g) = arg0 {
                            let (save_xmms, save_gprs) =
                                collect_call_saves(&num_map, &global_nums, &promoted_props, &hoisted_consts, &pre_call_vstack);
                            let pop_next = active.get(active_idx + 1).is_some_and(|&np| {
                                np == pc + 1 && matches!(proto.ops[np], Op::Pop) && !is_jump_target[active_idx + 1]
                            });
                            if let Some((prefix_hi, _)) = short_prefix_const_info(proto, ci) {
                                // Inline x64 fast path: pop recycled `Rc<StrInner>` from `STR_POOL`, format
                                // `short_latin1_prefix (1..=3 bytes) + u32 (0..=999_999)` directly into
                                // `Flat::Inline`, and push `Some(Value::String(rc))` into `ad.elems` with ZERO C-ABI calls!
                                let extra = extra_layout();
                                let plen = (prefix_hi >> 56) as usize;
                                let p0 = ((prefix_hi >> 32) & 0xFF) as u32;
                                let p1 = ((prefix_hi >> 40) & 0xFF) as u32;
                                let p2 = ((prefix_hi >> 48) & 0xFF) as u32;
                                let tbl_addr = DEC2_U16_PACKED.as_ptr() as usize as u64;
                                let slow_call = a.label();
                                let done_str = a.label();
                                let done = a.label();
                                let lt_10000 = a.label();
                                let is_6digits = a.label();
                                let lt_100 = a.label();
                                let is_3digits = a.label();
                                let is_1digit = a.label();

                                a.mov32_rr(Reg::R10, key_g);
                                a.cmp32_r_imm32(Reg::R10, 1_000_000);
                                a.jcc(Cond::Ae, slow_call);
                                // Verify array has capacity BEFORE popping from `STR_POOL`.
                                if let Some((_, gpr_len, gpr_cap)) = cached {
                                    if let Some(gc) = gpr_cap {
                                        a.cmp_rr(gpr_len, gc);
                                    } else {
                                        a.cmp_r_m64(gpr_len, Mem::Base(gpr_obj, elems_base + layout.vec_cap));
                                    }
                                    a.jcc(Cond::Ae, slow_call);
                                } else {
                                    a.mov_rm(Reg::Rax, Mem::Base(gpr_obj, elems_base + layout.vec_len));
                                    a.cmp_r_m64(Reg::Rax, Mem::Base(gpr_obj, elems_base + layout.vec_cap));
                                    a.jcc(Cond::Ae, slow_call);
                                }
                                // Pop 1 recycled inline `Rc<StrInner>` from thread-local `STR_POOL` into `R8`.
                                a.mov_rm(Reg::Rcx, Mem::Base(Reg::Rsp, STR_POOL_PTR_OFF));
                                a.mov_rm(Reg::Rax, Mem::Base(Reg::Rcx, layout.vec_len));
                                a.test_rr(Reg::Rax, Reg::Rax);
                                a.jcc(Cond::E, slow_call);
                                a.sub_r_imm32(Reg::Rax, 1);
                                a.mov_mr(Mem::Base(Reg::Rcx, layout.vec_len), Reg::Rax);
                                a.mov_rm(Reg::Rcx, Mem::Base(Reg::Rcx, layout.vec_ptr));
                                a.mov_rm(Reg::R8, Mem::Scaled(Reg::Rcx, Reg::Rax, 8, 0));

                                // Reset `hash = 0`, `nodes = 0`, and write UTF-16 prefix into `Flat::Inline` buffer.
                                a.mov_m64_imm32(Mem::Base(Reg::R8, extra.str_hash_off), 0);
                                a.mov_m32_imm32(Mem::Base(Reg::R8, extra.str_nodes_off), 0);
                                a.lea(Reg::Rcx, Mem::Base(Reg::R8, extra.str_inline_buf_off));
                                match plen {
                                    1 => {
                                        a.mov_m32_imm32(Mem::Base(Reg::Rcx, 0), p0);
                                    }
                                    2 => {
                                        a.mov_m32_imm32(Mem::Base(Reg::Rcx, 0), p0 | (p1 << 16));
                                    }
                                    3 => {
                                        a.mov_m32_imm32(Mem::Base(Reg::Rcx, 0), p0 | (p1 << 16));
                                        a.mov_m32_imm32(Mem::Base(Reg::Rcx, 4), p2);
                                    }
                                    _ => unreachable!(),
                                }
                                a.add_r_imm32(Reg::Rcx, (plen * 2) as i32);

                                // Format `R10` (`0..=999_999`) as UTF-16 digits into `[Rcx]`; `R8` stays intact!
                                a.cmp32_r_imm32(Reg::R10, 10_000);
                                a.jcc(Cond::B, lt_10000);
                                // 5 or 6 digits: `10_000..=999_999` (5-digit hot path falls straight through).
                                a.imul_r_imm32(Reg::Rax, Reg::R10, 0x68DB_8BADu32 as i32);
                                a.shr_r_imm8(Reg::Rax, 44);
                                a.imul_r_imm32(Reg::R9, Reg::Rax, 10_000);
                                a.sub_rr(Reg::R10, Reg::R9);
                                a.cmp32_r_imm32(Reg::Rax, 10);
                                a.jcc(Cond::Ae, is_6digits);
                                // 5 digits: `q = 1..=9`
                                a.add_r_imm32(Reg::Rax, b'0' as i32);
                                a.mov32_mr(Mem::Base(Reg::Rcx, 0), Reg::Rax);
                                a.imul_r_imm32(Reg::Rax, Reg::R10, 0x51EB_851Fu32 as i32);
                                a.shr_r_imm8(Reg::Rax, 37);
                                a.imul_r_imm32(Reg::R9, Reg::Rax, 100);
                                a.sub_rr(Reg::R10, Reg::R9);
                                a.mov_r_imm64(Reg::R9, tbl_addr);
                                a.mov32_rm(Reg::Rax, Mem::Scaled(Reg::R9, Reg::Rax, 4, 0));
                                a.mov32_mr(Mem::Base(Reg::Rcx, 2), Reg::Rax);
                                a.mov32_rm(Reg::Rax, Mem::Scaled(Reg::R9, Reg::R10, 4, 0));
                                a.mov32_mr(Mem::Base(Reg::Rcx, 6), Reg::Rax);
                                a.mov_m64_imm32(Mem::Base(Reg::R8, extra.str_len_off), (plen + 5) as i32);
                                a.mov_m8_imm8(Mem::Base(Reg::R8, extra.str_inline_len_off), (plen + 5) as u8);
                                a.jmp(done_str);
                                a.bind(is_6digits);
                                // 6 digits: `q = 10..=99`
                                a.mov_r_imm64(Reg::R9, tbl_addr);
                                a.mov32_rm(Reg::Rax, Mem::Scaled(Reg::R9, Reg::Rax, 4, 0));
                                a.mov32_mr(Mem::Base(Reg::Rcx, 0), Reg::Rax);
                                a.imul_r_imm32(Reg::Rax, Reg::R10, 0x51EB_851Fu32 as i32);
                                a.shr_r_imm8(Reg::Rax, 37);
                                a.imul_r_imm32(Reg::R9, Reg::Rax, 100);
                                a.sub_rr(Reg::R10, Reg::R9);
                                a.mov_r_imm64(Reg::R9, tbl_addr);
                                a.mov32_rm(Reg::Rax, Mem::Scaled(Reg::R9, Reg::Rax, 4, 0));
                                a.mov32_mr(Mem::Base(Reg::Rcx, 4), Reg::Rax);
                                a.mov32_rm(Reg::Rax, Mem::Scaled(Reg::R9, Reg::R10, 4, 0));
                                a.mov32_mr(Mem::Base(Reg::Rcx, 8), Reg::Rax);
                                a.mov_m64_imm32(Mem::Base(Reg::R8, extra.str_len_off), (plen + 6) as i32);
                                a.mov_m8_imm8(Mem::Base(Reg::R8, extra.str_inline_len_off), (plen + 6) as u8);
                                a.jmp(done_str);
                                a.bind(lt_10000);
                                a.cmp32_r_imm32(Reg::R10, 100);
                                a.jcc(Cond::B, lt_100);
                                // 3 or 4 digits: `100..=9_999`
                                a.imul_r_imm32(Reg::Rax, Reg::R10, 0x51EB_851Fu32 as i32);
                                a.shr_r_imm8(Reg::Rax, 37);
                                a.imul_r_imm32(Reg::R9, Reg::Rax, 100);
                                a.sub_rr(Reg::R10, Reg::R9);
                                a.mov_r_imm64(Reg::R9, tbl_addr);
                                a.cmp32_r_imm32(Reg::Rax, 10);
                                a.jcc(Cond::B, is_3digits);
                                a.mov32_rm(Reg::Rax, Mem::Scaled(Reg::R9, Reg::Rax, 4, 0));
                                a.mov32_mr(Mem::Base(Reg::Rcx, 0), Reg::Rax);
                                a.mov32_rm(Reg::Rax, Mem::Scaled(Reg::R9, Reg::R10, 4, 0));
                                a.mov32_mr(Mem::Base(Reg::Rcx, 4), Reg::Rax);
                                a.mov_m64_imm32(Mem::Base(Reg::R8, extra.str_len_off), (plen + 4) as i32);
                                a.mov_m8_imm8(Mem::Base(Reg::R8, extra.str_inline_len_off), (plen + 4) as u8);
                                a.jmp(done_str);
                                a.bind(is_3digits);
                                a.add_r_imm32(Reg::Rax, b'0' as i32);
                                a.mov32_mr(Mem::Base(Reg::Rcx, 0), Reg::Rax);
                                a.mov32_rm(Reg::Rax, Mem::Scaled(Reg::R9, Reg::R10, 4, 0));
                                a.mov32_mr(Mem::Base(Reg::Rcx, 2), Reg::Rax);
                                a.mov_m64_imm32(Mem::Base(Reg::R8, extra.str_len_off), (plen + 3) as i32);
                                a.mov_m8_imm8(Mem::Base(Reg::R8, extra.str_inline_len_off), (plen + 3) as u8);
                                a.jmp(done_str);
                                a.bind(lt_100);
                                a.cmp32_r_imm32(Reg::R10, 10);
                                a.jcc(Cond::B, is_1digit);
                                a.mov_r_imm64(Reg::R9, tbl_addr);
                                a.mov32_rm(Reg::Rax, Mem::Scaled(Reg::R9, Reg::R10, 4, 0));
                                a.mov32_mr(Mem::Base(Reg::Rcx, 0), Reg::Rax);
                                a.mov_m64_imm32(Mem::Base(Reg::R8, extra.str_len_off), (plen + 2) as i32);
                                a.mov_m8_imm8(Mem::Base(Reg::R8, extra.str_inline_len_off), (plen + 2) as u8);
                                a.jmp(done_str);
                                a.bind(is_1digit);
                                a.add_r_imm32(Reg::R10, b'0' as i32);
                                a.mov32_mr(Mem::Base(Reg::Rcx, 0), Reg::R10);
                                a.mov_m64_imm32(Mem::Base(Reg::R8, extra.str_len_off), (plen + 1) as i32);
                                a.mov_m8_imm8(Mem::Base(Reg::R8, extra.str_inline_len_off), (plen + 1) as u8);

                                a.bind(done_str);
                                // Store `Some(Value::String(R8))` into `ad.elems[len]` and increment `len`.
                                if let Some((gpr_ptr, gpr_len, _)) = cached {
                                    a.mov_rr(Reg::Rax, gpr_len);
                                    a.shl_r_imm8(Reg::Rax, 4);
                                    a.add_rr(Reg::Rax, gpr_ptr);
                                    a.mov_m32_imm32(Mem::Base(Reg::Rax, VAL_OFF_TAG), TAG_STRING as u32);
                                    a.mov_mr(Mem::Base(Reg::Rax, VAL_OFF_NUM), Reg::R8);
                                    a.add_r_imm32(gpr_len, 1);
                                    if !pop_next {
                                        a.mov_rr(Reg::Rax, gpr_len);
                                    }
                                } else {
                                    a.mov_rm(Reg::Rax, Mem::Base(gpr_obj, elems_base + layout.vec_len));
                                    a.mov_rm(Reg::Rcx, Mem::Base(gpr_obj, elems_base + layout.vec_ptr));
                                    a.mov_rr(Reg::R9, Reg::Rax);
                                    a.shl_r_imm8(Reg::R9, 4);
                                    a.add_rr(Reg::R9, Reg::Rcx);
                                    a.mov_m32_imm32(Mem::Base(Reg::R9, VAL_OFF_TAG), TAG_STRING as u32);
                                    a.mov_mr(Mem::Base(Reg::R9, VAL_OFF_NUM), Reg::R8);
                                    a.add_r_imm32(Reg::Rax, 1);
                                    a.mov_mr(Mem::Base(gpr_obj, elems_base + layout.vec_len), Reg::Rax);
                                    a.mov32_mr(Mem::Base(gpr_obj, arr_base + layout.arr_len), Reg::Rax);
                                }
                                a.jmp(done);

                                a.bind(slow_call);
                                if let Some((_, gpr_len, _)) = cached {
                                    a.mov_mr(Mem::Base(gpr_obj, elems_base + layout.vec_len), gpr_len);
                                    a.mov32_mr(Mem::Base(gpr_obj, arr_base + layout.arr_len), gpr_len);
                                }
                                a.mov_r_imm64(Reg::Rax, prefix_hi);
                                a.or_rr(Reg::R10, Reg::Rax);
                                emit_save_for_c_call(&mut a, &save_xmms, &save_gprs);
                                a.mov_rr(C_ARG_REGS[0], R_CTX);
                                a.mov_rr(C_ARG_REGS[1], gpr_obj);
                                a.mov_rr(C_ARG_REGS[2], Reg::R10);
                                a.mov_r_imm64(Reg::Rax, jit_array_push_short_prefix_u32 as *const () as usize as u64);
                                a.call_r(Reg::Rax);
                                emit_restore_after_c_call(&mut a, &save_xmms, &save_gprs);
                                a.test32_rr(Reg::Rax, Reg::Rax);
                                a.jcc(Cond::E, deopt);
                                if let Some((gpr_ptr, gpr_len, gpr_cap)) = cached {
                                    a.mov_rm(gpr_ptr, Mem::Base(gpr_obj, elems_base + layout.vec_ptr));
                                    a.mov_rm(gpr_len, Mem::Base(gpr_obj, elems_base + layout.vec_len));
                                    if let Some(gc) = gpr_cap {
                                        a.mov_rm(gc, Mem::Base(gpr_obj, elems_base + layout.vec_cap));
                                    }
                                }
                                a.bind(done);
                                if pop_next {
                                    vstack.push(VSlot::Undef);
                                    continue;
                                }
                            } else {
                                if let Some((_, gpr_len, _)) = cached {
                                    a.mov_mr(Mem::Base(gpr_obj, elems_base + layout.vec_len), gpr_len);
                                    a.mov32_mr(Mem::Base(gpr_obj, arr_base + layout.arr_len), gpr_len);
                                }
                                a.mov32_rr(Reg::R10, key_g);
                                a.mov_r_imm64(Reg::Rax, (ci as u64) << 32);
                                a.or_rr(Reg::R10, Reg::Rax);
                                emit_save_for_c_call(&mut a, &save_xmms, &save_gprs);
                                a.mov_rr(C_ARG_REGS[0], R_CTX);
                                a.mov_rr(C_ARG_REGS[1], gpr_obj);
                                a.mov_rr(C_ARG_REGS[2], Reg::R10);
                                a.mov_r_imm64(Reg::Rax, jit_array_push_prefix_u32 as *const () as usize as u64);
                                a.call_r(Reg::Rax);
                                emit_restore_after_c_call(&mut a, &save_xmms, &save_gprs);
                                a.test32_rr(Reg::Rax, Reg::Rax);
                                a.jcc(Cond::E, deopt);
                                if let Some((gpr_ptr, gpr_len, gpr_cap)) = cached {
                                    a.mov_rm(gpr_ptr, Mem::Base(gpr_obj, elems_base + layout.vec_ptr));
                                    a.mov_rm(gpr_len, Mem::Base(gpr_obj, elems_base + layout.vec_len));
                                    if let Some(gc) = gpr_cap {
                                        a.mov_rm(gc, Mem::Base(gpr_obj, elems_base + layout.vec_cap));
                                    }
                                }
                            }
                            if allow_int_slots {
                                if let Some(vg) = next_vstack_gpr(&vstack) {
                                    a.mov32_rr(vg, Reg::Rax);
                                    vstack.push(VSlot::Gpr(vg, IntRange::U32));
                                    continue;
                                }
                            }
                            let dst = next_num_xmm(&vstack)?;
                            a.cvtsi2sd64(dst, Reg::Rax);
                            vstack.push(VSlot::Num(dst));
                            continue;
                        }
                        let val_xmm = emit_slot_to_xmm(&mut a, arg0, XMM_TMP2)?;
                        let slow_grow = a.label();
                        let done = a.label();
                        let pop_next = active.get(active_idx + 1).is_some_and(|&np| {
                            np == pc + 1 && matches!(proto.ops[np], Op::Pop) && !is_jump_target[active_idx + 1]
                        });
                        if let Some((gpr_ptr, gpr_len, gpr_cap)) = cached {
                            if let Some(gc) = gpr_cap {
                                a.cmp_rr(gpr_len, gc);
                            } else {
                                a.cmp_r_m64(gpr_len, Mem::Base(gpr_obj, elems_base + layout.vec_cap));
                            }
                            a.jcc(Cond::Ae, slow_grow);
                            a.mov_rr(Reg::R8, gpr_len);
                            a.shl_r_imm8(Reg::R8, 4);
                            a.add_rr(Reg::R8, gpr_ptr);
                            if let Some(tx) = tag_num_xmm {
                                a.movsd_xx(XMM_TMP1, tx);
                            } else {
                                a.movsd_x_label(XMM_TMP1, c_tag_num);
                            }
                            a.punpcklqdq(XMM_TMP1, val_xmm);
                            a.movdqu_mx(Mem::Base(Reg::R8, 0), XMM_TMP1);
                            a.add_r_imm32(gpr_len, 1);
                            if !pop_next {
                                a.mov_rr(Reg::Rax, gpr_len);
                            }
                            a.jmp(done);
                            a.bind(slow_grow);
                            a.mov_mr(Mem::Base(gpr_obj, elems_base + layout.vec_len), gpr_len);
                            a.mov32_mr(Mem::Base(gpr_obj, arr_base + layout.arr_len), gpr_len);
                        } else {
                            a.mov_rm(Reg::Rax, Mem::Base(gpr_obj, elems_base + layout.vec_len));
                            a.cmp_r_m64(Reg::Rax, Mem::Base(gpr_obj, elems_base + layout.vec_cap));
                            a.jcc(Cond::Ae, slow_grow);
                            a.mov_rm(Reg::Rcx, Mem::Base(gpr_obj, elems_base + layout.vec_ptr));
                            a.mov_rr(Reg::R8, Reg::Rax);
                            a.shl_r_imm8(Reg::R8, 4);
                            a.add_rr(Reg::R8, Reg::Rcx);
                            if let Some(tx) = tag_num_xmm {
                                a.movsd_xx(XMM_TMP1, tx);
                            } else {
                                a.movsd_x_label(XMM_TMP1, c_tag_num);
                            }
                            a.punpcklqdq(XMM_TMP1, val_xmm);
                            a.movdqu_mx(Mem::Base(Reg::R8, 0), XMM_TMP1);
                            a.add_r_imm32(Reg::Rax, 1);
                            a.mov_mr(Mem::Base(gpr_obj, elems_base + layout.vec_len), Reg::Rax);
                            a.mov32_mr(Mem::Base(gpr_obj, arr_base + layout.arr_len), Reg::Rax);
                            a.jmp(done);
                            a.bind(slow_grow);
                        }
                        let (save_xmms, save_gprs) =
                            collect_call_saves(&num_map, &global_nums, &promoted_props, &hoisted_consts, &pre_call_vstack);
                        a.movq_rx(Reg::R10, val_xmm);
                        emit_save_for_c_call(&mut a, &save_xmms, &save_gprs);
                        a.mov_rr(C_ARG_REGS[0], R_CTX);
                        a.mov_rr(C_ARG_REGS[1], gpr_obj);
                        a.mov_rr(C_ARG_REGS[2], Reg::R10);
                        a.mov_r_imm64(Reg::Rax, jit_array_push_num_grow as *const () as usize as u64);
                        a.call_r(Reg::Rax);
                        emit_restore_after_c_call(&mut a, &save_xmms, &save_gprs);
                        a.test32_rr(Reg::Rax, Reg::Rax);
                        a.jcc(Cond::E, deopt);
                        if let Some((gpr_ptr, gpr_len, gpr_cap)) = cached {
                            a.mov_rm(gpr_ptr, Mem::Base(gpr_obj, elems_base + layout.vec_ptr));
                            a.mov_rm(gpr_len, Mem::Base(gpr_obj, elems_base + layout.vec_len));
                            if let Some(gc) = gpr_cap {
                                a.mov_rm(gc, Mem::Base(gpr_obj, elems_base + layout.vec_cap));
                            }
                        }
                        a.bind(done);
                        if pop_next && cached.is_some() {
                            vstack.push(VSlot::Undef);
                            continue;
                        }
                        if allow_int_slots {
                            if let Some(vg) = next_vstack_gpr(&vstack) {
                                a.mov32_rr(vg, Reg::Rax);
                                vstack.push(VSlot::Gpr(vg, IntRange::U32));
                                continue;
                            }
                        }
                        let dst = next_num_xmm(&vstack)?;
                        a.cvtsi2sd64(dst, Reg::Rax);
                        vstack.push(VSlot::Num(dst));
                    }
                    VSlot::CharCodeAtFn(hi_fn) if hi_fn == hi_this => {
                        let HoistKind::AsciiStr { gpr_units, gpr_len, .. } = hoisted[hi_this].kind else { return None };
                        let dst = next_num_xmm(&vstack)?;
                        let oob = a.label();
                        let done = a.label();
                        let idx_reg = match arg0 {
                            VSlot::Gpr(g, _) => g,
                            VSlot::Num(idx_xmm) => {
                                let not_nan = a.label();
                                a.xor32_rr(Reg::Rax, Reg::Rax);
                                a.ucomisd_xx(idx_xmm, idx_xmm);
                                a.jcc(Cond::P, not_nan);
                                a.cvttsd2si64(Reg::Rax, idx_xmm);
                                a.bind(not_nan);
                                Reg::Rax
                            }
                            _ => return None,
                        };
                        a.cmp_rr(idx_reg, gpr_len);
                        a.jcc(Cond::Ae, oob);
                        a.movzx_r_m16(Reg::Rax, Mem::Scaled(gpr_units, idx_reg, 2, 0));
                        a.cvtsi2sd32(dst, Reg::Rax);
                        a.jmp(done);
                        a.bind(oob);
                        a.movsd_x_label(dst, c_nan);
                        a.bind(done);
                        vstack.push(VSlot::Num(dst));
                    }
                    VSlot::HasOwnFn(hi_fn) if hi_fn == hi_this => {
                        let VSlot::StrConst(ci) = arg0 else { return None };
                        let Some(Value::String(s)) = proto.consts.get(ci as usize) else { return None };
                        let Some(Some(Value::Object(obj_id))) = rt.heap.reg_stack.get(reg_base + hoisted[hi_this].reg_slot as usize) else {
                            return None;
                        };
                        let has_key = rt
                            .heap
                            .get(*obj_id)
                            .props
                            .shape
                            .as_ref()?
                            .keys()
                            .iter()
                            .any(|k| matches!(k, crate::value::PropKey::Atom(a) if rt.interner.get(*a).as_slice() == s.as_slice()));
                        let dst_g = next_vstack_gpr(&vstack)?;
                        if has_key {
                            a.mov_r_imm32(dst_g, 1);
                        } else {
                            a.xor32_rr(dst_g, dst_g);
                        }
                        vstack.push(VSlot::Bool(dst_g));
                    }
                    VSlot::MathFn(hi_fn, mop) if hi_fn == hi_this => match mop {
                        MathOp::Abs => {
                            let dst = next_num_xmm(&vstack)?;
                            let src = emit_slot_to_xmm(&mut a, arg0, dst)?;
                            a.movsd_xx(dst, src);
                            a.andpd_x_label(dst, c_abs_mask);
                            vstack.push(VSlot::Num(dst));
                        }
                        MathOp::Sqrt => {
                            let dst = next_num_xmm(&vstack)?;
                            let src = emit_slot_to_xmm(&mut a, arg0, dst)?;
                            a.sqrtsd_xx(dst, src);
                            vstack.push(VSlot::Num(dst));
                        }
                        MathOp::Floor | MathOp::Ceil | MathOp::Trunc => {
                            if let VSlot::Gpr(g, r) = arg0 {
                                // Already an exact integer and never `-0.0`!
                                vstack.push(VSlot::Gpr(g, r));
                                continue;
                            }
                            let dst = next_num_xmm(&vstack)?;
                            let src = emit_slot_to_xmm(&mut a, arg0, dst)?;
                            if std::is_x86_feature_detected!("sse4.1") {
                                let imm8 = match mop {
                                    MathOp::Floor => 0x09,
                                    MathOp::Ceil => 0x0A,
                                    MathOp::Trunc => 0x0B,
                                    _ => unreachable!(),
                                };
                                a.roundsd_xx_imm8(dst, src, imm8);
                            } else {
                                let fptr = match mop {
                                    MathOp::Floor => jit_math_floor as *const () as usize,
                                    MathOp::Ceil => jit_math_ceil as *const () as usize,
                                    MathOp::Trunc => jit_math_trunc as *const () as usize,
                                    _ => unreachable!(),
                                };
                                let slow = a.label();
                                let done = a.label();
                                a.jmp(slow);
                                a.bind(done);
                                cold.push(OptCold::MathUnary { label: slow, resume: done, src, dst, fptr });
                            }
                            vstack.push(VSlot::Num(dst));
                        }
                        _ => return None,
                    },
                    VSlot::MapFn(hi_fn, MapOp::Get) if hi_fn == hi_this => {
                        let HoistKind::MapOps { gpr_map, .. } = hoisted[hi_this].kind else { return None };
                        let deopt = make_deopt(&mut a, &mut cold, pc, &pre_call_vstack);
                        // Save ALL pre-call vstack regs + SysV XMMs so `deopt` has intact args if miss!
                        let (save_xmms, save_gprs) = collect_call_saves(&num_map, &global_nums, &promoted_props, &hoisted_consts, &pre_call_vstack);
                        match arg0 {
                            VSlot::PrefixU32(ci, key_g) => {
                                if let Some((prefix_hi, max_n)) = short_prefix_const_info(proto, ci) {
                                    let dst = next_num_xmm(&vstack)?;
                                    let extra = extra_layout();
                                    let prefix_tag = (prefix_hi >> 32) as u32;
                                    let slow_call = a.label();
                                    let slow_prefix = a.label();
                                    let done_call = a.label();
                                    let done_all = a.label();
                                    // Inline O(1) `prefix_slots` hit path (zero C-ABI call, zero pack/hash/probe!).
                                    a.mov32_rr(Reg::R10, key_g);
                                    a.cmp_m32_imm32(Mem::Base(gpr_map, extra.map_prefix_tag_off), prefix_tag);
                                    a.jcc(Cond::Ne, slow_call);
                                    a.cmp_r_m64(Reg::R10, Mem::Base(gpr_map, extra.map_prefix_slots_off + layout.vec_len));
                                    a.jcc(Cond::Ae, slow_call);
                                    a.mov_rm(Reg::Rax, Mem::Base(gpr_map, extra.map_prefix_slots_off + layout.vec_ptr));
                                    a.mov32_rm(Reg::Rax, Mem::Scaled(Reg::Rax, Reg::R10, 4, 0));
                                    a.test32_rr(Reg::Rax, Reg::Rax);
                                    a.jcc(Cond::E, slow_call);
                                    a.sub_r_imm32(Reg::Rax, 1);
                                    if extra.map_entry_size == 32 {
                                        a.shl_r_imm8(Reg::Rax, 5);
                                    } else {
                                        a.imul_r_imm32(Reg::Rax, Reg::Rax, extra.map_entry_size);
                                    }
                                    a.mov_rm(Reg::Rcx, Mem::Base(gpr_map, extra.map_entries_off + layout.vec_ptr));
                                    a.add_rr(Reg::Rax, Reg::Rcx);
                                    a.cmp_m8_imm8(Mem::Base(Reg::Rax, extra.map_entry_val_off + VAL_OFF_TAG), TAG_NUMBER);
                                    a.jcc(Cond::Ne, slow_call);
                                    a.movsd_xm(dst, Mem::Base(Reg::Rax, extra.map_entry_val_off + VAL_OFF_NUM));
                                    a.jmp(done_all);
                                    a.bind(slow_call);
                                    a.cmp32_r_imm32(Reg::R10, max_n as i32);
                                    a.jcc(Cond::Ae, slow_prefix);
                                    a.mov_r_imm64(Reg::Rax, prefix_hi);
                                    a.or_rr(Reg::R10, Reg::Rax);
                                    emit_save_for_c_call(&mut a, &save_xmms, &save_gprs);
                                    a.mov_rr(C_ARG_REGS[0], gpr_map);
                                    a.mov_rr(C_ARG_REGS[1], Reg::R10);
                                    a.lea(C_ARG_REGS[2], Mem::Base(Reg::Rsp, CALL_OUT_OFF));
                                    a.mov_r_imm64(Reg::Rax, jit_map_get_short_prefix_u32 as *const () as usize as u64);
                                    a.call_r(Reg::Rax);
                                    a.jmp(done_call);
                                    a.bind(slow_prefix);
                                    a.mov_r_imm64(Reg::Rax, (ci as u64) << 32);
                                    a.or_rr(Reg::R10, Reg::Rax);
                                    emit_save_for_c_call(&mut a, &save_xmms, &save_gprs);
                                    a.mov_rr(C_ARG_REGS[0], R_CTX);
                                    a.mov_rr(C_ARG_REGS[1], gpr_map);
                                    a.mov_rr(C_ARG_REGS[2], Reg::R10);
                                    a.lea(C_ARG_REGS[3], Mem::Base(Reg::Rsp, CALL_OUT_OFF));
                                    a.mov_r_imm64(Reg::Rax, jit_map_get_prefix_u32 as *const () as usize as u64);
                                    a.call_r(Reg::Rax);
                                    a.bind(done_call);
                                    emit_restore_after_c_call(&mut a, &save_xmms, &save_gprs);
                                    a.test32_rr(Reg::Rax, Reg::Rax);
                                    a.jcc(Cond::E, deopt);
                                    a.movsd_xm(dst, Mem::Base(Reg::Rsp, CALL_OUT_OFF));
                                    a.bind(done_all);
                                    vstack.push(VSlot::Num(dst));
                                    continue;
                                } else {
                                    a.mov32_rr(Reg::R10, key_g);
                                    a.mov_r_imm64(Reg::Rax, (ci as u64) << 32);
                                    a.or_rr(Reg::R10, Reg::Rax);
                                    emit_save_for_c_call(&mut a, &save_xmms, &save_gprs);
                                    a.mov_rr(C_ARG_REGS[0], R_CTX);
                                    a.mov_rr(C_ARG_REGS[1], gpr_map);
                                    a.mov_rr(C_ARG_REGS[2], Reg::R10);
                                    a.lea(C_ARG_REGS[3], Mem::Base(Reg::Rsp, CALL_OUT_OFF));
                                    a.mov_r_imm64(Reg::Rax, jit_map_get_prefix_u32 as *const () as usize as u64);
                                    a.call_r(Reg::Rax);
                                }
                            }
                            VSlot::Num(_) | VSlot::Gpr(_, _) => {
                                let key_xmm = emit_slot_to_xmm(&mut a, arg0, XMM_TMP1)?;
                                a.movq_rx(Reg::R10, key_xmm);
                                emit_save_for_c_call(&mut a, &save_xmms, &save_gprs);
                                a.mov_rr(C_ARG_REGS[0], gpr_map);
                                a.mov_rr(C_ARG_REGS[1], Reg::R10);
                                a.lea(C_ARG_REGS[2], Mem::Base(Reg::Rsp, CALL_OUT_OFF));
                                a.mov_r_imm64(Reg::Rax, jit_map_get_num as *const () as usize as u64);
                                a.call_r(Reg::Rax);
                            }
                            _ => return None,
                        }
                        emit_restore_after_c_call(&mut a, &save_xmms, &save_gprs);
                        a.test32_rr(Reg::Rax, Reg::Rax);
                        a.jcc(Cond::E, deopt);
                        let dst = next_num_xmm(&vstack)?;
                        a.movsd_xm(dst, Mem::Base(Reg::Rsp, CALL_OUT_OFF));
                        vstack.push(VSlot::Num(dst));
                    }
                    VSlot::MapFn(hi_fn, mop @ (MapOp::Has | MapOp::Delete)) if hi_fn == hi_this => {
                        let HoistKind::MapOps { gpr_map, .. } = hoisted[hi_this].kind else { return None };
                        let (save_xmms, save_gprs) = collect_call_saves(&num_map, &global_nums, &promoted_props, &hoisted_consts, &vstack);
                        let is_del = matches!(mop, MapOp::Delete);
                        let dst_g = next_vstack_gpr(&vstack)?;
                        match arg0 {
                            VSlot::PrefixU32(ci, key_g) => {
                                if let Some((prefix_hi, max_n)) = short_prefix_const_info(proto, ci) {
                                    let extra = extra_layout();
                                    let prefix_tag = (prefix_hi >> 32) as u32;
                                    let slow_call = a.label();
                                    let slow_prefix = a.label();
                                    let done_call = a.label();
                                    let done_all = a.label();
                                    a.mov32_rr(Reg::R10, key_g);
                                    if !is_del {
                                        a.cmp_m32_imm32(Mem::Base(gpr_map, extra.map_prefix_tag_off), prefix_tag);
                                        a.jcc(Cond::Ne, slow_call);
                                        a.cmp_r_m64(Reg::R10, Mem::Base(gpr_map, extra.map_prefix_slots_off + layout.vec_len));
                                        a.jcc(Cond::Ae, slow_call);
                                        a.mov_rm(Reg::Rax, Mem::Base(gpr_map, extra.map_prefix_slots_off + layout.vec_ptr));
                                        a.xor32_rr(dst_g, dst_g);
                                        a.cmp_m32_imm32(Mem::Scaled(Reg::Rax, Reg::R10, 4, 0), 0);
                                        a.jcc(Cond::E, done_all);
                                        a.add_r_imm32(dst_g, 1);
                                        a.jmp(done_all);
                                    } else if extra.map_entry_size == 32 {
                                        // Inline O(1) `prefix_slots` delete when value is `TAG_NUMBER` (no Drop,
                                        // no GC ref) and compaction is guaranteed not needed (`dead <= 8 || dead <= new_live`).
                                        let is_present = a.label();
                                        let no_compact = a.label();
                                        a.cmp_m32_imm32(Mem::Base(gpr_map, extra.map_prefix_tag_off), prefix_tag);
                                        a.jcc(Cond::Ne, slow_call);
                                        a.cmp_r_m64(Reg::R10, Mem::Base(gpr_map, extra.map_prefix_slots_off + layout.vec_len));
                                        a.jcc(Cond::Ae, slow_call);
                                        a.mov_rm(Reg::Rcx, Mem::Base(gpr_map, extra.map_prefix_slots_off + layout.vec_ptr));
                                        a.mov32_rm(Reg::R8, Mem::Scaled(Reg::Rcx, Reg::R10, 4, 0));
                                        a.test32_rr(Reg::R8, Reg::R8);
                                        a.jcc(Cond::Ne, is_present);
                                        a.xor32_rr(dst_g, dst_g);
                                        a.jmp(done_all);
                                        a.bind(is_present);
                                        a.sub_r_imm32(Reg::R8, 1);
                                        a.shl_r_imm8(Reg::R8, 5);
                                        a.mov_rm(Reg::Rax, Mem::Base(gpr_map, extra.map_entries_off + layout.vec_ptr));
                                        a.add_rr(Reg::Rax, Reg::R8);
                                        a.cmp_m8_imm8(Mem::Base(Reg::Rax, extra.map_entry_val_off + VAL_OFF_TAG), TAG_NUMBER);
                                        a.jcc(Cond::Ne, slow_call);
                                        a.mov_rm(Reg::R9, Mem::Base(gpr_map, extra.map_live_off));
                                        a.dec_r(Reg::R9);
                                        a.mov_rm(Reg::R8, Mem::Base(gpr_map, extra.map_entries_off + layout.vec_len));
                                        a.sub_rr(Reg::R8, Reg::R9);
                                        a.cmp_r_imm32(Reg::R8, 8);
                                        a.jcc(Cond::Be, no_compact);
                                        a.cmp_rr(Reg::R8, Reg::R9);
                                        a.jcc(Cond::A, slow_call);
                                        a.bind(no_compact);
                                        a.mov_m32_imm32(Mem::Scaled(Reg::Rcx, Reg::R10, 4, 0), 0);
                                        a.mov_m8_imm8(Mem::Base(Reg::Rax, extra.map_entry_key_off), extra.map_key_empty_tag);
                                        a.mov_m8_imm8(Mem::Base(Reg::Rax, extra.map_entry_val_off + VAL_OFF_TAG), TAG_UNDEFINED);
                                        a.mov_mr(Mem::Base(gpr_map, extra.map_live_off), Reg::R9);
                                        a.mov_r_imm32(dst_g, 1);
                                        a.jmp(done_all);
                                    }
                                    a.bind(slow_call);
                                    a.cmp32_r_imm32(Reg::R10, max_n as i32);
                                    a.jcc(Cond::Ae, slow_prefix);
                                    a.mov_r_imm64(Reg::Rax, prefix_hi);
                                    a.or_rr(Reg::R10, Reg::Rax);
                                    emit_save_for_c_call(&mut a, &save_xmms, &save_gprs);
                                    a.mov_rr(C_ARG_REGS[0], gpr_map);
                                    a.mov_rr(C_ARG_REGS[1], Reg::R10);
                                    let fptr = if is_del {
                                        jit_map_delete_short_prefix_u32 as *const () as usize as u64
                                    } else {
                                        jit_map_has_short_prefix_u32 as *const () as usize as u64
                                    };
                                    a.mov_r_imm64(Reg::Rax, fptr);
                                    a.call_r(Reg::Rax);
                                    a.jmp(done_call);
                                    a.bind(slow_prefix);
                                    a.mov_r_imm64(Reg::Rax, (ci as u64) << 32);
                                    a.or_rr(Reg::R10, Reg::Rax);
                                    emit_save_for_c_call(&mut a, &save_xmms, &save_gprs);
                                    a.mov_rr(C_ARG_REGS[0], R_CTX);
                                    a.mov_rr(C_ARG_REGS[1], gpr_map);
                                    a.mov_rr(C_ARG_REGS[2], Reg::R10);
                                    let fptr = if is_del {
                                        jit_map_delete_prefix_u32 as *const () as usize as u64
                                    } else {
                                        jit_map_has_prefix_u32 as *const () as usize as u64
                                    };
                                    a.mov_r_imm64(Reg::Rax, fptr);
                                    a.call_r(Reg::Rax);
                                    a.bind(done_call);
                                    emit_restore_after_c_call(&mut a, &save_xmms, &save_gprs);
                                    a.mov32_rr(dst_g, Reg::Rax);
                                    a.bind(done_all);
                                    vstack.push(VSlot::Bool(dst_g));
                                    continue;
                                } else {
                                    a.mov32_rr(Reg::R10, key_g);
                                    a.mov_r_imm64(Reg::Rax, (ci as u64) << 32);
                                    a.or_rr(Reg::R10, Reg::Rax);
                                    emit_save_for_c_call(&mut a, &save_xmms, &save_gprs);
                                    a.mov_rr(C_ARG_REGS[0], R_CTX);
                                    a.mov_rr(C_ARG_REGS[1], gpr_map);
                                    a.mov_rr(C_ARG_REGS[2], Reg::R10);
                                    let fptr = if is_del {
                                        jit_map_delete_prefix_u32 as *const () as usize as u64
                                    } else {
                                        jit_map_has_prefix_u32 as *const () as usize as u64
                                    };
                                    a.mov_r_imm64(Reg::Rax, fptr);
                                    a.call_r(Reg::Rax);
                                }
                                emit_restore_after_c_call(&mut a, &save_xmms, &save_gprs);
                                a.mov32_rr(dst_g, Reg::Rax);
                            }
                            VSlot::Gpr(key_g, _) => {
                                let extra = extra_layout();
                                let slow_num = a.label();
                                let done = a.label();
                                a.mov_rr(Reg::Rax, key_g);
                                a.cmp_r_imm32(Reg::Rax, crate::heap::INT_BITS_MAX as i32);
                                a.jcc(Cond::Ae, slow_num);
                                if !is_del {
                                    let ret_false = a.label();
                                    a.mov_rr(Reg::Rcx, Reg::Rax);
                                    a.shr32_r_imm8(Reg::Rax, 6);
                                    a.cmp_r_m64(Reg::Rax, Mem::Base(gpr_map, extra.map_int_bits_off + layout.vec_len));
                                    a.jcc(Cond::Ae, ret_false);
                                    a.mov_rm(Reg::R10, Mem::Base(gpr_map, extra.map_int_bits_off + layout.vec_ptr));
                                    a.mov_rm(Reg::Rax, Mem::Scaled(Reg::R10, Reg::Rax, 8, 0));
                                    a.shr_r_cl(Reg::Rax);
                                    a.and32_r_imm32(Reg::Rax, 1);
                                    a.mov32_rr(dst_g, Reg::Rax);
                                    a.jmp(done);
                                    a.bind(ret_false);
                                    a.xor32_rr(dst_g, dst_g);
                                    a.jmp(done);
                                } else {
                                    let slow_small = a.label();
                                    a.cmp_r_m64(Reg::Rax, Mem::Base(gpr_map, extra.map_int_slots_off + layout.vec_len));
                                    a.jcc(Cond::Ae, slow_small);
                                    a.mov_rm(Reg::R10, Mem::Base(gpr_map, extra.map_int_slots_off + layout.vec_ptr));
                                    a.cmp_m32_imm32(Mem::Scaled(Reg::R10, Reg::Rax, 4, 0), 0);
                                    a.jcc(Cond::Ne, slow_small);
                                    a.xor32_rr(dst_g, dst_g);
                                    a.jmp(done);
                                    a.bind(slow_small);
                                    a.mov_rr(Reg::R10, Reg::Rax);
                                    emit_save_for_c_call(&mut a, &save_xmms, &save_gprs);
                                    a.mov_rr(C_ARG_REGS[0], gpr_map);
                                    a.mov_rr(C_ARG_REGS[1], Reg::R10);
                                    a.mov_r_imm64(Reg::Rax, jit_map_delete_small_int as *const () as usize as u64);
                                    a.call_r(Reg::Rax);
                                    emit_restore_after_c_call(&mut a, &save_xmms, &save_gprs);
                                    a.mov32_rr(dst_g, Reg::Rax);
                                    a.jmp(done);
                                }
                                a.bind(slow_num);
                                let key_xmm = emit_slot_to_xmm(&mut a, arg0, XMM_TMP1)?;
                                a.movq_rx(Reg::R10, key_xmm);
                                emit_save_for_c_call(&mut a, &save_xmms, &save_gprs);
                                a.mov_rr(C_ARG_REGS[0], gpr_map);
                                a.mov_rr(C_ARG_REGS[1], Reg::R10);
                                let fptr = if is_del {
                                    jit_map_delete_num as *const () as usize as u64
                                } else {
                                    jit_map_has_num as *const () as usize as u64
                                };
                                a.mov_r_imm64(Reg::Rax, fptr);
                                a.call_r(Reg::Rax);
                                emit_restore_after_c_call(&mut a, &save_xmms, &save_gprs);
                                a.mov32_rr(dst_g, Reg::Rax);
                                a.bind(done);
                            }
                            _ => return None,
                        }
                        vstack.push(VSlot::Bool(dst_g));
                    }
                    VSlot::SetFn(hi_fn, SetOp::Add) if hi_fn == hi_this => {
                        let HoistKind::SetOps { gpr_set, .. } = hoisted[hi_this].kind else { return None };
                        let (save_xmms, save_gprs) = collect_call_saves(&num_map, &global_nums, &promoted_props, &hoisted_consts, &vstack);
                        match arg0 {
                            VSlot::PrefixU32(ci, key_g) => {
                                if let Some((prefix_hi, max_n)) = short_prefix_const_info(proto, ci) {
                                    let slow = a.label();
                                    let done = a.label();
                                    a.mov32_rr(Reg::R10, key_g);
                                    a.cmp32_r_imm32(Reg::R10, max_n as i32);
                                    a.jcc(Cond::Ae, slow);
                                    a.mov_r_imm64(Reg::Rax, prefix_hi);
                                    a.or_rr(Reg::R10, Reg::Rax);
                                    emit_save_for_c_call(&mut a, &save_xmms, &save_gprs);
                                    a.mov_rr(C_ARG_REGS[0], R_CTX);
                                    a.mov_rr(C_ARG_REGS[1], gpr_set);
                                    a.mov_rr(C_ARG_REGS[2], Reg::R10);
                                    a.mov_r_imm64(Reg::Rax, jit_set_add_short_prefix_u32 as *const () as usize as u64);
                                    a.call_r(Reg::Rax);
                                    a.jmp(done);
                                    a.bind(slow);
                                    a.mov_r_imm64(Reg::Rax, (ci as u64) << 32);
                                    a.or_rr(Reg::R10, Reg::Rax);
                                    emit_save_for_c_call(&mut a, &save_xmms, &save_gprs);
                                    a.mov_rr(C_ARG_REGS[0], R_CTX);
                                    a.mov_rr(C_ARG_REGS[1], gpr_set);
                                    a.mov_rr(C_ARG_REGS[2], Reg::R10);
                                    a.mov_r_imm64(Reg::Rax, jit_set_add_prefix_u32 as *const () as usize as u64);
                                    a.call_r(Reg::Rax);
                                    a.bind(done);
                                } else {
                                    a.mov32_rr(Reg::R10, key_g);
                                    a.mov_r_imm64(Reg::Rax, (ci as u64) << 32);
                                    a.or_rr(Reg::R10, Reg::Rax);
                                    emit_save_for_c_call(&mut a, &save_xmms, &save_gprs);
                                    a.mov_rr(C_ARG_REGS[0], R_CTX);
                                    a.mov_rr(C_ARG_REGS[1], gpr_set);
                                    a.mov_rr(C_ARG_REGS[2], Reg::R10);
                                    a.mov_r_imm64(Reg::Rax, jit_set_add_prefix_u32 as *const () as usize as u64);
                                    a.call_r(Reg::Rax);
                                }
                                emit_restore_after_c_call(&mut a, &save_xmms, &save_gprs);
                            }
                            VSlot::Gpr(key_g, _) => {
                                let extra = extra_layout();
                                let slow_small = a.label();
                                let slow_num = a.label();
                                let done = a.label();
                                a.mov_rr(Reg::Rax, key_g);
                                a.cmp_r_imm32(Reg::Rax, crate::heap::INT_BITS_MAX as i32);
                                a.jcc(Cond::Ae, slow_num);
                                a.cmp_r_m64(Reg::Rax, Mem::Base(gpr_set, extra.map_int_slots_off + layout.vec_len));
                                a.jcc(Cond::Ae, slow_small);
                                a.mov_rm(Reg::R10, Mem::Base(gpr_set, extra.map_int_slots_off + layout.vec_ptr));
                                a.cmp_m32_imm32(Mem::Scaled(Reg::R10, Reg::Rax, 4, 0), 0);
                                a.jcc(Cond::Ne, done);
                                if extra.map_entry_size == 32 {
                                    // Inline `entries.push(MapEntry { key: Int(idx), val: Undefined })` when
                                    // `entries.len < entries.cap`; `grow_int_slots` guarantees `int_bits` covers `idx`.
                                    a.mov_rm(Reg::R8, Mem::Base(gpr_set, extra.map_entries_off + layout.vec_len));
                                    a.cmp_r_m64(Reg::R8, Mem::Base(gpr_set, extra.map_entries_off + layout.vec_cap));
                                    a.jcc(Cond::Ae, slow_small);
                                    a.mov_rr(Reg::R9, Reg::R8);
                                    a.shl_r_imm8(Reg::R9, 5);
                                    a.mov_rm(Reg::Rcx, Mem::Base(gpr_set, extra.map_entries_off + layout.vec_ptr));
                                    a.add_rr(Reg::R9, Reg::Rcx);
                                    a.mov_m8_imm8(Mem::Base(Reg::R9, extra.map_entry_key_off), extra.map_key_int_tag);
                                    a.mov32_mr(Mem::Base(Reg::R9, extra.map_entry_key_off + extra.map_key_int_payload_off), Reg::Rax);
                                    a.mov_m8_imm8(Mem::Base(Reg::R9, extra.map_entry_val_off + VAL_OFF_TAG), TAG_UNDEFINED);
                                    a.inc_r(Reg::R8);
                                    a.mov_mr(Mem::Base(gpr_set, extra.map_entries_off + layout.vec_len), Reg::R8);
                                    a.mov32_mr(Mem::Scaled(Reg::R10, Reg::Rax, 4, 0), Reg::R8);
                                    a.mov_rr(Reg::Rcx, Reg::Rax);
                                    a.shr32_r_imm8(Reg::Rax, 6);
                                    a.mov_r_imm32(Reg::R9, 1);
                                    a.shl_r_cl(Reg::R9);
                                    a.mov_rm(Reg::R10, Mem::Base(gpr_set, extra.map_int_bits_off + layout.vec_ptr));
                                    a.mov_rm(Reg::R8, Mem::Scaled(Reg::R10, Reg::Rax, 8, 0));
                                    a.or_rr(Reg::R8, Reg::R9);
                                    a.mov_mr(Mem::Scaled(Reg::R10, Reg::Rax, 8, 0), Reg::R8);
                                    a.mov_rm(Reg::R8, Mem::Base(gpr_set, extra.map_live_off));
                                    a.inc_r(Reg::R8);
                                    a.mov_mr(Mem::Base(gpr_set, extra.map_live_off), Reg::R8);
                                    a.jmp(done);
                                }
                                a.bind(slow_small);
                                a.mov_rr(Reg::R10, Reg::Rax);
                                emit_save_for_c_call(&mut a, &save_xmms, &save_gprs);
                                a.mov_rr(C_ARG_REGS[0], R_CTX);
                                a.mov_rr(C_ARG_REGS[1], gpr_set);
                                a.mov_rr(C_ARG_REGS[2], Reg::R10);
                                a.mov_r_imm64(Reg::Rax, jit_set_add_small_int as *const () as usize as u64);
                                a.call_r(Reg::Rax);
                                emit_restore_after_c_call(&mut a, &save_xmms, &save_gprs);
                                a.jmp(done);
                                a.bind(slow_num);
                                let key_xmm = emit_slot_to_xmm(&mut a, arg0, XMM_TMP1)?;
                                a.movq_rx(Reg::R10, key_xmm);
                                emit_save_for_c_call(&mut a, &save_xmms, &save_gprs);
                                a.mov_rr(C_ARG_REGS[0], R_CTX);
                                a.mov_rr(C_ARG_REGS[1], gpr_set);
                                a.mov_rr(C_ARG_REGS[2], Reg::R10);
                                a.mov_r_imm64(Reg::Rax, jit_set_add_num as *const () as usize as u64);
                                a.call_r(Reg::Rax);
                                emit_restore_after_c_call(&mut a, &save_xmms, &save_gprs);
                                a.bind(done);
                            }
                            _ => return None,
                        }
                        vstack.push(VSlot::Obj(hi_this));
                    }
                    VSlot::SetFn(hi_fn, sop @ (SetOp::Has | SetOp::Delete)) if hi_fn == hi_this => {
                        let HoistKind::SetOps { gpr_set, .. } = hoisted[hi_this].kind else { return None };
                        let (save_xmms, save_gprs) = collect_call_saves(&num_map, &global_nums, &promoted_props, &hoisted_consts, &vstack);
                        let is_del = matches!(sop, SetOp::Delete);
                        let dst_g = next_vstack_gpr(&vstack)?;
                        match arg0 {
                            VSlot::PrefixU32(ci, key_g) => {
                                if let Some((prefix_hi, max_n)) = short_prefix_const_info(proto, ci) {
                                    let extra = extra_layout();
                                    let prefix_tag = (prefix_hi >> 32) as u32;
                                    let slow_call = a.label();
                                    let slow = a.label();
                                    let done_call = a.label();
                                    let done_all = a.label();
                                    a.mov32_rr(Reg::R10, key_g);
                                    if !is_del {
                                        a.cmp_m32_imm32(Mem::Base(gpr_set, extra.map_prefix_tag_off), prefix_tag);
                                        a.jcc(Cond::Ne, slow_call);
                                        a.cmp_r_m64(Reg::R10, Mem::Base(gpr_set, extra.map_prefix_slots_off + layout.vec_len));
                                        a.jcc(Cond::Ae, slow_call);
                                        a.mov_rm(Reg::Rax, Mem::Base(gpr_set, extra.map_prefix_slots_off + layout.vec_ptr));
                                        a.xor32_rr(dst_g, dst_g);
                                        a.cmp_m32_imm32(Mem::Scaled(Reg::Rax, Reg::R10, 4, 0), 0);
                                        a.jcc(Cond::E, done_all);
                                        a.add_r_imm32(dst_g, 1);
                                        a.jmp(done_all);
                                    } else if extra.map_entry_size == 32 {
                                        let is_present = a.label();
                                        let no_compact = a.label();
                                        a.cmp_m32_imm32(Mem::Base(gpr_set, extra.map_prefix_tag_off), prefix_tag);
                                        a.jcc(Cond::Ne, slow_call);
                                        a.cmp_r_m64(Reg::R10, Mem::Base(gpr_set, extra.map_prefix_slots_off + layout.vec_len));
                                        a.jcc(Cond::Ae, slow_call);
                                        a.mov_rm(Reg::Rcx, Mem::Base(gpr_set, extra.map_prefix_slots_off + layout.vec_ptr));
                                        a.mov32_rm(Reg::R8, Mem::Scaled(Reg::Rcx, Reg::R10, 4, 0));
                                        a.test32_rr(Reg::R8, Reg::R8);
                                        a.jcc(Cond::Ne, is_present);
                                        a.xor32_rr(dst_g, dst_g);
                                        a.jmp(done_all);
                                        a.bind(is_present);
                                        a.sub_r_imm32(Reg::R8, 1);
                                        a.shl_r_imm8(Reg::R8, 5);
                                        a.mov_rm(Reg::Rax, Mem::Base(gpr_set, extra.map_entries_off + layout.vec_ptr));
                                        a.add_rr(Reg::Rax, Reg::R8);
                                        a.cmp_m8_imm8(Mem::Base(Reg::Rax, extra.map_entry_val_off + VAL_OFF_TAG), TAG_UNDEFINED);
                                        a.jcc(Cond::Ne, slow_call);
                                        a.mov_rm(Reg::R9, Mem::Base(gpr_set, extra.map_live_off));
                                        a.dec_r(Reg::R9);
                                        a.mov_rm(Reg::R8, Mem::Base(gpr_set, extra.map_entries_off + layout.vec_len));
                                        a.sub_rr(Reg::R8, Reg::R9);
                                        a.cmp_r_imm32(Reg::R8, 8);
                                        a.jcc(Cond::Be, no_compact);
                                        a.cmp_rr(Reg::R8, Reg::R9);
                                        a.jcc(Cond::A, slow_call);
                                        a.bind(no_compact);
                                        a.mov_m32_imm32(Mem::Scaled(Reg::Rcx, Reg::R10, 4, 0), 0);
                                        a.mov_m8_imm8(Mem::Base(Reg::Rax, extra.map_entry_key_off), extra.map_key_empty_tag);
                                        a.mov_mr(Mem::Base(gpr_set, extra.map_live_off), Reg::R9);
                                        a.mov_r_imm32(dst_g, 1);
                                        a.jmp(done_all);
                                    }
                                    a.bind(slow_call);
                                    a.cmp32_r_imm32(Reg::R10, max_n as i32);
                                    a.jcc(Cond::Ae, slow);
                                    a.mov_r_imm64(Reg::Rax, prefix_hi);
                                    a.or_rr(Reg::R10, Reg::Rax);
                                    emit_save_for_c_call(&mut a, &save_xmms, &save_gprs);
                                    a.mov_rr(C_ARG_REGS[0], gpr_set);
                                    a.mov_rr(C_ARG_REGS[1], Reg::R10);
                                    let fptr = if is_del {
                                        jit_map_delete_short_prefix_u32 as *const () as usize as u64
                                    } else {
                                        jit_map_has_short_prefix_u32 as *const () as usize as u64
                                    };
                                    a.mov_r_imm64(Reg::Rax, fptr);
                                    a.call_r(Reg::Rax);
                                    a.jmp(done_call);
                                    a.bind(slow);
                                    a.mov_r_imm64(Reg::Rax, (ci as u64) << 32);
                                    a.or_rr(Reg::R10, Reg::Rax);
                                    emit_save_for_c_call(&mut a, &save_xmms, &save_gprs);
                                    a.mov_rr(C_ARG_REGS[0], R_CTX);
                                    a.mov_rr(C_ARG_REGS[1], gpr_set);
                                    a.mov_rr(C_ARG_REGS[2], Reg::R10);
                                    let fptr = if is_del {
                                        jit_map_delete_prefix_u32 as *const () as usize as u64
                                    } else {
                                        jit_map_has_prefix_u32 as *const () as usize as u64
                                    };
                                    a.mov_r_imm64(Reg::Rax, fptr);
                                    a.call_r(Reg::Rax);
                                    a.bind(done_call);
                                    emit_restore_after_c_call(&mut a, &save_xmms, &save_gprs);
                                    a.mov32_rr(dst_g, Reg::Rax);
                                    a.bind(done_all);
                                    vstack.push(VSlot::Bool(dst_g));
                                    continue;
                                } else {
                                    a.mov32_rr(Reg::R10, key_g);
                                    a.mov_r_imm64(Reg::Rax, (ci as u64) << 32);
                                    a.or_rr(Reg::R10, Reg::Rax);
                                    emit_save_for_c_call(&mut a, &save_xmms, &save_gprs);
                                    a.mov_rr(C_ARG_REGS[0], R_CTX);
                                    a.mov_rr(C_ARG_REGS[1], gpr_set);
                                    a.mov_rr(C_ARG_REGS[2], Reg::R10);
                                    let fptr = if is_del {
                                        jit_map_delete_prefix_u32 as *const () as usize as u64
                                    } else {
                                        jit_map_has_prefix_u32 as *const () as usize as u64
                                    };
                                    a.mov_r_imm64(Reg::Rax, fptr);
                                    a.call_r(Reg::Rax);
                                }
                                emit_restore_after_c_call(&mut a, &save_xmms, &save_gprs);
                                a.mov32_rr(dst_g, Reg::Rax);
                            }
                            VSlot::Gpr(key_g, _) => {
                                let extra = extra_layout();
                                let slow_num = a.label();
                                let done = a.label();
                                a.mov_rr(Reg::Rax, key_g);
                                a.cmp_r_imm32(Reg::Rax, crate::heap::INT_BITS_MAX as i32);
                                a.jcc(Cond::Ae, slow_num);
                                if !is_del {
                                    let ret_false = a.label();
                                    a.mov_rr(Reg::Rcx, Reg::Rax);
                                    a.shr32_r_imm8(Reg::Rax, 6);
                                    a.cmp_r_m64(Reg::Rax, Mem::Base(gpr_set, extra.map_int_bits_off + layout.vec_len));
                                    a.jcc(Cond::Ae, ret_false);
                                    a.mov_rm(Reg::R10, Mem::Base(gpr_set, extra.map_int_bits_off + layout.vec_ptr));
                                    a.mov_rm(Reg::Rax, Mem::Scaled(Reg::R10, Reg::Rax, 8, 0));
                                    a.shr_r_cl(Reg::Rax);
                                    a.and32_r_imm32(Reg::Rax, 1);
                                    a.mov32_rr(dst_g, Reg::Rax);
                                    a.jmp(done);
                                    a.bind(ret_false);
                                    a.xor32_rr(dst_g, dst_g);
                                    a.jmp(done);
                                } else {
                                    let slow_small = a.label();
                                    let is_present = a.label();
                                    a.cmp_r_m64(Reg::Rax, Mem::Base(gpr_set, extra.map_int_slots_off + layout.vec_len));
                                    a.jcc(Cond::Ae, slow_small);
                                    a.mov_rm(Reg::R10, Mem::Base(gpr_set, extra.map_int_slots_off + layout.vec_ptr));
                                    a.mov32_rm(Reg::R8, Mem::Scaled(Reg::R10, Reg::Rax, 4, 0));
                                    a.test32_rr(Reg::R8, Reg::R8);
                                    a.jcc(Cond::Ne, is_present);
                                    a.xor32_rr(dst_g, dst_g);
                                    a.jmp(done);
                                    a.bind(is_present);
                                    if extra.map_entry_size == 32 {
                                        // Inline Set small-int delete when compaction is guaranteed not needed
                                        // (`dead <= 8 || dead <= new_live`); Set entries hold `Int` + `Undefined` (no Drop).
                                        let no_compact = a.label();
                                        a.mov_rm(Reg::R9, Mem::Base(gpr_set, extra.map_live_off));
                                        a.dec_r(Reg::R9);
                                        a.mov_rm(Reg::Rcx, Mem::Base(gpr_set, extra.map_entries_off + layout.vec_len));
                                        a.sub_rr(Reg::Rcx, Reg::R9);
                                        a.cmp_r_imm32(Reg::Rcx, 8);
                                        a.jcc(Cond::Be, no_compact);
                                        a.cmp_rr(Reg::Rcx, Reg::R9);
                                        a.jcc(Cond::A, slow_small);
                                        a.bind(no_compact);
                                        a.mov_m32_imm32(Mem::Scaled(Reg::R10, Reg::Rax, 4, 0), 0);
                                        a.dec_r(Reg::R8);
                                        a.shl_r_imm8(Reg::R8, 5);
                                        a.mov_rm(Reg::Rcx, Mem::Base(gpr_set, extra.map_entries_off + layout.vec_ptr));
                                        a.add_rr(Reg::R8, Reg::Rcx);
                                        a.mov_m8_imm8(Mem::Base(Reg::R8, extra.map_entry_key_off), extra.map_key_empty_tag);
                                        a.mov_mr(Mem::Base(gpr_set, extra.map_live_off), Reg::R9);
                                        a.mov_rr(Reg::Rcx, Reg::Rax);
                                        a.shr32_r_imm8(Reg::Rax, 6);
                                        a.mov_r_imm32(Reg::R9, 1);
                                        a.shl_r_cl(Reg::R9);
                                        a.not_r(Reg::R9);
                                        a.mov_rm(Reg::R10, Mem::Base(gpr_set, extra.map_int_bits_off + layout.vec_ptr));
                                        a.mov_rm(Reg::R8, Mem::Scaled(Reg::R10, Reg::Rax, 8, 0));
                                        a.and_rr(Reg::R8, Reg::R9);
                                        a.mov_mr(Mem::Scaled(Reg::R10, Reg::Rax, 8, 0), Reg::R8);
                                        a.mov_r_imm32(dst_g, 1);
                                        a.jmp(done);
                                    }
                                    a.bind(slow_small);
                                    a.mov_rr(Reg::R10, Reg::Rax);
                                    emit_save_for_c_call(&mut a, &save_xmms, &save_gprs);
                                    a.mov_rr(C_ARG_REGS[0], gpr_set);
                                    a.mov_rr(C_ARG_REGS[1], Reg::R10);
                                    a.mov_r_imm64(Reg::Rax, jit_map_delete_small_int as *const () as usize as u64);
                                    a.call_r(Reg::Rax);
                                    emit_restore_after_c_call(&mut a, &save_xmms, &save_gprs);
                                    a.mov32_rr(dst_g, Reg::Rax);
                                    a.jmp(done);
                                }
                                a.bind(slow_num);
                                let key_xmm = emit_slot_to_xmm(&mut a, arg0, XMM_TMP1)?;
                                a.movq_rx(Reg::R10, key_xmm);
                                emit_save_for_c_call(&mut a, &save_xmms, &save_gprs);
                                a.mov_rr(C_ARG_REGS[0], gpr_set);
                                a.mov_rr(C_ARG_REGS[1], Reg::R10);
                                let fptr = if is_del {
                                    jit_map_delete_num as *const () as usize as u64
                                } else {
                                    jit_map_has_num as *const () as usize as u64
                                };
                                a.mov_r_imm64(Reg::Rax, fptr);
                                a.call_r(Reg::Rax);
                                emit_restore_after_c_call(&mut a, &save_xmms, &save_gprs);
                                a.mov32_rr(dst_g, Reg::Rax);
                                a.bind(done);
                            }
                            _ => return None,
                        }
                        vstack.push(VSlot::Bool(dst_g));
                    }
                    _ => return None,
                }
            }

            Op::Call(2) => {
                let arg1 = vstack.pop()?;
                let arg0 = vstack.pop()?;
                let this_slot = vstack.pop()?;
                let fn_slot = vstack.pop()?;
                if let (VSlot::GlobalFn(gi), VSlot::Undef) = (fn_slot, this_slot) {
                    emit_inlined_global_fn(
                        &mut a,
                        &mut cold,
                        &mut vstack,
                        &global_fns[gi].proto,
                        &[arg0, arg1],
                        0,
                        &global_nums,
                        &global_fns,
                        c_one,
                        c_neg_mask,
                    )?;
                    continue;
                }
                let VSlot::Obj(hi_this) = this_slot else { return None };
                if let VSlot::JsMethodFn(hi_fn, mi) = fn_slot {
                    if hi_fn != hi_this {
                        return None;
                    }
                    emit_inlined_method(
                        &mut a,
                        &mut cold,
                        &mut vstack,
                        layout,
                        hi_this,
                        &inlined_methods[mi].proto,
                        &[arg0, arg1],
                        0,
                        &hoisted,
                        &method_prop_slots,
                        &inlined_methods,
                        c_one,
                        c_neg_mask,
                    )?;
                    continue;
                }
                match fn_slot {
                    VSlot::MapFn(hi_fn, MapOp::Set) if hi_fn == hi_this => {
                        let HoistKind::MapOps { gpr_map, .. } = hoisted[hi_this].kind else { return None };
                        let (save_xmms, save_gprs) = collect_call_saves(&num_map, &global_nums, &promoted_props, &hoisted_consts, &vstack);
                        let val_xmm = emit_slot_to_xmm(&mut a, arg1, XMM_TMP2)?;
                        a.movsd_xx(XMM_TMP2, val_xmm);
                        match arg0 {
                            VSlot::PrefixU32(ci, key_g) => {
                                if let Some((prefix_hi, max_n)) = short_prefix_const_info(proto, ci) {
                                    let extra = extra_layout();
                                    let prefix_tag = (prefix_hi >> 32) as u32;
                                    let slow_call = a.label();
                                    let slow_prefix = a.label();
                                    let insert_fresh = a.label();
                                    let done_call = a.label();
                                    let done_all = a.label();
                                    // Inline O(1) `prefix_slots` update + fresh-insert fast path (zero C-ABI call!).
                                    a.mov32_rr(Reg::R10, key_g);
                                    a.cmp_m32_imm32(Mem::Base(gpr_map, extra.map_prefix_tag_off), prefix_tag);
                                    a.jcc(Cond::Ne, slow_call);
                                    a.cmp_r_m64(Reg::R10, Mem::Base(gpr_map, extra.map_prefix_slots_off + layout.vec_len));
                                    a.jcc(Cond::Ae, slow_call);
                                    a.mov_rm(Reg::Rcx, Mem::Base(gpr_map, extra.map_prefix_slots_off + layout.vec_ptr));
                                    a.mov32_rm(Reg::Rax, Mem::Scaled(Reg::Rcx, Reg::R10, 4, 0));
                                    a.test32_rr(Reg::Rax, Reg::Rax);
                                    a.jcc(Cond::E, insert_fresh);
                                    a.sub_r_imm32(Reg::Rax, 1);
                                    if extra.map_entry_size == 32 {
                                        a.shl_r_imm8(Reg::Rax, 5);
                                    } else {
                                        a.imul_r_imm32(Reg::Rax, Reg::Rax, extra.map_entry_size);
                                    }
                                    a.mov_rm(Reg::R8, Mem::Base(gpr_map, extra.map_entries_off + layout.vec_ptr));
                                    a.add_rr(Reg::Rax, Reg::R8);
                                    a.cmp_m8_imm8(Mem::Base(Reg::Rax, extra.map_entry_val_off + VAL_OFF_TAG), TAG_NUMBER);
                                    a.jcc(Cond::Ne, slow_call);
                                    a.movsd_mx(Mem::Base(Reg::Rax, extra.map_entry_val_off + VAL_OFF_NUM), XMM_TMP2);
                                    a.jmp(done_all);
                                    a.bind(insert_fresh);
                                    if extra.map_entry_size == 32 {
                                        a.mov_rm(Reg::R8, Mem::Base(gpr_map, extra.map_entries_off + layout.vec_len));
                                        a.cmp_r_m64(Reg::R8, Mem::Base(gpr_map, extra.map_entries_off + layout.vec_cap));
                                        a.jcc(Cond::Ae, slow_call);
                                        a.mov_rr(Reg::R9, Reg::R8);
                                        a.shl_r_imm8(Reg::R9, 5);
                                        a.mov_rm(Reg::Rax, Mem::Base(gpr_map, extra.map_entries_off + layout.vec_ptr));
                                        a.add_rr(Reg::R9, Reg::Rax);
                                        a.mov_m8_imm8(Mem::Base(Reg::R9, extra.map_entry_key_off), extra.map_key_prefix_u32_tag);
                                        a.mov_r_imm64(Reg::Rax, prefix_hi);
                                        a.or_rr(Reg::Rax, Reg::R10);
                                        a.mov_mr(
                                            Mem::Base(Reg::R9, extra.map_entry_key_off + extra.map_key_prefix_u32_payload_off),
                                            Reg::Rax,
                                        );
                                        a.mov_m8_imm8(Mem::Base(Reg::R9, extra.map_entry_val_off + VAL_OFF_TAG), TAG_NUMBER);
                                        a.movsd_mx(Mem::Base(Reg::R9, extra.map_entry_val_off + VAL_OFF_NUM), XMM_TMP2);
                                        a.inc_r(Reg::R8);
                                        a.mov_mr(Mem::Base(gpr_map, extra.map_entries_off + layout.vec_len), Reg::R8);
                                        a.mov32_mr(Mem::Scaled(Reg::Rcx, Reg::R10, 4, 0), Reg::R8);
                                        a.mov_rm(Reg::R8, Mem::Base(gpr_map, extra.map_live_off));
                                        a.inc_r(Reg::R8);
                                        a.mov_mr(Mem::Base(gpr_map, extra.map_live_off), Reg::R8);
                                        a.jmp(done_all);
                                    }
                                    a.bind(slow_call);
                                    a.cmp32_r_imm32(Reg::R10, max_n as i32);
                                    a.jcc(Cond::Ae, slow_prefix);
                                    a.mov_r_imm64(Reg::Rax, prefix_hi);
                                    a.or_rr(Reg::R10, Reg::Rax);
                                    emit_save_for_c_call(&mut a, &save_xmms, &save_gprs);
                                    a.mov_rr(C_ARG_REGS[0], R_CTX);
                                    a.mov_rr(C_ARG_REGS[1], gpr_map);
                                    a.mov_rr(C_ARG_REGS[2], Reg::R10);
                                    a.movq_rx(C_ARG_REGS[3], XMM_TMP2);
                                    a.mov_r_imm64(Reg::Rax, jit_map_set_short_prefix_u32 as *const () as usize as u64);
                                    a.call_r(Reg::Rax);
                                    a.jmp(done_call);
                                    a.bind(slow_prefix);
                                    a.mov_r_imm64(Reg::Rax, (ci as u64) << 32);
                                    a.or_rr(Reg::R10, Reg::Rax);
                                    emit_save_for_c_call(&mut a, &save_xmms, &save_gprs);
                                    a.mov_rr(C_ARG_REGS[0], R_CTX);
                                    a.mov_rr(C_ARG_REGS[1], gpr_map);
                                    a.mov_rr(C_ARG_REGS[2], Reg::R10);
                                    a.movq_rx(C_ARG_REGS[3], XMM_TMP2);
                                    a.mov_r_imm64(Reg::Rax, jit_map_set_prefix_u32 as *const () as usize as u64);
                                    a.call_r(Reg::Rax);
                                    a.bind(done_call);
                                    emit_restore_after_c_call(&mut a, &save_xmms, &save_gprs);
                                    a.bind(done_all);
                                    vstack.push(VSlot::Obj(hi_this));
                                    continue;
                                } else {
                                    a.mov32_rr(Reg::R10, key_g);
                                    a.mov_r_imm64(Reg::Rax, (ci as u64) << 32);
                                    a.or_rr(Reg::R10, Reg::Rax);
                                    emit_save_for_c_call(&mut a, &save_xmms, &save_gprs);
                                    a.mov_rr(C_ARG_REGS[0], R_CTX);
                                    a.mov_rr(C_ARG_REGS[1], gpr_map);
                                    a.mov_rr(C_ARG_REGS[2], Reg::R10);
                                    a.movq_rx(C_ARG_REGS[3], XMM_TMP2);
                                    a.mov_r_imm64(Reg::Rax, jit_map_set_prefix_u32 as *const () as usize as u64);
                                    a.call_r(Reg::Rax);
                                }
                            }
                            VSlot::Num(_) | VSlot::Gpr(_, _) => {
                                let key_xmm = emit_slot_to_xmm(&mut a, arg0, XMM_TMP1)?;
                                a.movq_rx(Reg::R10, key_xmm);
                                emit_save_for_c_call(&mut a, &save_xmms, &save_gprs);
                                a.mov_rr(C_ARG_REGS[0], R_CTX);
                                a.mov_rr(C_ARG_REGS[1], gpr_map);
                                a.mov_rr(C_ARG_REGS[2], Reg::R10);
                                a.movq_rx(C_ARG_REGS[3], XMM_TMP2);
                                a.mov_r_imm64(Reg::Rax, jit_map_set_num as *const () as usize as u64);
                                a.call_r(Reg::Rax);
                            }
                            _ => return None,
                        }
                        emit_restore_after_c_call(&mut a, &save_xmms, &save_gprs);
                        vstack.push(VSlot::Obj(hi_this));
                    }
                    VSlot::MathFn(hi_fn, MathOp::Imul) if hi_fn == hi_this => {
                        match arg0 {
                            VSlot::Gpr(g, _) => a.mov32_rr(Reg::R9, g),
                            VSlot::Num(x) => emit_opt_to_int32(&mut a, &mut cold, Reg::R9, x),
                            _ => return None,
                        }
                        match arg1 {
                            VSlot::Gpr(g, _) => a.mov32_rr(Reg::Rcx, g),
                            VSlot::Num(x) => emit_opt_to_int32(&mut a, &mut cold, Reg::Rcx, x),
                            _ => return None,
                        }
                        a.imul32_rr(Reg::R9, Reg::Rcx);
                        if allow_int_slots {
                            if let Some(dst_g) = next_vstack_gpr(&vstack) {
                                a.movsxd_rr(dst_g, Reg::R9);
                                vstack.push(VSlot::Gpr(dst_g, IntRange::I32));
                                continue;
                            }
                        }
                        let dst = next_num_xmm(&vstack)?;
                        a.cvtsi2sd32(dst, Reg::R9);
                        vstack.push(VSlot::Num(dst));
                    }
                    VSlot::MathFn(hi_fn, mop @ (MathOp::Min | MathOp::Max)) if hi_fn == hi_this => {
                        let is_max = matches!(mop, MathOp::Max);
                        // Fast exact integer path when both operands are exact integer GPRs (never NaN / -0.0).
                        if allow_int_slots {
                            if let (VSlot::Gpr(ga, ra), VSlot::Gpr(gb, rb)) = (arg0, arg1) {
                                if let Some(dst_g) = next_vstack_gpr(&vstack) {
                                    let take_a = a.label();
                                    let done = a.label();
                                    a.cmp_rr(ga, gb);
                                    a.jcc(if is_max { Cond::Ge } else { Cond::Le }, take_a);
                                    a.mov_rr(dst_g, gb);
                                    a.jmp(done);
                                    a.bind(take_a);
                                    a.mov_rr(dst_g, ga);
                                    a.bind(done);
                                    let res_range = if matches!((ra, rb), (IntRange::I32, IntRange::I32)) {
                                        IntRange::I32
                                    } else if matches!((ra, rb), (IntRange::U32, IntRange::U32)) {
                                        IntRange::U32
                                    } else {
                                        IntRange::Safe50
                                    };
                                    vstack.push(VSlot::Gpr(dst_g, res_range));
                                    continue;
                                }
                            }
                        }
                        let dst = next_num_xmm(&vstack)?;
                        let xa = emit_slot_to_xmm(&mut a, arg0, XMM_TMP1)?;
                        let xb = emit_slot_to_xmm(&mut a, arg1, XMM_TMP2)?;
                        let is_nan = a.label();
                        let take_a = a.label();
                        let take_b = a.label();
                        let done = a.label();
                        a.ucomisd_xx(xa, xb);
                        a.jcc(Cond::P, is_nan);
                        a.jcc(if is_max { Cond::A } else { Cond::B }, take_a);
                        a.jcc(if is_max { Cond::B } else { Cond::A }, take_b);
                        // Numerically equal (handles `(-0, +0)` and `(+0, -0)` exactly!):
                        // max(+0, -0) = +0 (bit AND), min(+0, -0) = -0 (bit OR); for x == y != 0, x & x == x | x == x.
                        a.movq_rx(Reg::Rax, xa);
                        a.movq_rx(Reg::Rcx, xb);
                        if is_max {
                            a.and_rr(Reg::Rax, Reg::Rcx);
                        } else {
                            a.or_rr(Reg::Rax, Reg::Rcx);
                        }
                        a.movq_xr(dst, Reg::Rax);
                        a.jmp(done);
                        a.bind(take_a);
                        a.movsd_xx(dst, xa);
                        a.jmp(done);
                        a.bind(take_b);
                        a.movsd_xx(dst, xb);
                        a.jmp(done);
                        a.bind(is_nan);
                        a.movsd_x_label(dst, c_nan);
                        a.bind(done);
                        vstack.push(VSlot::Num(dst));
                    }
                    _ => return None,
                }
            }

            Op::GetProp(ic) => {
                let deopt = make_deopt(&mut a, &mut cold, pc, &vstack);
                let base = vstack.pop()?;
                match base {
                    VSlot::DynObjReg(di) => {
                        let dr = dyn_obj_regs[di];
                        let pslot = *resolved_ic_slots.get(&ic)? as i32;
                        let dst = next_num_xmm(&vstack)?;
                        if !dyn_non_null[di] {
                            a.test_rr(dr.gpr_vals, dr.gpr_vals);
                            a.jcc(Cond::E, deopt);
                            dyn_non_null[di] = true;
                        }
                        let all_wd = matches!(
                            hoisted[dr.arr_hi].kind,
                            HoistKind::DenseArrayOfObjs { all_writable_data: true, .. }
                        );
                        let pre_verified = matches!(
                            hoisted[dr.arr_hi].kind,
                            HoistKind::DenseArrayOfObjs { verified_num_mask, .. }
                                if (pslot as u32) < 64 && (verified_num_mask & (1u64 << pslot)) != 0
                        );
                        let poff = pslot * layout.prop_size + layout.prop_slot;
                        let voff = poff + layout.slot_data_val_off;
                        if !pre_verified && !dyn_num_slots.contains(&(di, pslot)) {
                            if !all_wd {
                                a.cmp_m8_imm8(Mem::Base(dr.gpr_vals, poff + layout.slot_tag_off), layout.slot_tag_data);
                                a.jcc(Cond::Ne, deopt);
                            }
                            a.cmp_m8_imm8(Mem::Base(dr.gpr_vals, voff + VAL_OFF_TAG), TAG_NUMBER);
                            a.jcc(Cond::Ne, deopt);
                            dyn_num_slots.push((di, pslot));
                        }
                        a.movsd_xm(dst, Mem::Base(dr.gpr_vals, voff + VAL_OFF_NUM));
                        vstack.push(VSlot::Num(dst));
                    }
                    VSlot::DynObjTmp { arr_hi, gpr_vals, .. } => {
                        let pslot = *resolved_ic_slots.get(&ic)? as i32;
                        let dst = next_num_xmm(&vstack)?;
                        let all_wd = matches!(
                            hoisted[arr_hi].kind,
                            HoistKind::DenseArrayOfObjs { all_writable_data: true, .. }
                        );
                        let pre_verified = matches!(
                            hoisted[arr_hi].kind,
                            HoistKind::DenseArrayOfObjs { verified_num_mask, .. }
                                if (pslot as u32) < 64 && (verified_num_mask & (1u64 << pslot)) != 0
                        );
                        let poff = pslot * layout.prop_size + layout.prop_slot;
                        let voff = poff + layout.slot_data_val_off;
                        if !pre_verified {
                            if !all_wd {
                                a.cmp_m8_imm8(Mem::Base(gpr_vals, poff + layout.slot_tag_off), layout.slot_tag_data);
                                a.jcc(Cond::Ne, deopt);
                            }
                            a.cmp_m8_imm8(Mem::Base(gpr_vals, voff + VAL_OFF_TAG), TAG_NUMBER);
                            a.jcc(Cond::Ne, deopt);
                        }
                        a.movsd_xm(dst, Mem::Base(gpr_vals, voff + VAL_OFF_NUM));
                        vstack.push(VSlot::Num(dst));
                    }
                    VSlot::Obj(hi) => {
                        if allow_int_slots {
                            if let Some(gpr_len) = hoisted_length_gpr(proto, &hoisted[hi], ic) {
                                vstack.push(VSlot::Gpr(gpr_len, IntRange::U32));
                                continue;
                            }
                            if let HoistKind::DenseArrayPush { gpr_obj, cached, .. } = hoisted[hi].kind {
                                if proto.ics.get(ic as usize).is_some_and(|e| e.name == atoms::LENGTH) {
                                    if let Some(vg) = next_vstack_gpr(&vstack) {
                                        if let Some((_, gpr_len, _)) = cached {
                                            a.mov32_rr(vg, gpr_len);
                                        } else {
                                            let arr_len_off = layout.obj_kind + layout.kind_array_off + layout.arr_len;
                                            a.mov32_rm(vg, Mem::Base(gpr_obj, arr_len_off));
                                        }
                                        vstack.push(VSlot::Gpr(vg, IntRange::U32));
                                        continue;
                                    }
                                }
                            }
                        }
                        if let Some(&pslot) = resolved_ic_slots.get(&ic) {
                            if let Some(pp) = promoted_props.iter().find(|p| p.hoist_idx == hi && p.slot == pslot) {
                                let dst = next_num_xmm(&vstack)?;
                                a.movsd_xx(dst, pp.xmm);
                                vstack.push(VSlot::Num(dst));
                                continue;
                            }
                        }
                        let dst = next_num_xmm(&vstack)?;
                        emit_hoisted_prop_read(&mut a, layout, proto, &resolved_ic_slots, &hoisted[hi], ic, dst, deopt)?;
                        vstack.push(VSlot::Num(dst));
                    }
                    _ => return None,
                }
            }

            Op::SetProp(ic) | Op::SetPropPop(ic) => {
                let keep = matches!(op, Op::SetProp(_));
                let deopt = make_deopt(&mut a, &mut cold, pc, &vstack);
                let val_slot = vstack.pop()?;
                let base_slot = vstack.pop()?;
                let pslot = *resolved_ic_slots.get(&ic)?;
                let val_xmm = emit_slot_to_xmm(&mut a, val_slot, XMM_TMP2)?;
                match base_slot {
                    VSlot::Obj(hi) => {
                        let HoistKind::ShapedObj { gpr_vals: Some(gpr_vals), .. } = hoisted[hi].kind else { return None };
                        if let Some(pp) = promoted_props.iter().find(|p| p.hoist_idx == hi && p.slot == pslot) {
                            a.movsd_xx(pp.xmm, val_xmm);
                        } else {
                            let off = (pslot as i32) * layout.prop_size + layout.prop_slot + layout.slot_data_val_off + VAL_OFF_NUM;
                            a.movsd_mx(Mem::Base(gpr_vals, off), val_xmm);
                        }
                    }
                    VSlot::DynObjReg(di) => {
                        let dr = dyn_obj_regs[di];
                        if !dyn_non_null[di] {
                            a.test_rr(dr.gpr_vals, dr.gpr_vals);
                            a.jcc(Cond::E, deopt);
                            dyn_non_null[di] = true;
                        }
                        let all_wd = matches!(
                            hoisted[dr.arr_hi].kind,
                            HoistKind::DenseArrayOfObjs { all_writable_data: true, .. }
                        );
                        let pre_verified = matches!(
                            hoisted[dr.arr_hi].kind,
                            HoistKind::DenseArrayOfObjs { verified_num_mask, .. }
                                if pslot < 64 && (verified_num_mask & (1u64 << pslot)) != 0
                        );
                        let base_off = (pslot as i32) * layout.prop_size;
                        let voff = base_off + layout.prop_slot + layout.slot_data_val_off;
                        if !pre_verified && !dyn_num_slots.contains(&(di, pslot as i32)) {
                            if !all_wd {
                                a.cmp_m8_imm8(Mem::Base(dr.gpr_vals, base_off + layout.prop_slot + layout.slot_tag_off), layout.slot_tag_data);
                                a.jcc(Cond::Ne, deopt);
                            }
                            // Must only overwrite an existing `TAG_NUMBER` so we NEVER leak an `Rc` string/BigInt!
                            a.cmp_m8_imm8(Mem::Base(dr.gpr_vals, voff + VAL_OFF_TAG), TAG_NUMBER);
                            a.jcc(Cond::Ne, deopt);
                            dyn_num_slots.push((di, pslot as i32));
                        }
                        if !all_wd {
                            a.test_m8_imm8(Mem::Base(dr.gpr_vals, base_off + layout.prop_flags), W);
                            a.jcc(Cond::E, deopt);
                        }
                        a.movsd_mx(Mem::Base(dr.gpr_vals, voff + VAL_OFF_NUM), val_xmm);
                    }
                    VSlot::DynObjTmp { arr_hi, gpr_vals, .. } => {
                        let all_wd = matches!(
                            hoisted[arr_hi].kind,
                            HoistKind::DenseArrayOfObjs { all_writable_data: true, .. }
                        );
                        let pre_verified = matches!(
                            hoisted[arr_hi].kind,
                            HoistKind::DenseArrayOfObjs { verified_num_mask, .. }
                                if pslot < 64 && (verified_num_mask & (1u64 << pslot)) != 0
                        );
                        let base_off = (pslot as i32) * layout.prop_size;
                        let voff = base_off + layout.prop_slot + layout.slot_data_val_off;
                        if !pre_verified {
                            if !all_wd {
                                a.cmp_m8_imm8(Mem::Base(gpr_vals, base_off + layout.prop_slot + layout.slot_tag_off), layout.slot_tag_data);
                                a.jcc(Cond::Ne, deopt);
                                a.test_m8_imm8(Mem::Base(gpr_vals, base_off + layout.prop_flags), W);
                                a.jcc(Cond::E, deopt);
                            }
                            a.cmp_m8_imm8(Mem::Base(gpr_vals, voff + VAL_OFF_TAG), TAG_NUMBER);
                            a.jcc(Cond::Ne, deopt);
                        }
                        a.movsd_mx(Mem::Base(gpr_vals, voff + VAL_OFF_NUM), val_xmm);
                    }
                    _ => return None,
                }
                if keep {
                    let dst = next_num_xmm(&vstack)?;
                    a.movsd_xx(dst, val_xmm);
                    vstack.push(VSlot::Num(dst));
                }
            }

            // ---- Hoisted TypedArray & Dense Array element access ----
            Op::GetElem => {
                let deopt = make_deopt(&mut a, &mut cold, pc, &vstack);
                let idx_slot = vstack.pop()?;
                let VSlot::Obj(hi) = vstack.pop()? else { return None };
                let idx_reg = match idx_slot {
                    VSlot::Gpr(g, _) => g,
                    VSlot::Num(idx_xmm) => {
                        a.cvttsd2si64(Reg::Rax, idx_xmm);
                        a.test_rr(Reg::Rax, Reg::Rax);
                        a.jcc(Cond::S, deopt);
                        a.cvtsi2sd64(XMM_TMP1, Reg::Rax);
                        a.ucomisd_xx(idx_xmm, XMM_TMP1);
                        a.jcc(Cond::P, deopt);
                        a.jcc(Cond::Ne, deopt);
                        Reg::Rax
                    }
                    _ => return None,
                };

                let bce_ok = matches!(idx_slot, VSlot::Gpr(g, _) if bce_pairs.iter().any(|&(_, cg, chi)| cg == g && chi == hi));
                match hoisted[hi].kind {
                    HoistKind::Float64Array { gpr_data, gpr_len } => {
                        let dst = next_num_xmm(&vstack)?;
                        if !bce_ok {
                            a.cmp_rr(idx_reg, gpr_len);
                            a.jcc(Cond::Ae, deopt);
                        }
                        a.movsd_xm(dst, Mem::Scaled(gpr_data, idx_reg, 8, 0));
                        vstack.push(VSlot::Num(dst));
                    }
                    HoistKind::Int32Array { gpr_data, gpr_len } => {
                        if !bce_ok {
                            a.cmp_rr(idx_reg, gpr_len);
                            a.jcc(Cond::Ae, deopt);
                        }
                        if allow_int_slots {
                            if let Some(dst_g) = next_vstack_gpr(&vstack) {
                                a.movsxd_rm(dst_g, Mem::Scaled(gpr_data, idx_reg, 4, 0));
                                vstack.push(VSlot::Gpr(dst_g, IntRange::I32));
                                continue;
                            }
                        }
                        let dst = next_num_xmm(&vstack)?;
                        a.movsxd_rm(Reg::Rcx, Mem::Scaled(gpr_data, idx_reg, 4, 0));
                        a.cvtsi2sd64(dst, Reg::Rcx);
                        vstack.push(VSlot::Num(dst));
                    }
                    HoistKind::DenseArray { gpr_elems, gpr_len } => {
                        let dst = next_num_xmm(&vstack)?;
                        let pinned_idx = matches!(idx_slot, VSlot::Gpr(g, _) if !VSTACK_GPRS.contains(&g));
                        let already_proven = pinned_idx && dense_num_elems.contains(&(hi, idx_reg));
                        if !bce_ok && !already_proven {
                            a.cmp_rr(idx_reg, gpr_len);
                            a.jcc(Cond::Ae, deopt);
                        }
                        a.mov_rr(Reg::Rax, idx_reg);
                        a.shl_r_imm8(Reg::Rax, 4);
                        a.add_rr(Reg::Rax, gpr_elems);
                        if !already_proven {
                            a.cmp_m8_imm8(Mem::Base(Reg::Rax, VAL_OFF_TAG), TAG_NUMBER);
                            a.jcc(Cond::Ne, deopt);
                            if pinned_idx {
                                dense_num_elems.push((hi, idx_reg));
                            }
                        }
                        a.movsd_xm(dst, Mem::Base(Reg::Rax, VAL_OFF_NUM));
                        if pinned_idx {
                            last_dense_rax = Some((hi, idx_reg));
                        }
                        vstack.push(VSlot::Num(dst));
                    }
                    HoistKind::DenseArrayOfObjs { gpr_elems, gpr_len, elem_shape, verified_num_mask, .. } => {
                        if gpr_in_vstack(&vstack, Reg::R11) || gpr_in_vstack(&vstack, Reg::Rdx) {
                            return None;
                        }
                        if !bce_ok {
                            a.cmp_rr(idx_reg, gpr_len);
                            a.jcc(Cond::Ae, deopt);
                        }
                        if verified_num_mask != 0 {
                            // `gpr_elems` points to the flat 8-byte `DENSE_OBJ_CACHE.vals` (`*mut Prop`) table:
                            // load directly into `dr.gpr_vals` in 1 instruction when immediately followed by `SetReg(p)`!
                            let direct_dst = active.get(active_idx + 1).and_then(|&np| {
                                if is_jump_target[active_idx + 1] {
                                    return None;
                                }
                                if let Op::SetReg(s) = proto.ops[np] {
                                    let di = dyn_reg_idx(s)?;
                                    if dyn_obj_regs[di].arr_hi == hi && dyn_obj_deferred[di] {
                                        return Some(dyn_obj_regs[di].gpr_vals);
                                    }
                                }
                                None
                            });
                            let dst_vals = direct_dst.unwrap_or(Reg::R11);
                            a.mov_rm(dst_vals, Mem::Scaled(gpr_elems, idx_reg, 8, 0));
                            vstack.push(VSlot::DynObjTmp { arr_hi: hi, gpr_vals: dst_vals, gpr_id: Reg::Rdx });
                        } else {
                            a.mov_rr(Reg::Rax, idx_reg);
                            a.shl_r_imm8(Reg::Rax, 4);
                            a.add_rr(Reg::Rax, gpr_elems);
                            a.cmp_m8_imm8(Mem::Base(Reg::Rax, VAL_OFF_TAG), TAG_OBJECT);
                            a.jcc(Cond::Ne, deopt);
                            a.mov32_rm(Reg::R8, Mem::Base(Reg::Rax, VAL_OFF_OBJ));
                            a.cmp_r_m64(Reg::R8, Mem::Base(R_CTX, CTX_OFF_OBJS_LEN));
                            a.jcc(Cond::Ae, deopt);
                            a.imul_r_imm32(Reg::R9, Reg::R8, layout.obj_size);
                            a.mov_rm(Reg::Rcx, Mem::Base(R_CTX, CTX_OFF_OBJS_PTR));
                            a.add_rr(Reg::R9, Reg::Rcx);
                            a.cmp_m8_imm8(Mem::Base(Reg::R9, layout.obj_has_host_hooks), 0);
                            a.jcc(Cond::Ne, deopt);
                            a.cmp_m8_imm8(Mem::Base(Reg::R9, layout.obj_kind + layout.kind_tag_off), layout.kind_tag_ordinary);
                            a.jcc(Cond::Ne, deopt);
                            // Dictionary maps always have `shape == None` (0), and shaped maps satisfy
                            // `vals.len() == shape.len() > max_slot`, so matching `pmap_shape == expected_rc`
                            // proves shaped mode, exact shape, and `vals_len >= max_slot + 1` in one check!
                            let expected_rc = (elem_shape as u64).wrapping_sub(layout.rc_data_off as i64 as u64);
                            a.mov_r_imm64(Reg::R10, expected_rc);
                            a.cmp_m64_r(Mem::Base(Reg::R9, layout.obj_props + layout.pmap_shape), Reg::R10);
                            a.jcc(Cond::Ne, deopt);
                            // Commit `vals_ptr -> R11`, `obj_id -> Rdx` AFTER all guards pass!
                            a.mov_rm(Reg::R11, Mem::Base(Reg::R9, layout.obj_props + layout.pmap_vals_ptr));
                            a.mov32_rr(Reg::Rdx, Reg::R8);
                            vstack.push(VSlot::DynObjTmp { arr_hi: hi, gpr_vals: Reg::R11, gpr_id: Reg::Rdx });
                        }
                    }
                    _ => return None,
                }
            }

            Op::SetElem | Op::SetElemPop => {
                let keep = matches!(op, Op::SetElem);
                let deopt = make_deopt(&mut a, &mut cold, pc, &vstack);
                let val_slot = vstack.pop()?;
                let idx_slot = vstack.pop()?;
                let VSlot::Obj(hi) = vstack.pop()? else { return None };

                let idx_reg = match idx_slot {
                    VSlot::Gpr(g, _) => g,
                    VSlot::Num(idx_xmm) => {
                        a.cvttsd2si64(Reg::Rax, idx_xmm);
                        a.test_rr(Reg::Rax, Reg::Rax);
                        a.jcc(Cond::S, deopt);
                        a.cvtsi2sd64(XMM_TMP1, Reg::Rax);
                        a.ucomisd_xx(idx_xmm, XMM_TMP1);
                        a.jcc(Cond::P, deopt);
                        a.jcc(Cond::Ne, deopt);
                        Reg::Rax
                    }
                    _ => return None,
                };

                let bce_ok = matches!(idx_slot, VSlot::Gpr(g, _) if bce_pairs.iter().any(|&(_, cg, chi)| cg == g && chi == hi));
                match hoisted[hi].kind {
                    HoistKind::Float64Array { gpr_data, gpr_len } => {
                        if !bce_ok {
                            a.cmp_rr(idx_reg, gpr_len);
                            a.jcc(Cond::Ae, deopt);
                        }
                        let val_xmm = emit_slot_to_xmm(&mut a, val_slot, XMM_TMP2)?;
                        a.movsd_mx(Mem::Scaled(gpr_data, idx_reg, 8, 0), val_xmm);
                    }
                    HoistKind::Int32Array { gpr_data, gpr_len } => {
                        if !bce_ok {
                            a.cmp_rr(idx_reg, gpr_len);
                            a.jcc(Cond::Ae, deopt);
                        }
                        match val_slot {
                            VSlot::Gpr(vg, _) => {
                                a.mov32_mr(Mem::Scaled(gpr_data, idx_reg, 4, 0), vg);
                            }
                            VSlot::Num(val_xmm) => {
                                a.mov_rr(Reg::R8, idx_reg);
                                emit_opt_to_int32(&mut a, &mut cold, Reg::Rcx, val_xmm);
                                a.mov32_mr(Mem::Scaled(gpr_data, Reg::R8, 4, 0), Reg::Rcx);
                            }
                            _ => return None,
                        }
                    }
                    HoistKind::DenseArray { gpr_elems, gpr_len } => {
                        let pinned_idx = matches!(idx_slot, VSlot::Gpr(g, _) if !VSTACK_GPRS.contains(&g));
                        let already_proven = pinned_idx && dense_num_elems.contains(&(hi, idx_reg));
                        let reuse_rax = already_proven && last_dense_rax == Some((hi, idx_reg));
                        if !bce_ok && !already_proven {
                            a.cmp_rr(idx_reg, gpr_len);
                            a.jcc(Cond::Ae, deopt);
                        }
                        if !reuse_rax {
                            a.mov_rr(Reg::Rax, idx_reg);
                            a.shl_r_imm8(Reg::Rax, 4);
                            a.add_rr(Reg::Rax, gpr_elems);
                        }
                        if !already_proven {
                            a.cmp_m8_imm8(Mem::Base(Reg::Rax, VAL_OFF_TAG), TAG_NUMBER);
                            a.jcc(Cond::Ne, deopt);
                            if pinned_idx {
                                dense_num_elems.push((hi, idx_reg));
                            }
                        }
                        let val_xmm = emit_slot_to_xmm(&mut a, val_slot, XMM_TMP2)?;
                        a.movsd_mx(Mem::Base(Reg::Rax, VAL_OFF_NUM), val_xmm);
                        if pinned_idx {
                            last_dense_rax = Some((hi, idx_reg));
                        }
                    }
                    _ => return None,
                }
                if keep {
                    match val_slot {
                        VSlot::Num(val_xmm) => {
                            let dst = next_num_xmm(&vstack)?;
                            a.movsd_xx(dst, val_xmm);
                            vstack.push(VSlot::Num(dst));
                        }
                        VSlot::Gpr(vg, range) => {
                            vstack.push(VSlot::Gpr(vg, range));
                        }
                        _ => return None,
                    }
                }
            }

            Op::Jump(t) => {
                let tgt = get_branch_label(&mut a, &mut cold, &pc_labels, &mut exit_labels, t as usize, &vstack);
                a.jmp(tgt);
            }

            Op::Loop(t) => {
                let target_pc = t as usize;
                if !vstack.is_empty() || target_pc < header_pc || target_pc > pc {
                    return None;
                }
                let target_lbl = label_of(&pc_labels, target_pc)?;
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
                a.jmp(target_lbl);
                cold.push(OptCold::Safepoint { label: sp, header: target_lbl, pc: target_pc });
            }

            _ => return None,
        }
    }

    // 4. Shared epilogue: restore xmm6..xmm15 & callee-saved GPRs and return.
    a.bind(epilogue);
    for (i, &x) in NUM_REG_POOL.iter().enumerate() {
        a.movdqu_xm(x, Mem::Base(Reg::Rsp, XMM_SAVE_OFF + (i as i32) * 16));
    }
    a.add_r_imm32(Reg::Rsp, OPT_FRAME_BYTES);
    for &r in OPT_SAVED_GPRS.iter().rev() {
        a.pop(r);
    }
    a.ret();

    // Pre-header miss stub: zero state modified, bail out cleanly at `header_pc`.
    a.bind(pre_miss);
    a.mov_m32_imm32(Mem::Base(R_CTX, CTX_OFF_EXIT_KIND), EXIT_BAILOUT);
    a.mov_r_imm64(Reg::Rax, header_pc as u64);
    a.mov_mr(Mem::Base(R_CTX, CTX_OFF_EXIT_PC), Reg::Rax);
    a.jmp(epilogue);

    // 5. Cold deopt / safepoint / ToInt32 stubs.
    let emit_box_regs = |a: &mut Asm, num_map: &[(u16, Xmm)], int_regs: &[IntReg], promoted_props: &[PromotedProp], hoisted: &[HoistedObj], global_guard: Option<GlobalGuard>, global_nums: &[GlobalNum], tick_reg: Option<Reg>, c_tag_num: Label| {
        if let Some(rtick) = tick_reg {
            a.mov32_mr(Mem::Base(R_CTX, CTX_OFF_TICK), rtick);
        }
        for h in hoisted {
            if let HoistKind::DenseArrayPush { gpr_obj, cached: Some((_, gpr_len, _)), .. } = h.kind {
                let arr_base = layout.obj_kind + layout.kind_array_off;
                a.mov_mr(Mem::Base(gpr_obj, arr_base + layout.arr_elems + layout.vec_len), gpr_len);
                a.mov32_mr(Mem::Base(gpr_obj, arr_base + layout.arr_len), gpr_len);
            }
        }
        a.mov_rm(Reg::Rcx, Mem::Base(R_CTX, CTX_OFF_REGS_PTR));
        for (di, dr) in dyn_obj_regs.iter().enumerate() {
            if dyn_obj_deferred[di] && !is_verified_dense_arr(dr.arr_hi) {
                let skip = a.label();
                a.test_rr(dr.gpr_vals, dr.gpr_vals);
                a.jcc(Cond::E, skip);
                let roff = (dr.reg_slot as i32) * VALUE_SIZE;
                a.mov32_rm(Reg::Rax, Mem::Base(Reg::Rsp, DYN_OBJ_ID_OFF + (di as i32) * 4));
                a.mov_m32_imm32(Mem::Base(Reg::Rcx, roff + VAL_OFF_TAG), TAG_OBJECT as u32);
                a.mov32_mr(Mem::Base(Reg::Rcx, roff + VAL_OFF_OBJ), Reg::Rax);
                a.bind(skip);
            }
        }
        for (ni, &(r, xmm)) in num_map.iter().enumerate() {
            let off = (r as i32) * VALUE_SIZE;
            if num_maybe_undef[ni] {
                let skip = a.label();
                a.movq_rx(Reg::Rax, xmm);
                a.mov_r_imm64(Reg::R10, UNDEF_F64_SENTINEL);
                a.cmp_rr(Reg::Rax, Reg::R10);
                a.jcc(Cond::E, skip);
                a.movsd_x_label(XMM_TMP1, c_tag_num);
                a.punpcklqdq(XMM_TMP1, xmm);
                a.movdqu_mx(Mem::Base(Reg::Rcx, off), XMM_TMP1);
                a.bind(skip);
            } else {
                a.movsd_x_label(XMM_TMP1, c_tag_num);
                a.punpcklqdq(XMM_TMP1, xmm);
                a.movdqu_mx(Mem::Base(Reg::Rcx, off), XMM_TMP1);
            }
        }
        for ir in int_regs {
            let off = (ir.reg_slot as i32) * VALUE_SIZE;
            if ir.maybe_undef {
                let skip = a.label();
                a.mov_r_imm64(Reg::Rax, i64::MIN as u64);
                a.cmp_rr(ir.gpr, Reg::Rax);
                a.jcc(Cond::E, skip);
                a.cvtsi2sd64(XMM_TMP2, ir.gpr);
                a.movsd_x_label(XMM_TMP1, c_tag_num);
                a.punpcklqdq(XMM_TMP1, XMM_TMP2);
                a.movdqu_mx(Mem::Base(Reg::Rcx, off), XMM_TMP1);
                a.bind(skip);
            } else {
                a.cvtsi2sd64(XMM_TMP2, ir.gpr);
                a.movsd_x_label(XMM_TMP1, c_tag_num);
                a.punpcklqdq(XMM_TMP1, XMM_TMP2);
                a.movdqu_mx(Mem::Base(Reg::Rcx, off), XMM_TMP1);
            }
        }
        for pp in promoted_props {
            if pp.is_written {
                let off = (pp.slot as i32) * layout.prop_size + layout.prop_slot + layout.slot_data_val_off + VAL_OFF_NUM;
                a.movsd_mx(Mem::Base(pp.gpr_vals, off), pp.xmm);
            }
        }
        if let Some(gg) = global_guard {
            if global_nums.iter().any(|g| g.is_written) {
                a.mov_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_OBJS_PTR));
                a.mov_r_imm64(Reg::R10, gg.global_obj as u64);
                a.imul_r_imm32(Reg::R10, Reg::R10, layout.obj_size);
                a.add_rr(Reg::Rax, Reg::R10);
                a.mov_rm(Reg::Rax, Mem::Base(Reg::Rax, layout.obj_props + layout.pmap_dict));
                a.mov_rm(Reg::Rax, Mem::Base(Reg::Rax, layout.dict_entries + layout.vec_ptr));
                for gn in global_nums {
                    if gn.is_written {
                        let off = (gn.slot as i32) * layout.dict_entry_size
                            + layout.dict_entry_prop_off
                            + layout.prop_slot
                            + layout.slot_data_val_off
                            + VAL_OFF_NUM;
                        a.movsd_mx(Mem::Base(Reg::Rax, off), gn.xmm);
                    }
                }
            }
        }
    };
    let emit_box_verified_dyn_objs = |a: &mut Asm| {
        for (di, dr) in dyn_obj_regs.iter().enumerate() {
            if dyn_obj_deferred[di] && is_verified_dense_arr(dr.arr_hi) {
                let skip = a.label();
                a.test_rr(dr.gpr_vals, dr.gpr_vals);
                a.jcc(Cond::E, skip);
                a.mov_rr(C_ARG_REGS[0], dr.gpr_vals);
                a.mov_r_imm64(Reg::Rax, jit_dense_obj_id_for_vals as *const () as usize as u64);
                a.call_r(Reg::Rax);
                let roff = (dr.reg_slot as i32) * VALUE_SIZE;
                a.mov_rm(Reg::Rcx, Mem::Base(R_CTX, CTX_OFF_REGS_PTR));
                a.mov_m32_imm32(Mem::Base(Reg::Rcx, roff + VAL_OFF_TAG), TAG_OBJECT as u32);
                a.mov32_mr(Mem::Base(Reg::Rcx, roff + VAL_OFF_OBJ), Reg::Rax);
                a.bind(skip);
            }
        }
    };

    for stub in cold {
        match stub {
            OptCold::Deopt { label, pc, vstack: vs } => {
                a.bind(label);
                // 1. Box all unboxed numeric & integer registers + promoted written props/globals back to memory.
                emit_box_regs(&mut a, &num_map, &int_regs, &promoted_props, &hoisted, global_guard, &global_nums, tick_reg, c_tag_num);
                // 2. Materialize any live virtual operand stack slots onto `val_stack`.
                if !vs.is_empty() {
                    a.mov_rm(Reg::R8, Mem::Base(R_CTX, CTX_OFF_VAL_PTR));
                    a.mov_rm(Reg::R9, Mem::Base(R_CTX, CTX_OFF_VAL_LEN));
                    a.mov_rr(Reg::Rax, Reg::R9);
                    a.shl_r_imm8(Reg::Rax, 4);
                    a.add_rr(Reg::R8, Reg::Rax); // r8 = &val_stack[val_len]
                    a.mov_rm(Reg::Rcx, Mem::Base(R_CTX, CTX_OFF_REGS_PTR));
                    let mut has_prefix_u32 = false;
                    let mut has_deferred_str = false;
                    let mut has_verified_dyn = false;
                    for (i, slot) in vs.iter().enumerate() {
                        let dst_off = (i as i32) * VALUE_SIZE;
                        match *slot {
                            VSlot::Num(x) => {
                                a.movsd_x_label(XMM_TMP1, c_tag_num);
                                a.punpcklqdq(XMM_TMP1, x);
                                a.movdqu_mx(Mem::Base(Reg::R8, dst_off), XMM_TMP1);
                            }
                            VSlot::Gpr(g, _) => {
                                a.cvtsi2sd64(XMM_TMP2, g);
                                a.movsd_x_label(XMM_TMP1, c_tag_num);
                                a.punpcklqdq(XMM_TMP1, XMM_TMP2);
                                a.movdqu_mx(Mem::Base(Reg::R8, dst_off), XMM_TMP1);
                            }
                            VSlot::Bool(g) => {
                                a.mov32_rr(Reg::Rax, g);
                                a.shl32_r_imm8(Reg::Rax, 8);
                                a.or32_r_imm32(Reg::Rax, TAG_BOOL as i32);
                                a.mov32_mr(Mem::Base(Reg::R8, dst_off), Reg::Rax);
                            }
                            VSlot::Obj(hi) => match hoisted[hi].kind {
                                HoistKind::MathObj { math_id, .. } => {
                                    a.mov_m32_imm32(Mem::Base(Reg::R8, dst_off + VAL_OFF_TAG), TAG_OBJECT as u32);
                                    a.mov_m32_imm32(Mem::Base(Reg::R8, dst_off + VAL_OFF_OBJ), math_id);
                                }
                                HoistKind::AsciiStr { .. } => {
                                    let roff = (hoisted[hi].reg_slot as i32) * VALUE_SIZE;
                                    a.movdqu_xm(XMM_TMP1, Mem::Base(Reg::Rcx, roff));
                                    a.movdqu_mx(Mem::Base(Reg::R8, dst_off), XMM_TMP1);
                                    // Increment `Rc<StrInner>` strong count!
                                    a.mov_rm(Reg::Rax, Mem::Base(Reg::Rcx, roff + VAL_OFF_NUM));
                                    a.mov_rm(Reg::R10, Mem::Base(Reg::Rax, 0));
                                    a.inc_r(Reg::R10);
                                    a.mov_mr(Mem::Base(Reg::Rax, 0), Reg::R10);
                                }
                                _ => {
                                    let roff = (hoisted[hi].reg_slot as i32) * VALUE_SIZE;
                                    a.movdqu_xm(XMM_TMP1, Mem::Base(Reg::Rcx, roff));
                                    a.movdqu_mx(Mem::Base(Reg::R8, dst_off), XMM_TMP1);
                                }
                            },
                            VSlot::DynObjReg(di) => {
                                if dyn_obj_deferred[di] && is_verified_dense_arr(dyn_obj_regs[di].arr_hi) {
                                    has_verified_dyn = true;
                                } else {
                                    let roff = (dyn_obj_regs[di].reg_slot as i32) * VALUE_SIZE;
                                    a.movdqu_xm(XMM_TMP1, Mem::Base(Reg::Rcx, roff));
                                    a.movdqu_mx(Mem::Base(Reg::R8, dst_off), XMM_TMP1);
                                }
                            }
                            VSlot::DynObjTmp { arr_hi, gpr_id, .. } => {
                                if is_verified_dense_arr(arr_hi) {
                                    has_verified_dyn = true;
                                } else {
                                    a.mov_m32_imm32(Mem::Base(Reg::R8, dst_off + VAL_OFF_TAG), TAG_OBJECT as u32);
                                    a.mov32_mr(Mem::Base(Reg::R8, dst_off + VAL_OFF_OBJ), gpr_id);
                                }
                            }
                            VSlot::PushFn(hi) => {
                                let HoistKind::DenseArrayPush { push: Some((_, push_id)), .. } = hoisted[hi].kind else { unreachable!() };
                                a.mov_m32_imm32(Mem::Base(Reg::R8, dst_off + VAL_OFF_TAG), TAG_OBJECT as u32);
                                a.mov_m32_imm32(Mem::Base(Reg::R8, dst_off + VAL_OFF_OBJ), push_id);
                            }
                            VSlot::PopFn(hi) => {
                                let HoistKind::DenseArrayPush { pop: Some((_, pop_id)), .. } = hoisted[hi].kind else { unreachable!() };
                                a.mov_m32_imm32(Mem::Base(Reg::R8, dst_off + VAL_OFF_TAG), TAG_OBJECT as u32);
                                a.mov_m32_imm32(Mem::Base(Reg::R8, dst_off + VAL_OFF_OBJ), pop_id);
                            }
                            VSlot::CharCodeAtFn(hi) => {
                                let HoistKind::AsciiStr { cca_id, .. } = hoisted[hi].kind else { unreachable!() };
                                a.mov_m32_imm32(Mem::Base(Reg::R8, dst_off + VAL_OFF_TAG), TAG_OBJECT as u32);
                                a.mov_m32_imm32(Mem::Base(Reg::R8, dst_off + VAL_OFF_OBJ), cca_id);
                            }
                            VSlot::HasOwnFn(hi) => {
                                let HoistKind::ShapedObj { has_own: Some(ho), .. } = hoisted[hi].kind else { unreachable!() };
                                a.mov_m32_imm32(Mem::Base(Reg::R8, dst_off + VAL_OFF_TAG), TAG_OBJECT as u32);
                                a.mov_m32_imm32(Mem::Base(Reg::R8, dst_off + VAL_OFF_OBJ), ho.fn_id);
                            }
                            VSlot::MathFn(hi, mop) => {
                                let HoistKind::MathObj { methods, .. } = hoisted[hi].kind else { unreachable!() };
                                let (_, fn_id) = methods[mop as usize].unwrap();
                                a.mov_m32_imm32(Mem::Base(Reg::R8, dst_off + VAL_OFF_TAG), TAG_OBJECT as u32);
                                a.mov_m32_imm32(Mem::Base(Reg::R8, dst_off + VAL_OFF_OBJ), fn_id);
                            }
                            VSlot::MapFn(hi, mop) => {
                                let HoistKind::MapOps { methods, .. } = hoisted[hi].kind else { unreachable!() };
                                let (_, fn_id) = methods[mop as usize].unwrap();
                                a.mov_m32_imm32(Mem::Base(Reg::R8, dst_off + VAL_OFF_TAG), TAG_OBJECT as u32);
                                a.mov_m32_imm32(Mem::Base(Reg::R8, dst_off + VAL_OFF_OBJ), fn_id);
                            }
                            VSlot::SetFn(hi, sop) => {
                                let HoistKind::SetOps { methods, .. } = hoisted[hi].kind else { unreachable!() };
                                let (_, fn_id) = methods[sop as usize].unwrap();
                                a.mov_m32_imm32(Mem::Base(Reg::R8, dst_off + VAL_OFF_TAG), TAG_OBJECT as u32);
                                a.mov_m32_imm32(Mem::Base(Reg::R8, dst_off + VAL_OFF_OBJ), fn_id);
                            }
                            VSlot::StrConst(ci) => {
                                a.mov_rm(Reg::R10, Mem::Base(R_CTX, CTX_OFF_CONSTS_PTR));
                                let coff = (ci as i32) * VALUE_SIZE;
                                if coff != 0 {
                                    a.add_r_imm32(Reg::R10, coff);
                                }
                                a.movdqu_xm(XMM_TMP1, Mem::Base(Reg::R10, 0));
                                a.movdqu_mx(Mem::Base(Reg::R8, dst_off), XMM_TMP1);
                                a.mov_rm(Reg::Rax, Mem::Base(Reg::R10, VAL_OFF_NUM));
                                a.mov_rm(Reg::R10, Mem::Base(Reg::Rax, 0));
                                a.inc_r(Reg::R10);
                                a.mov_mr(Mem::Base(Reg::Rax, 0), Reg::R10);
                            }
                            VSlot::PrefixU32(..) => {
                                has_prefix_u32 = true;
                            }
                            VSlot::StrReg(s) => {
                                if inline_str_append == Some(s) {
                                    has_deferred_str = true;
                                } else {
                                    let roff = (s as i32) * VALUE_SIZE;
                                    a.movdqu_xm(XMM_TMP1, Mem::Base(Reg::Rcx, roff));
                                    a.movdqu_mx(Mem::Base(Reg::R8, dst_off), XMM_TMP1);
                                    // Increment `Rc<StrInner>` strong count!
                                    a.mov_rm(Reg::Rax, Mem::Base(Reg::Rcx, roff + VAL_OFF_NUM));
                                    a.mov_rm(Reg::R10, Mem::Base(Reg::Rax, 0));
                                    a.inc_r(Reg::R10);
                                    a.mov_mr(Mem::Base(Reg::Rax, 0), Reg::R10);
                                }
                            }
                            VSlot::StrAppend(..) => unreachable!(),
                            VSlot::Undef => {
                                a.mov_m32_imm32(Mem::Base(Reg::R8, dst_off + VAL_OFF_TAG), TAG_UNDEFINED as u32);
                            }
                            VSlot::GlobalFn(gi) => {
                                a.mov_m32_imm32(Mem::Base(Reg::R8, dst_off + VAL_OFF_TAG), TAG_OBJECT as u32);
                                a.mov_m32_imm32(Mem::Base(Reg::R8, dst_off + VAL_OFF_OBJ), global_fns[gi].fn_id);
                            }
                            VSlot::JsMethodFn(_, mi) => {
                                a.mov_m32_imm32(Mem::Base(Reg::R8, dst_off + VAL_OFF_TAG), TAG_OBJECT as u32);
                                a.mov_m32_imm32(Mem::Base(Reg::R8, dst_off + VAL_OFF_OBJ), inlined_methods[mi].fn_id);
                            }
                        }
                    }
                    // Pass 2: box any verified `DynObjReg`s, commit inline `str_append` cursor BEFORE cloning
                    // any deferred `StrReg(s)` (so `Rc::strong_count == 1`), then materialize deferred slots.
                    let has_verified_regs = dyn_obj_regs
                        .iter()
                        .enumerate()
                        .any(|(di, dr)| dyn_obj_deferred[di] && is_verified_dense_arr(dr.arr_hi));
                    if has_prefix_u32 || has_deferred_str || has_verified_dyn || has_verified_regs {
                        if has_prefix_u32 || has_verified_dyn {
                            a.mov_mr(Mem::Base(Reg::Rsp, CALL_SPILL_OFF), Reg::R11);
                            a.mov_mr(Mem::Base(Reg::Rsp, CALL_SPILL_OFF + 8), Reg::Rdx);
                        }
                        if has_verified_regs {
                            emit_box_verified_dyn_objs(&mut a);
                        }
                        if has_verified_dyn {
                            for (i, slot) in vs.iter().enumerate() {
                                let dst_off = (i as i32) * VALUE_SIZE;
                                match *slot {
                                    VSlot::DynObjReg(di)
                                        if dyn_obj_deferred[di] && is_verified_dense_arr(dyn_obj_regs[di].arr_hi) =>
                                    {
                                        a.mov_rm(Reg::R8, Mem::Base(R_CTX, CTX_OFF_VAL_PTR));
                                        a.mov_rm(Reg::R9, Mem::Base(R_CTX, CTX_OFF_VAL_LEN));
                                        a.mov_rr(Reg::Rax, Reg::R9);
                                        a.shl_r_imm8(Reg::Rax, 4);
                                        a.add_rr(Reg::R8, Reg::Rax);
                                        a.mov_rm(Reg::Rcx, Mem::Base(R_CTX, CTX_OFF_REGS_PTR));
                                        let roff = (dyn_obj_regs[di].reg_slot as i32) * VALUE_SIZE;
                                        a.movdqu_xm(XMM_TMP1, Mem::Base(Reg::Rcx, roff));
                                        a.movdqu_mx(Mem::Base(Reg::R8, dst_off), XMM_TMP1);
                                    }
                                    VSlot::DynObjTmp { arr_hi, gpr_vals, .. } if is_verified_dense_arr(arr_hi) => {
                                        match gpr_vals {
                                            Reg::R11 => a.mov_rm(C_ARG_REGS[0], Mem::Base(Reg::Rsp, CALL_SPILL_OFF)),
                                            Reg::Rdx => a.mov_rm(C_ARG_REGS[0], Mem::Base(Reg::Rsp, CALL_SPILL_OFF + 8)),
                                            other => a.mov_rr(C_ARG_REGS[0], other),
                                        }
                                        a.mov_r_imm64(Reg::Rax, jit_dense_obj_id_for_vals as *const () as usize as u64);
                                        a.call_r(Reg::Rax);
                                        a.mov_rm(Reg::R8, Mem::Base(R_CTX, CTX_OFF_VAL_PTR));
                                        a.mov_rm(Reg::R9, Mem::Base(R_CTX, CTX_OFF_VAL_LEN));
                                        a.shl_r_imm8(Reg::R9, 4);
                                        a.add_rr(Reg::R8, Reg::R9);
                                        a.mov_m32_imm32(Mem::Base(Reg::R8, dst_off + VAL_OFF_TAG), TAG_OBJECT as u32);
                                        a.mov32_mr(Mem::Base(Reg::R8, dst_off + VAL_OFF_OBJ), Reg::Rax);
                                    }
                                    _ => {}
                                }
                            }
                        }
                        if has_deferred_str {
                            if let Some(s) = inline_str_append {
                                a.mov_rr(C_ARG_REGS[0], R_CTX);
                                a.mov_r_imm64(C_ARG_REGS[1], s as u64);
                                if let Some((_, gpr_len, _)) = str_cur_gprs {
                                    a.mov_rr(C_ARG_REGS[2], gpr_len);
                                } else {
                                    a.mov_rm(C_ARG_REGS[2], Mem::Base(Reg::Rsp, STR_CUR_LEN_OFF));
                                }
                                a.mov_r_imm64(Reg::Rax, jit_str_append_commit as *const () as usize as u64);
                                a.call_r(Reg::Rax);
                                a.mov_rm(Reg::R8, Mem::Base(R_CTX, CTX_OFF_VAL_PTR));
                                a.mov_rm(Reg::R9, Mem::Base(R_CTX, CTX_OFF_VAL_LEN));
                                a.mov_rr(Reg::Rax, Reg::R9);
                                a.shl_r_imm8(Reg::Rax, 4);
                                a.add_rr(Reg::R8, Reg::Rax);
                                a.mov_rm(Reg::Rcx, Mem::Base(R_CTX, CTX_OFF_REGS_PTR));
                                let roff = (s as i32) * VALUE_SIZE;
                                for (i, slot) in vs.iter().enumerate() {
                                    if matches!(*slot, VSlot::StrReg(sr) if sr == s) {
                                        let dst_off = (i as i32) * VALUE_SIZE;
                                        a.movdqu_xm(XMM_TMP1, Mem::Base(Reg::Rcx, roff));
                                        a.movdqu_mx(Mem::Base(Reg::R8, dst_off), XMM_TMP1);
                                        a.mov_rm(Reg::Rax, Mem::Base(Reg::Rcx, roff + VAL_OFF_NUM));
                                        a.mov_rm(Reg::R10, Mem::Base(Reg::Rax, 0));
                                        a.inc_r(Reg::R10);
                                        a.mov_mr(Mem::Base(Reg::Rax, 0), Reg::R10);
                                    }
                                }
                            }
                        }
                        if has_prefix_u32 {
                            for (i, slot) in vs.iter().enumerate() {
                                if let VSlot::PrefixU32(ci, g) = *slot {
                                    match g {
                                        Reg::R11 => a.mov32_rm(Reg::R10, Mem::Base(Reg::Rsp, CALL_SPILL_OFF)),
                                        Reg::Rdx => a.mov32_rm(Reg::R10, Mem::Base(Reg::Rsp, CALL_SPILL_OFF + 8)),
                                        other => a.mov32_rr(Reg::R10, other),
                                    }
                                    a.mov_r_imm64(Reg::Rax, (ci as u64) << 32);
                                    a.or_rr(Reg::R10, Reg::Rax);
                                    a.mov_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_VAL_LEN));
                                    a.add_r_imm32(Reg::Rax, i as i32);
                                    a.shl_r_imm8(Reg::Rax, 4);
                                    a.mov_rm(Reg::Rcx, Mem::Base(R_CTX, CTX_OFF_VAL_PTR));
                                    a.add_rr(Reg::Rax, Reg::Rcx);
                                    a.mov_rr(C_ARG_REGS[0], R_CTX);
                                    a.mov_rr(C_ARG_REGS[1], Reg::Rax);
                                    a.mov_rr(C_ARG_REGS[2], Reg::R10);
                                    a.mov_r_imm64(Reg::Rax, jit_materialize_prefix_u32 as *const () as usize as u64);
                                    a.call_r(Reg::Rax);
                                }
                            }
                        }
                        a.mov_rm(Reg::R9, Mem::Base(R_CTX, CTX_OFF_VAL_LEN));
                    }
                    a.add_r_imm32(Reg::R9, vs.len() as i32);
                    a.mov_mr(Mem::Base(R_CTX, CTX_OFF_VAL_LEN), Reg::R9);
                } else {
                    emit_box_verified_dyn_objs(&mut a);
                }
                if let Some(s) = inline_str_append {
                    if !vs.iter().any(|slot| matches!(*slot, VSlot::StrReg(sr) if sr == s)) {
                        a.mov_rr(C_ARG_REGS[0], R_CTX);
                        a.mov_r_imm64(C_ARG_REGS[1], s as u64);
                        if let Some((_, gpr_len, _)) = str_cur_gprs {
                            a.mov_rr(C_ARG_REGS[2], gpr_len);
                        } else {
                            a.mov_rm(C_ARG_REGS[2], Mem::Base(Reg::Rsp, STR_CUR_LEN_OFF));
                        }
                        a.mov_r_imm64(Reg::Rax, jit_str_append_commit as *const () as usize as u64);
                        a.call_r(Reg::Rax);
                    }
                }
                if has_set_ret {
                    let skip_ret = a.label();
                    a.cmp_m32_imm32(Mem::Base(Reg::Rsp, SET_RET_FLAG_OFF), 0);
                    a.jcc(Cond::E, skip_ret);
                    a.mov_m32_imm32(Mem::Base(Reg::Rsp, SET_RET_FLAG_OFF), 0);
                    a.mov_rr(C_ARG_REGS[0], R_CTX);
                    a.mov_rm(C_ARG_REGS[1], Mem::Base(Reg::Rsp, SET_RET_VAL_OFF));
                    a.mov_r_imm64(Reg::Rax, jit_set_ret_num as *const () as usize as u64);
                    a.call_r(Reg::Rax);
                    a.bind(skip_ret);
                }
                a.mov_m32_imm32(Mem::Base(R_CTX, CTX_OFF_EXIT_KIND), EXIT_BAILOUT);
                a.mov_r_imm64(Reg::Rax, pc as u64);
                a.mov_mr(Mem::Base(R_CTX, CTX_OFF_EXIT_PC), Reg::Rax);
                a.jmp(epilogue);
            }
            OptCold::Safepoint { label, header, pc } => {
                a.bind(label);
                // Box unboxed regs & promoted props/globals so they survive SysV calls and are valid if terminated!
                emit_box_regs(&mut a, &num_map, &int_regs, &promoted_props, &hoisted, global_guard, &global_nums, tick_reg, c_tag_num);
                emit_box_verified_dyn_objs(&mut a);
                if has_set_ret {
                    let skip_ret = a.label();
                    a.cmp_m32_imm32(Mem::Base(Reg::Rsp, SET_RET_FLAG_OFF), 0);
                    a.jcc(Cond::E, skip_ret);
                    a.mov_m32_imm32(Mem::Base(Reg::Rsp, SET_RET_FLAG_OFF), 0);
                    a.mov_rr(C_ARG_REGS[0], R_CTX);
                    a.mov_rm(C_ARG_REGS[1], Mem::Base(Reg::Rsp, SET_RET_VAL_OFF));
                    a.mov_r_imm64(Reg::Rax, jit_set_ret_num as *const () as usize as u64);
                    a.call_r(Reg::Rax);
                    a.bind(skip_ret);
                }
                if let Some(s) = inline_str_append {
                    a.mov_rr(C_ARG_REGS[0], R_CTX);
                    a.mov_r_imm64(C_ARG_REGS[1], s as u64);
                    if let Some((_, gpr_len, _)) = str_cur_gprs {
                        a.mov_rr(C_ARG_REGS[2], gpr_len);
                    } else {
                        a.mov_rm(C_ARG_REGS[2], Mem::Base(Reg::Rsp, STR_CUR_LEN_OFF));
                    }
                    a.mov_r_imm64(Reg::Rax, jit_str_append_commit as *const () as usize as u64);
                    a.call_r(Reg::Rax);
                }
                a.mov_rr(C_ARG_REGS[0], R_CTX);
                a.mov_r_imm64(C_ARG_REGS[1], pc as u64);
                a.mov_r_imm64(Reg::Rax, jit_safepoint as *const () as usize as u64);
                a.call_r(Reg::Rax);
                a.test32_rr(Reg::Rax, Reg::Rax);
                a.jcc(Cond::Ne, epilogue);
                // Re-verify `Counter` GPRs are still in `[-2^30, 2^30 - 1]` before continuing.
                let counter_oob = a.label();
                let mut has_counters = false;
                for ir in &int_regs {
                    if ir.kind == IntRegKind::Counter {
                        has_counters = true;
                        if ir.maybe_undef {
                            let skip_chk = a.label();
                            a.mov_r_imm64(Reg::Rax, i64::MIN as u64);
                            a.cmp_rr(ir.gpr, Reg::Rax);
                            a.jcc(Cond::E, skip_chk);
                            a.mov_rr(Reg::Rax, ir.gpr);
                            a.add_r_imm32(Reg::Rax, 1 << 30);
                            a.shr_r_imm8(Reg::Rax, 31);
                            a.test_rr(Reg::Rax, Reg::Rax);
                            a.jcc(Cond::Ne, counter_oob);
                            a.bind(skip_chk);
                        } else {
                            a.mov_rr(Reg::Rax, ir.gpr);
                            a.add_r_imm32(Reg::Rax, 1 << 30);
                            a.shr_r_imm8(Reg::Rax, 31);
                            a.test_rr(Reg::Rax, Reg::Rax);
                            a.jcc(Cond::Ne, counter_oob);
                        }
                    }
                }
                // Give Tier-2 loops a larger tick batch (OPT_TICK_BATCH = 4096) when no step limit is set.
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
                // Reload unboxed XMM regs, promoted props & hoisted constants (works identically on Win64 & SysV!).
                // (`int_regs` and `hoisted` live in callee-saved GPRs so they survived `jit_safepoint` intact.)
                a.mov_rm(Reg::Rcx, Mem::Base(R_CTX, CTX_OFF_REGS_PTR));
                for (ni, &(r, xmm)) in num_map.iter().enumerate() {
                    let off = (r as i32) * VALUE_SIZE;
                    if num_maybe_undef[ni] {
                        let is_num = a.label();
                        let done_num = a.label();
                        a.cmp_m8_imm8(Mem::Base(Reg::Rcx, off + VAL_OFF_TAG), TAG_NUMBER);
                        a.jcc(Cond::E, is_num);
                        a.movsd_x_label(xmm, c_undef_f64);
                        a.jmp(done_num);
                        a.bind(is_num);
                        a.movsd_xm(xmm, Mem::Base(Reg::Rcx, off + VAL_OFF_NUM));
                        a.bind(done_num);
                    } else {
                        a.movsd_xm(xmm, Mem::Base(Reg::Rcx, off + VAL_OFF_NUM));
                    }
                }
                for pp in &promoted_props {
                    let off = (pp.slot as i32) * layout.prop_size + layout.prop_slot + layout.slot_data_val_off + VAL_OFF_NUM;
                    a.movsd_xm(pp.xmm, Mem::Base(pp.gpr_vals, off));
                }
                if let Some(gg) = global_guard {
                    if !global_nums.is_empty() {
                        a.mov_rm(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_OBJS_PTR));
                        a.mov_r_imm64(Reg::R10, gg.global_obj as u64);
                        a.imul_r_imm32(Reg::R10, Reg::R10, layout.obj_size);
                        a.add_rr(Reg::Rax, Reg::R10);
                        a.mov_rm(Reg::Rax, Mem::Base(Reg::Rax, layout.obj_props + layout.pmap_dict));
                        a.mov_rm(Reg::Rax, Mem::Base(Reg::Rax, layout.dict_entries + layout.vec_ptr));
                        for gn in &global_nums {
                            let off = (gn.slot as i32) * layout.dict_entry_size
                                + layout.dict_entry_prop_off
                                + layout.prop_slot
                                + layout.slot_data_val_off
                                + VAL_OFF_NUM;
                            a.movsd_xm(gn.xmm, Mem::Base(Reg::Rax, off));
                        }
                    }
                }
                for hc in &hoisted_consts {
                    a.movsd_x_label(hc.xmm, hc.label);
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
            OptCold::ToInt32 { label, resume, src, dst } => {
                a.bind(label);
                // Save caller-saved scratch XMMs (xmm0..xmm5) and GPRs (r8, r9, r11, rdx, plus rsi/rdi on SysV) around C call.
                a.push(Reg::R8);
                a.push(Reg::R9);
                a.push(Reg::R11);
                a.push(Reg::Rdx);
                #[cfg(not(windows))]
                {
                    a.push(Reg::Rsi);
                    a.push(Reg::Rdi);
                }
                a.sub_r_imm32(Reg::Rsp, 128); // 32 shadow + 96 (6 * 16 for xmm0..xmm5)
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
                #[cfg(not(windows))]
                {
                    a.pop(Reg::Rdi);
                    a.pop(Reg::Rsi);
                }
                a.pop(Reg::Rdx);
                a.pop(Reg::R11);
                a.pop(Reg::R9);
                a.pop(Reg::R8);
                if dst != Reg::Rax {
                    a.mov32_rr(dst, Reg::Rax);
                }
                a.jmp(resume);
            }
            OptCold::ToUint32 { label, resume, src, dst } => {
                a.bind(label);
                a.push(Reg::R8);
                a.push(Reg::R9);
                a.push(Reg::R11);
                a.push(Reg::Rdx);
                #[cfg(not(windows))]
                {
                    a.push(Reg::Rsi);
                    a.push(Reg::Rdi);
                }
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
                #[cfg(not(windows))]
                {
                    a.pop(Reg::Rdi);
                    a.pop(Reg::Rsi);
                }
                a.pop(Reg::Rdx);
                a.pop(Reg::R11);
                a.pop(Reg::R9);
                a.pop(Reg::R8);
                if dst != Reg::Rax {
                    a.mov32_rr(dst, Reg::Rax);
                }
                a.jmp(resume);
            }
            OptCold::MathUnary { label, resume, src, dst, fptr } => {
                a.bind(label);
                a.push(Reg::R8);
                a.push(Reg::R9);
                a.push(Reg::R11);
                a.push(Reg::Rdx);
                #[cfg(not(windows))]
                {
                    a.push(Reg::Rsi);
                    a.push(Reg::Rdi);
                }
                #[cfg(windows)]
                let n_xmm_save: i32 = 6;
                #[cfg(not(windows))]
                let n_xmm_save: i32 = 16;
                let frame = 32 + n_xmm_save * 16;
                a.sub_r_imm32(Reg::Rsp, frame);
                for i in 0..n_xmm_save {
                    a.movdqu_mx(Mem::Base(Reg::Rsp, 32 + i * 16), unsafe { std::mem::transmute::<u8, Xmm>(i as u8) });
                }
                if src != Xmm::Xmm0 {
                    a.movsd_xx(Xmm::Xmm0, src);
                }
                a.mov_r_imm64(Reg::Rax, fptr as u64);
                a.call_r(Reg::Rax);
                a.movsd_mx(Mem::Base(Reg::Rsp, 32 + (dst as i32) * 16), Xmm::Xmm0);
                for i in 0..n_xmm_save {
                    a.movdqu_xm(unsafe { std::mem::transmute::<u8, Xmm>(i as u8) }, Mem::Base(Reg::Rsp, 32 + i * 16));
                }
                a.add_r_imm32(Reg::Rsp, frame);
                #[cfg(not(windows))]
                {
                    a.pop(Reg::Rdi);
                    a.pop(Reg::Rsi);
                }
                a.pop(Reg::Rdx);
                a.pop(Reg::R11);
                a.pop(Reg::R9);
                a.pop(Reg::R8);
                a.jmp(resume);
            }
        }
    }

    if crate::jit::config().debug {
        let verified_masks: Vec<u64> = hoisted
            .iter()
            .filter_map(|h| match h.kind {
                HoistKind::DenseArrayOfObjs { verified_num_mask, .. } => Some(verified_num_mask),
                _ => None,
            })
            .collect();
        eprintln!(
            "[jit-opt-detail] pc {}..={}: allow_int={} int_regs={} num_map={} dyn={} verified={:?} bce={:?} tick={:?}",
            header_pc,
            back_pc,
            allow_int_slots,
            int_regs.len(),
            num_map.len(),
            dyn_obj_regs.len(),
            verified_masks,
            bce_pairs.iter().map(|&(s, _, hi)| (s, hi)).collect::<Vec<_>>(),
            tick_reg,
        );
    }
    let _ = &mut pc_labels;
    let code = a.finish()?;
    Some(OptLoop { header_pc: header_pc as u32, back_pc: back_pc as u32, code })
}

#[derive(Copy, Clone, Debug)]
enum ArithOperand {
    Gpr(Reg, IntRange),
    Xmm(Xmm),
    Imm(i32),
    F64(f64),
}

/// Unaliases any `VSlot::Num(target_xmm)` on `vstack` into a free scratch XMM before mutating `target_xmm`.
fn unalias_xmm(a: &mut Asm, vs: &mut [VSlot], target_xmm: Xmm, exclude: &[Xmm]) -> Option<()> {
    for idx in 0..vs.len() {
        if let VSlot::Num(x) = vs[idx] {
            if x == target_xmm {
                let scratch = VSTACK_XMMS.iter().copied().find(|&cx| {
                    !exclude.contains(&cx) && !vs.iter().any(|s| matches!(s, VSlot::Num(vx) if *vx == cx))
                })?;
                a.movsd_xx(scratch, target_xmm);
                vs[idx] = VSlot::Num(scratch);
            }
        }
    }
    Some(())
}

#[allow(clippy::too_many_arguments)]
fn emit_unified_arith<FUnalias, FNextXmm, FNextGpr>(
    a: &mut Asm,
    cold: &mut Vec<OptCold>,
    vstack: &mut Vec<VSlot>,
    allow_int_slots: bool,
    op: Op,
    lhs: ArithOperand,
    rhs: ArithOperand,
    store_slot: Option<u16>,
    num_map: &[(u16, Xmm)],
    int_regs: &[IntReg],
    unalias_gpr: &FUnalias,
    next_num_xmm: &FNextXmm,
    next_vstack_gpr: &FNextGpr,
) -> Option<()>
where
    FUnalias: Fn(&mut Asm, &mut [VSlot], Reg) -> Option<()>,
    FNextXmm: Fn(&[VSlot]) -> Option<Xmm>,
    FNextGpr: Fn(&[VSlot]) -> Option<Reg>,
{
    let store_int_gpr = store_slot.and_then(|s| int_regs.iter().find(|ir| ir.reg_slot == s).map(|ir| ir.gpr));
    let store_num_xmm = store_slot.and_then(|s| num_map.iter().find(|&&(r, _)| r == s).map(|&(_, x)| x));

    // Fast path 1: pure integer GPR arithmetic when `lhs` is `Gpr` and `rhs` is `Gpr` or `Imm`!
    if let ArithOperand::Gpr(lg, lr) = lhs {
        let int_res_range: Option<IntRange> = match (op, rhs) {
            (Op::Add | Op::Sub, ArithOperand::Gpr(_, rr)) => combine_add_sub_range(lr, rr),
            (Op::Add | Op::Sub, ArithOperand::Imm(_)) => combine_add_sub_range(lr, IntRange::I32),
            // Strictly positive small imm avoids `-0.0` (`0 * -3`) and stays <= 2^46 << 2^53.
            (Op::Mul, ArithOperand::Imm(imm)) if matches!(lr, IntRange::I32 | IntRange::U32) && (1..=32767).contains(&imm) => {
                Some(IntRange::Safe48)
            }
            (Op::BitOr | Op::BitAnd | Op::BitXor | Op::Shl | Op::Shr, ArithOperand::Gpr(_, _) | ArithOperand::Imm(_)) => {
                Some(IntRange::I32)
            }
            (Op::UShr, ArithOperand::Gpr(_, _) | ArithOperand::Imm(_)) => Some(IntRange::U32),
            _ => None,
        };
        if let Some(res_range) = int_res_range {
            // Pick destination GPR: either `store_int_gpr`, or a free `VSTACK_GPRS` (if pushing to stack),
            // or `Reg::Rax` (if converting to `store_num_xmm` / `VSlot::Num`).
            let (dst_g, push_gpr, store_to_xmm) = if let Some(sg) = store_int_gpr {
                unalias_gpr(a, vstack, sg)?;
                (sg, false, None)
            } else if let Some(sx) = store_num_xmm {
                unalias_xmm(a, vstack, sx, &[])?;
                (Reg::Rax, false, Some(sx))
            } else if allow_int_slots {
                if let Some(vg) = next_vstack_gpr(vstack) {
                    (vg, true, None)
                } else {
                    (Reg::Rax, false, None)
                }
            } else {
                (Reg::Rax, false, None)
            };

            match (op, rhs) {
                (Op::Add, ArithOperand::Gpr(rg, _)) => {
                    if dst_g == rg && dst_g != lg {
                        a.add_rr(dst_g, lg);
                    } else {
                        a.mov_rr(dst_g, lg);
                        a.add_rr(dst_g, rg);
                    }
                }
                (Op::Add, ArithOperand::Imm(imm)) => {
                    if dst_g != lg {
                        a.mov_rr(dst_g, lg);
                    }
                    a.add_r_imm32(dst_g, imm);
                }
                (Op::Sub, ArithOperand::Gpr(rg, _)) => {
                    if dst_g == rg && dst_g != lg {
                        a.mov_rr(Reg::Rax, lg);
                        a.sub_rr(Reg::Rax, rg);
                        a.mov_rr(dst_g, Reg::Rax);
                    } else {
                        if dst_g != lg {
                            a.mov_rr(dst_g, lg);
                        }
                        a.sub_rr(dst_g, rg);
                    }
                }
                (Op::Sub, ArithOperand::Imm(imm)) => {
                    if dst_g != lg {
                        a.mov_rr(dst_g, lg);
                    }
                    a.sub_r_imm32(dst_g, imm);
                }
                (Op::Mul, ArithOperand::Imm(imm)) => match imm {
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
                (Op::BitOr, ArithOperand::Imm(0)) => {
                    a.movsxd_rr(dst_g, lg);
                }
                (Op::BitOr, ArithOperand::Imm(imm)) => {
                    a.mov32_rr(dst_g, lg);
                    a.or32_r_imm32(dst_g, imm);
                    a.movsxd_rr(dst_g, dst_g);
                }
                (Op::BitAnd, ArithOperand::Imm(imm)) => {
                    a.mov32_rr(dst_g, lg);
                    a.and32_r_imm32(dst_g, imm);
                    a.movsxd_rr(dst_g, dst_g);
                }
                (Op::BitXor, ArithOperand::Imm(imm)) => {
                    a.mov32_rr(dst_g, lg);
                    a.xor32_r_imm32(dst_g, imm);
                    a.movsxd_rr(dst_g, dst_g);
                }
                (Op::Shl, ArithOperand::Imm(imm)) => {
                    a.mov32_rr(dst_g, lg);
                    a.shl32_r_imm8(dst_g, (imm as u32 & 31) as u8);
                    a.movsxd_rr(dst_g, dst_g);
                }
                (Op::Shr, ArithOperand::Imm(imm)) => {
                    a.mov32_rr(dst_g, lg);
                    a.sar32_r_imm8(dst_g, (imm as u32 & 31) as u8);
                    a.movsxd_rr(dst_g, dst_g);
                }
                (Op::UShr, ArithOperand::Imm(imm)) => {
                    a.mov32_rr(dst_g, lg);
                    a.shr32_r_imm8(dst_g, (imm as u32 & 31) as u8);
                }
                (Op::BitOr | Op::BitAnd | Op::BitXor, ArithOperand::Gpr(rg, _)) => {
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
                (Op::Shl | Op::Shr | Op::UShr, ArithOperand::Gpr(rg, _)) => {
                    a.mov32_rr(Reg::Rcx, rg);
                    a.mov32_rr(Reg::R9, lg);
                    match op {
                        Op::Shl => {
                            a.shl32_r_cl(Reg::R9);
                            a.movsxd_rr(dst_g, Reg::R9);
                        }
                        Op::Shr => {
                            a.sar32_r_cl(Reg::R9);
                            a.movsxd_rr(dst_g, Reg::R9);
                        }
                        Op::UShr => {
                            a.shr32_r_cl(Reg::R9);
                            a.mov32_rr(dst_g, Reg::R9);
                        }
                        _ => unreachable!(),
                    }
                }
                _ => unreachable!(),
            }

            if store_int_gpr.is_some() {
                return Some(());
            } else if let Some(sx) = store_to_xmm {
                a.cvtsi2sd64(sx, dst_g);
                return Some(());
            } else if push_gpr {
                vstack.push(VSlot::Gpr(dst_g, res_range));
                return Some(());
            } else {
                let dst_x = next_num_xmm(vstack)?;
                a.cvtsi2sd64(dst_x, dst_g);
                vstack.push(VSlot::Num(dst_x));
                return Some(());
            }
        }
    }

    // Fast path 2: XMM lhs with direct immediate bitwise op (skipping rhs f64 -> ToUint32!).
    if is_bitwise(op) {
        if let ArithOperand::Imm(imm) = rhs {
            let lhs_xmm = match lhs {
                ArithOperand::Xmm(x) => x,
                ArithOperand::Gpr(g, _) => {
                    a.cvtsi2sd64(XMM_TMP1, g);
                    XMM_TMP1
                }
                ArithOperand::Imm(i) => {
                    let c = a.const_f64(i as f64);
                    a.movsd_x_label(XMM_TMP1, c);
                    XMM_TMP1
                }
                ArithOperand::F64(v) => {
                    let c = a.const_f64(v);
                    a.movsd_x_label(XMM_TMP1, c);
                    XMM_TMP1
                }
            };
            emit_opt_to_int32(a, cold, Reg::R9, lhs_xmm);
            match op {
                Op::BitOr => a.or32_r_imm32(Reg::R9, imm),
                Op::BitAnd => a.and32_r_imm32(Reg::R9, imm),
                Op::BitXor => a.xor32_r_imm32(Reg::R9, imm),
                Op::Shl => a.shl32_r_imm8(Reg::R9, (imm as u32 & 31) as u8),
                Op::Shr => a.sar32_r_imm8(Reg::R9, (imm as u32 & 31) as u8),
                Op::UShr => {
                    a.shr32_r_imm8(Reg::R9, (imm as u32 & 31) as u8);
                    a.mov32_rr(Reg::R9, Reg::R9);
                }
                _ => unreachable!(),
            }
            if let Some(sg) = store_int_gpr {
                unalias_gpr(a, vstack, sg)?;
                a.movsxd_rr(sg, Reg::R9);
            } else if let Some(sx) = store_num_xmm {
                unalias_xmm(a, vstack, sx, &[])?;
                if matches!(op, Op::UShr) {
                    a.cvtsi2sd64(sx, Reg::R9);
                } else {
                    a.cvtsi2sd32(sx, Reg::R9);
                }
            } else if allow_int_slots {
                if let Some(vg) = next_vstack_gpr(vstack) {
                    if matches!(op, Op::UShr) {
                        a.mov32_rr(vg, Reg::R9);
                        vstack.push(VSlot::Gpr(vg, IntRange::U32));
                    } else {
                        a.movsxd_rr(vg, Reg::R9);
                        vstack.push(VSlot::Gpr(vg, IntRange::I32));
                    }
                    return Some(());
                }
                let dst = next_num_xmm(vstack)?;
                if matches!(op, Op::UShr) {
                    a.cvtsi2sd64(dst, Reg::R9);
                } else {
                    a.cvtsi2sd32(dst, Reg::R9);
                }
                vstack.push(VSlot::Num(dst));
            } else {
                let dst = next_num_xmm(vstack)?;
                if matches!(op, Op::UShr) {
                    a.cvtsi2sd64(dst, Reg::R9);
                } else {
                    a.cvtsi2sd32(dst, Reg::R9);
                }
                vstack.push(VSlot::Num(dst));
            }
            return Some(());
        }
    }

    // General path: XMM floating-point / bitwise arithmetic.
    if matches!(op, Op::Mul) && matches!(rhs, ArithOperand::Imm(2)) {
        if let ArithOperand::Xmm(xa) = lhs {
            let dst = match store_num_xmm {
                Some(d) => {
                    unalias_xmm(a, vstack, d, &[xa])?;
                    d
                }
                None => next_num_xmm(vstack)?,
            };
            if dst != xa {
                a.movsd_xx(dst, xa);
            }
            a.addsd_xx(dst, dst);
            if store_num_xmm.is_none() {
                vstack.push(VSlot::Num(dst));
            }
            return Some(());
        }
    }
    let xa = match lhs {
        ArithOperand::Xmm(x) => x,
        ArithOperand::Gpr(g, _) => {
            a.cvtsi2sd64(XMM_TMP1, g);
            XMM_TMP1
        }
        ArithOperand::Imm(i) => {
            let c = a.const_f64(i as f64);
            a.movsd_x_label(XMM_TMP1, c);
            XMM_TMP1
        }
        ArithOperand::F64(v) => {
            let c = a.const_f64(v);
            a.movsd_x_label(XMM_TMP1, c);
            XMM_TMP1
        }
    };
    let xb = match rhs {
        ArithOperand::Xmm(x) => x,
        ArithOperand::Gpr(g, _) => {
            a.cvtsi2sd64(XMM_TMP2, g);
            XMM_TMP2
        }
        ArithOperand::Imm(i) => {
            let c = a.const_f64(i as f64);
            a.movsd_x_label(XMM_TMP2, c);
            XMM_TMP2
        }
        ArithOperand::F64(v) => {
            let c = a.const_f64(v);
            a.movsd_x_label(XMM_TMP2, c);
            XMM_TMP2
        }
    };
    if let Some(sg) = store_int_gpr {
        // Only reachable for `is_i32_bitwise(op)` into a `BitwiseI32` IntReg!
        unalias_gpr(a, vstack, sg)?;
        emit_opt_to_int32(a, cold, Reg::R9, xa);
        emit_opt_to_uint32(a, cold, Reg::Rcx, xb);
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
        Some(d) => {
            unalias_xmm(a, vstack, d, &[xa, xb])?;
            d
        }
        None => next_num_xmm(vstack)?,
    };
    emit_opt_arith(a, cold, op, dst, xa, xb);
    if store_num_xmm.is_none() {
        vstack.push(VSlot::Num(dst));
    }
    Some(())
}

#[inline(always)]
fn hoist_idx_in(hoisted: &[HoistedObj], slot: u16) -> Option<usize> {
    hoisted.iter().position(|h| h.reg_slot == slot)
}

#[inline(always)]
fn combine_add_sub_range(a: IntRange, b: IntRange) -> Option<IntRange> {
    match (a, b) {
        (IntRange::I32 | IntRange::U32, IntRange::I32 | IntRange::U32) => Some(IntRange::Safe48),
        (IntRange::Safe48, IntRange::I32 | IntRange::U32) | (IntRange::I32 | IntRange::U32, IntRange::Safe48) => {
            Some(IntRange::Safe50)
        }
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

fn emit_guard_holder_methods(
    a: &mut Asm,
    layout: &HeapLayout,
    holder_id: u32,
    is_dict: bool,
    token: usize,
    slots: &[(u32, u32)],
    pre_miss: Label,
) {
    a.mov_r_imm64(Reg::Rax, holder_id as u64);
    a.cmp_r_m64(Reg::Rax, Mem::Base(R_CTX, CTX_OFF_OBJS_LEN));
    a.jcc(Cond::Ae, pre_miss);
    a.imul_r_imm32(Reg::R9, Reg::Rax, layout.obj_size);
    a.add_rr(Reg::R9, Reg::R11);
    a.cmp_m8_imm8(Mem::Base(Reg::R9, layout.obj_has_host_hooks), 0);
    a.jcc(Cond::Ne, pre_miss);
    if is_dict {
        a.mov_rm(Reg::R9, Mem::Base(Reg::R9, layout.obj_props + layout.pmap_dict));
        a.test_rr(Reg::R9, Reg::R9);
        a.jcc(Cond::E, pre_miss);
        a.mov_r_imm64(Reg::R10, token as u64);
        a.cmp_r_m64(Reg::R10, Mem::Base(Reg::R9, layout.dict_token));
        a.jcc(Cond::Ne, pre_miss);
        a.mov_rm(Reg::R9, Mem::Base(Reg::R9, layout.dict_entries + layout.vec_ptr));
        for &(slot, fn_id) in slots {
            let eoff = (slot as i32) * layout.dict_entry_size;
            a.cmp_m8_imm8(Mem::Base(Reg::R9, eoff + layout.dict_entry_tag_off), layout.dict_entry_tag_some);
            a.jcc(Cond::Ne, pre_miss);
            let poff = eoff + layout.dict_entry_prop_off + layout.prop_slot;
            a.cmp_m8_imm8(Mem::Base(Reg::R9, poff + layout.slot_tag_off), layout.slot_tag_data);
            a.jcc(Cond::Ne, pre_miss);
            a.cmp_m8_imm8(Mem::Base(Reg::R9, poff + layout.slot_data_val_off + VAL_OFF_TAG), TAG_OBJECT);
            a.jcc(Cond::Ne, pre_miss);
            a.cmp_m32_imm32(Mem::Base(Reg::R9, poff + layout.slot_data_val_off + VAL_OFF_OBJ), fn_id);
            a.jcc(Cond::Ne, pre_miss);
        }
    } else {
        a.cmp_m64_imm32(Mem::Base(Reg::R9, layout.obj_props + layout.pmap_dict), 0);
        a.jcc(Cond::Ne, pre_miss);
        a.mov_rm(Reg::R8, Mem::Base(Reg::R9, layout.obj_props + layout.pmap_shape));
        a.test_rr(Reg::R8, Reg::R8);
        a.jcc(Cond::E, pre_miss);
        a.add_r_imm32(Reg::R8, layout.rc_data_off);
        a.mov_r_imm64(Reg::R10, token as u64);
        a.cmp_rr(Reg::R8, Reg::R10);
        a.jcc(Cond::Ne, pre_miss);
        a.mov_rm(Reg::R9, Mem::Base(Reg::R9, layout.obj_props + layout.pmap_vals_ptr));
        for &(slot, fn_id) in slots {
            let poff = (slot as i32) * layout.prop_size + layout.prop_slot;
            a.cmp_m8_imm8(Mem::Base(Reg::R9, poff + layout.slot_tag_off), layout.slot_tag_data);
            a.jcc(Cond::Ne, pre_miss);
            a.cmp_m8_imm8(Mem::Base(Reg::R9, poff + layout.slot_data_val_off + VAL_OFF_TAG), TAG_OBJECT);
            a.jcc(Cond::Ne, pre_miss);
            a.cmp_m32_imm32(Mem::Base(Reg::R9, poff + layout.slot_data_val_off + VAL_OFF_OBJ), fn_id);
            a.jcc(Cond::Ne, pre_miss);
        }
    }
}

fn collect_call_saves(
    num_map: &[(u16, Xmm)],
    global_nums: &[GlobalNum],
    promoted_props: &[PromotedProp],
    hoisted_consts: &[HoistedConst],
    vstack: &[VSlot],
) -> (Vec<Xmm>, Vec<Reg>) {
    let mut xmms = Vec::new();
    #[cfg(not(windows))]
    {
        for &(_, x) in num_map {
            xmms.push(x);
        }
        for gn in global_nums {
            xmms.push(gn.xmm);
        }
        for pp in promoted_props {
            xmms.push(pp.xmm);
        }
        for hc in hoisted_consts {
            xmms.push(hc.xmm);
        }
    }
    #[cfg(windows)]
    let _ = (num_map, global_nums, promoted_props, hoisted_consts);
    for s in vstack {
        if let VSlot::Num(x) = *s {
            if !xmms.contains(&x) {
                xmms.push(x);
            }
        }
    }
    let mut gprs = Vec::new();
    for s in vstack {
        match *s {
            VSlot::Gpr(g, _) | VSlot::Bool(g) | VSlot::PrefixU32(_, g) | VSlot::StrAppend(_, _, g, _) => {
                if VSTACK_GPRS.contains(&g) && !gprs.contains(&g) {
                    gprs.push(g);
                }
            }
            VSlot::DynObjTmp { gpr_vals, gpr_id, .. } => {
                if VSTACK_GPRS.contains(&gpr_vals) && !gprs.contains(&gpr_vals) {
                    gprs.push(gpr_vals);
                }
                if VSTACK_GPRS.contains(&gpr_id) && !gprs.contains(&gpr_id) {
                    gprs.push(gpr_id);
                }
            }
            _ => {}
        }
    }
    (xmms, gprs)
}

fn emit_save_for_c_call(a: &mut Asm, xmms: &[Xmm], gprs: &[Reg]) {
    let mut slot = 0i32;
    for &x in xmms {
        a.movsd_mx(Mem::Base(Reg::Rsp, CALL_SPILL_OFF + slot * 8), x);
        slot += 1;
    }
    for &g in gprs {
        a.mov_mr(Mem::Base(Reg::Rsp, CALL_SPILL_OFF + slot * 8), g);
        slot += 1;
    }
}

fn emit_restore_after_c_call(a: &mut Asm, xmms: &[Xmm], gprs: &[Reg]) {
    let mut slot = 0i32;
    for &x in xmms {
        a.movsd_xm(x, Mem::Base(Reg::Rsp, CALL_SPILL_OFF + slot * 8));
        slot += 1;
    }
    for &g in gprs {
        a.mov_rm(g, Mem::Base(Reg::Rsp, CALL_SPILL_OFF + slot * 8));
        slot += 1;
    }
}

fn hoisted_length_gpr(proto: &FuncProto, h: &HoistedObj, ic: u32) -> Option<Reg> {
    match h.kind {
        HoistKind::Float64Array { gpr_len, .. }
        | HoistKind::Int32Array { gpr_len, .. }
        | HoistKind::DenseArray { gpr_len, .. }
        | HoistKind::DenseArrayOfObjs { gpr_len, .. }
        | HoistKind::AsciiStr { gpr_len, .. }
            if proto.ics.get(ic as usize).is_some_and(|e| e.name == atoms::LENGTH) =>
        {
            Some(gpr_len)
        }
        _ => None,
    }
}

fn emit_hoisted_prop_read(
    a: &mut Asm,
    layout: &HeapLayout,
    proto: &FuncProto,
    resolved_ic_slots: &std::collections::HashMap<u32, u32>,
    h: &HoistedObj,
    ic: u32,
    dst: Xmm,
    deopt: Label,
) -> Option<()> {
    match h.kind {
        HoistKind::ShapedObj { gpr_vals: Some(gpr_vals), .. } => {
            let slot = *resolved_ic_slots.get(&ic)? as i32;
            let base_off = slot * layout.prop_size + layout.prop_slot + layout.slot_data_val_off;
            a.cmp_m8_imm8(Mem::Base(gpr_vals, base_off + VAL_OFF_TAG), TAG_NUMBER);
            a.jcc(Cond::Ne, deopt);
            a.movsd_xm(dst, Mem::Base(gpr_vals, base_off + VAL_OFF_NUM));
            Some(())
        }
        HoistKind::Float64Array { gpr_len, .. }
        | HoistKind::Int32Array { gpr_len, .. }
        | HoistKind::DenseArray { gpr_len, .. }
        | HoistKind::DenseArrayOfObjs { gpr_len, .. }
        | HoistKind::AsciiStr { gpr_len, .. } => {
            if proto.ics.get(ic as usize)?.name != atoms::LENGTH {
                return None;
            }
            a.cvtsi2sd64(dst, gpr_len);
            Some(())
        }
        HoistKind::DenseArrayPush { gpr_obj, cached, .. } => {
            if proto.ics.get(ic as usize)?.name != atoms::LENGTH {
                return None;
            }
            if let Some((_, gpr_len, _)) = cached {
                a.cvtsi2sd64(dst, gpr_len);
            } else {
                let arr_len_off = layout.obj_kind + layout.kind_array_off + layout.arr_len;
                a.mov32_rm(Reg::Rax, Mem::Base(gpr_obj, arr_len_off));
                a.cvtsi2sd64(dst, Reg::Rax);
            }
            Some(())
        }
        HoistKind::ShapedObj { gpr_vals: None, .. }
        | HoistKind::UpvalClosure { .. }
        | HoistKind::MathObj { .. }
        | HoistKind::MapOps { .. }
        | HoistKind::SetOps { .. } => None,
    }
}

fn emit_opt_to_int32(a: &mut Asm, cold: &mut Vec<OptCold>, dst: Reg, src: Xmm) {
    let slow = a.label();
    let done = a.label();
    a.cvttsd2si64(dst, src);
    a.mov_rr(Reg::R10, dst);
    a.neg_r(Reg::R10);
    a.jcc(Cond::O, slow);
    a.bind(done);
    cold.push(OptCold::ToInt32 { label: slow, resume: done, src, dst });
}

fn emit_opt_to_uint32(a: &mut Asm, cold: &mut Vec<OptCold>, dst: Reg, src: Xmm) {
    let slow = a.label();
    let done = a.label();
    a.cvttsd2si64(dst, src);
    a.mov_rr(Reg::R10, dst);
    a.neg_r(Reg::R10);
    a.jcc(Cond::O, slow);
    a.bind(done);
    cold.push(OptCold::ToUint32 { label: slow, resume: done, src, dst });
}

fn emit_opt_arith(a: &mut Asm, cold: &mut Vec<OptCold>, op: Op, dst: Xmm, lhs: Xmm, rhs: Xmm) {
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
            emit_opt_to_int32(a, cold, Reg::R9, lhs);
            emit_opt_to_uint32(a, cold, Reg::Rcx, rhs);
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

fn emit_int_jncmp(a: &mut Asm, cmp: u8, target: Label) {
    let cc = match cmp {
        0 => Cond::Ge, // not <
        1 => Cond::Le, // not >
        2 => Cond::G,  // not <=
        3 => Cond::L,  // not >=
        4 => Cond::Ne, // not ==
        _ => Cond::E,  // not !=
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
fn is_bitwise(op: Op) -> bool {
    matches!(op, Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr | Op::UShr)
}

#[inline(always)]
fn is_i32_bitwise(op: Op) -> bool {
    matches!(op, Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr | Op::BitNot)
}

#[inline(always)]
fn is_fast_arith(op: Op) -> bool {
    matches!(op, Op::Add | Op::Sub | Op::Mul | Op::Div | Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr | Op::UShr)
}

#[allow(clippy::too_many_arguments)]
fn emit_inlined_global_fn(
    a: &mut Asm,
    cold: &mut Vec<OptCold>,
    vstack: &mut Vec<VSlot>,
    callee: &FuncProto,
    args: &[VSlot],
    depth: usize,
    global_nums: &[GlobalNum],
    global_fns: &[GlobalFn],
    c_one: Label,
    c_neg_mask: Label,
) -> Option<()> {
    let base_off = CALL_SPILL_OFF + (depth as i32) * 16;
    for (i, &arg) in args.iter().enumerate() {
        let off = base_off + (i as i32) * 8;
        match arg {
            VSlot::Num(x) => a.movsd_mx(Mem::Base(Reg::Rsp, off), x),
            VSlot::Gpr(g, _) => {
                a.cvtsi2sd64(XMM_TMP1, g);
                a.movsd_mx(Mem::Base(Reg::Rsp, off), XMM_TMP1);
            }
            _ => return None,
        }
    }
    let next_xmm = |vs: &[VSlot]| -> Option<Xmm> {
        VSTACK_XMMS.iter().copied().find(|&x| !vs.iter().any(|s| matches!(s, VSlot::Num(vx) if *vx == x)))
    };
    let to_xmm = |a: &mut Asm, slot: VSlot, tmp: Xmm| -> Option<Xmm> {
        match slot {
            VSlot::Num(x) => Some(x),
            VSlot::Gpr(g, _) => {
                a.cvtsi2sd64(tmp, g);
                Some(tmp)
            }
            _ => None,
        }
    };
    let mut pc = callee.entry_pc;
    while pc < callee.ops.len() {
        let op = callee.ops[pc];
        match op {
            Op::Nop | Op::ToNumeric => pc += 1,
            Op::Undef => {
                vstack.push(VSlot::Undef);
                pc += 1;
            }
            Op::Int(i) => {
                let dst = next_xmm(vstack)?;
                let c = a.const_f64(i as f64);
                a.movsd_x_label(dst, c);
                vstack.push(VSlot::Num(dst));
                pc += 1;
            }
            Op::Const(k) => {
                let Some(Value::Number(v)) = callee.consts.get(k as usize) else { return None };
                let dst = next_xmm(vstack)?;
                let c = a.const_f64(*v);
                a.movsd_x_label(dst, c);
                vstack.push(VSlot::Num(dst));
                pc += 1;
            }
            Op::GetReg(r) | Op::GetRegChecked { slot: r, .. } => {
                let dst = next_xmm(vstack)?;
                a.movsd_xm(dst, Mem::Base(Reg::Rsp, base_off + (r as i32) * 8));
                vstack.push(VSlot::Num(dst));
                pc += 1;
            }
            Op::Pop => {
                vstack.pop()?;
                pc += 1;
            }
            Op::Dup => {
                let top = *vstack.last()?;
                match top {
                    VSlot::Num(x) => {
                        let dst = next_xmm(vstack)?;
                        a.movsd_xx(dst, x);
                        vstack.push(VSlot::Num(dst));
                    }
                    VSlot::Undef => vstack.push(VSlot::Undef),
                    VSlot::GlobalFn(gi) => vstack.push(VSlot::GlobalFn(gi)),
                    _ => return None,
                }
                pc += 1;
            }
            Op::GetGlobal(ic) => {
                let atom = callee.ics.get(ic as usize)?.name;
                if let Some(gi) = global_fns.iter().position(|f| f.atom == atom) {
                    vstack.push(VSlot::GlobalFn(gi));
                } else if let Some(gn) = global_nums.iter().find(|g| g.atom == atom) {
                    let dst = next_xmm(vstack)?;
                    a.movsd_xx(dst, gn.xmm);
                    vstack.push(VSlot::Num(dst));
                } else {
                    return None;
                }
                pc += 1;
            }
            Op::SetGlobal(atom_u32) => {
                let atom = crate::value::Atom(atom_u32);
                let gn = global_nums.iter().find(|g| g.atom == atom && g.is_written)?;
                let src = vstack.pop()?;
                match src {
                    VSlot::Num(x) => a.movsd_xx(gn.xmm, x),
                    VSlot::Gpr(g, _) => a.cvtsi2sd64(gn.xmm, g),
                    _ => return None,
                }
                pc += 1;
            }
            Op::Add | Op::Sub | Op::Mul | Op::Div | Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr | Op::UShr => {
                let sb = vstack.pop()?;
                let sa = vstack.pop()?;
                let xa = to_xmm(a, sa, XMM_TMP1)?;
                let xb = to_xmm(a, sb, XMM_TMP2)?;
                let dst = next_xmm(vstack)?;
                emit_opt_arith(a, cold, op, dst, xa, xb);
                vstack.push(VSlot::Num(dst));
                pc += 1;
            }
            Op::Neg => {
                let top = vstack.pop()?;
                let dst = next_xmm(vstack)?;
                let xa = to_xmm(a, top, dst)?;
                a.movsd_xx(dst, xa);
                a.xorpd_x_label(dst, c_neg_mask);
                vstack.push(VSlot::Num(dst));
                pc += 1;
            }
            Op::Inc => {
                let top = vstack.pop()?;
                let dst = next_xmm(vstack)?;
                let xa = to_xmm(a, top, dst)?;
                a.movsd_xx(dst, xa);
                a.addsd_x_label(dst, c_one);
                vstack.push(VSlot::Num(dst));
                pc += 1;
            }
            Op::Dec => {
                let top = vstack.pop()?;
                let dst = next_xmm(vstack)?;
                let xa = to_xmm(a, top, dst)?;
                a.movsd_xx(dst, xa);
                a.movsd_x_label(XMM_TMP1, c_one);
                a.subsd_xx(dst, XMM_TMP1);
                vstack.push(VSlot::Num(dst));
                pc += 1;
            }
            Op::BitNot => {
                let top = vstack.pop()?;
                let xa = to_xmm(a, top, XMM_TMP1)?;
                emit_opt_to_int32(a, cold, Reg::Rax, xa);
                a.not32_r(Reg::Rax);
                let dst = next_xmm(vstack)?;
                a.cvtsi2sd32(dst, Reg::Rax);
                vstack.push(VSlot::Num(dst));
                pc += 1;
            }
            Op::ArithRR { a: ra, b: rb } => {
                let arith_op = callee.ops[pc + 3];
                a.movsd_xm(XMM_TMP1, Mem::Base(Reg::Rsp, base_off + (ra as i32) * 8));
                a.movsd_xm(XMM_TMP2, Mem::Base(Reg::Rsp, base_off + (rb as i32) * 8));
                let dst = next_xmm(vstack)?;
                emit_opt_arith(a, cold, arith_op, dst, XMM_TMP1, XMM_TMP2);
                vstack.push(VSlot::Num(dst));
                pc += 4;
            }
            Op::ArithRI { a: ra, imm } => {
                let arith_op = callee.ops[pc + 3];
                a.movsd_xm(XMM_TMP1, Mem::Base(Reg::Rsp, base_off + (ra as i32) * 8));
                let c = a.const_f64(imm as f64);
                a.movsd_x_label(XMM_TMP2, c);
                let dst = next_xmm(vstack)?;
                emit_opt_arith(a, cold, arith_op, dst, XMM_TMP1, XMM_TMP2);
                vstack.push(VSlot::Num(dst));
                pc += 4;
            }
            Op::ArithRK { a: ra, k } => {
                let arith_op = callee.ops[pc + 3];
                let Some(Value::Number(v)) = callee.consts.get(k as usize) else { return None };
                a.movsd_xm(XMM_TMP1, Mem::Base(Reg::Rsp, base_off + (ra as i32) * 8));
                let c = a.const_f64(*v);
                a.movsd_x_label(XMM_TMP2, c);
                let dst = next_xmm(vstack)?;
                emit_opt_arith(a, cold, arith_op, dst, XMM_TMP1, XMM_TMP2);
                vstack.push(VSlot::Num(dst));
                pc += 4;
            }
            Op::ArithTR { b: rb } => {
                let arith_op = callee.ops[pc + 2];
                let sa = vstack.pop()?;
                let xa = to_xmm(a, sa, XMM_TMP1)?;
                a.movsd_xm(XMM_TMP2, Mem::Base(Reg::Rsp, base_off + (rb as i32) * 8));
                let dst = next_xmm(vstack)?;
                emit_opt_arith(a, cold, arith_op, dst, xa, XMM_TMP2);
                vstack.push(VSlot::Num(dst));
                pc += 3;
            }
            Op::ArithTI { imm } => {
                let arith_op = callee.ops[pc + 2];
                let sa = vstack.pop()?;
                let xa = to_xmm(a, sa, XMM_TMP1)?;
                let c = a.const_f64(imm as f64);
                a.movsd_x_label(XMM_TMP2, c);
                let dst = next_xmm(vstack)?;
                emit_opt_arith(a, cold, arith_op, dst, xa, XMM_TMP2);
                vstack.push(VSlot::Num(dst));
                pc += 3;
            }
            Op::ArithTK { k } => {
                let arith_op = callee.ops[pc + 2];
                let Some(Value::Number(v)) = callee.consts.get(k as usize) else { return None };
                let sa = vstack.pop()?;
                let xa = to_xmm(a, sa, XMM_TMP1)?;
                let c = a.const_f64(*v);
                a.movsd_x_label(XMM_TMP2, c);
                let dst = next_xmm(vstack)?;
                emit_opt_arith(a, cold, arith_op, dst, xa, XMM_TMP2);
                vstack.push(VSlot::Num(dst));
                pc += 3;
            }
            Op::Call(sub_argc) => {
                let mut sub_args = Vec::with_capacity(sub_argc as usize);
                for _ in 0..sub_argc {
                    sub_args.push(vstack.pop()?);
                }
                sub_args.reverse();
                let VSlot::Undef = vstack.pop()? else { return None };
                let VSlot::GlobalFn(sub_gi) = vstack.pop()? else { return None };
                emit_inlined_global_fn(
                    a,
                    cold,
                    vstack,
                    &global_fns[sub_gi].proto,
                    &sub_args,
                    depth + 1,
                    global_nums,
                    global_fns,
                    c_one,
                    c_neg_mask,
                )?;
                pc += 1;
            }
            Op::Return => return Some(()),
            _ => return None,
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn emit_inlined_method(
    a: &mut Asm,
    cold: &mut Vec<OptCold>,
    vstack: &mut Vec<VSlot>,
    layout: &HeapLayout,
    recv_hi: usize,
    callee: &FuncProto,
    args: &[VSlot],
    depth: usize,
    hoisted: &[HoistedObj],
    method_prop_slots: &std::collections::HashMap<(usize, crate::value::Atom), u32>,
    inlined_methods: &[InlinedMethod],
    c_one: Label,
    c_neg_mask: Label,
) -> Option<()> {
    #[derive(Copy, Clone)]
    enum MArg {
        Obj(usize),
        NumOff(i32),
    }
    let base_off = CALL_SPILL_OFF + (depth as i32) * 16;
    let mut margs: Vec<MArg> = Vec::with_capacity(args.len());
    for (i, &arg) in args.iter().enumerate() {
        match arg {
            VSlot::Obj(ahi) => margs.push(MArg::Obj(ahi)),
            VSlot::Num(x) => {
                let off = base_off + (i as i32) * 8;
                a.movsd_mx(Mem::Base(Reg::Rsp, off), x);
                margs.push(MArg::NumOff(off));
            }
            VSlot::Gpr(g, _) => {
                let off = base_off + (i as i32) * 8;
                a.cvtsi2sd64(XMM_TMP1, g);
                a.movsd_mx(Mem::Base(Reg::Rsp, off), XMM_TMP1);
                margs.push(MArg::NumOff(off));
            }
            _ => return None,
        }
    }
    let next_xmm = |vs: &[VSlot]| -> Option<Xmm> {
        VSTACK_XMMS.iter().copied().find(|&x| !vs.iter().any(|s| matches!(s, VSlot::Num(vx) if *vx == x)))
    };
    let to_xmm = |a: &mut Asm, slot: VSlot, tmp: Xmm| -> Option<Xmm> {
        match slot {
            VSlot::Num(x) => Some(x),
            VSlot::Gpr(g, _) => {
                a.cvtsi2sd64(tmp, g);
                Some(tmp)
            }
            _ => None,
        }
    };
    let load_shaped_prop = |a: &mut Asm, vs: &mut Vec<VSlot>, hi: usize, atom: crate::value::Atom| -> Option<()> {
        let pslot = *method_prop_slots.get(&(hi, atom))? as i32;
        let HoistKind::ShapedObj { gpr_vals: Some(gpr_vals), .. } = hoisted[hi].kind else {
            return None;
        };
        let off = pslot * layout.prop_size + layout.prop_slot + layout.slot_data_val_off + VAL_OFF_NUM;
        let dst = next_xmm(vs)?;
        a.movsd_xm(dst, Mem::Base(gpr_vals, off));
        vs.push(VSlot::Num(dst));
        Some(())
    };
    let mut pc = callee.entry_pc;
    while pc < callee.ops.len() {
        let op = callee.ops[pc];
        match op {
            Op::Nop | Op::ToNumeric => pc += 1,
            Op::LoadThis => {
                vstack.push(VSlot::Obj(recv_hi));
                pc += 1;
            }
            Op::Int(i) => {
                let dst = next_xmm(vstack)?;
                let c = a.const_f64(i as f64);
                a.movsd_x_label(dst, c);
                vstack.push(VSlot::Num(dst));
                pc += 1;
            }
            Op::Const(k) => {
                let Some(Value::Number(v)) = callee.consts.get(k as usize) else { return None };
                let dst = next_xmm(vstack)?;
                let c = a.const_f64(*v);
                a.movsd_x_label(dst, c);
                vstack.push(VSlot::Num(dst));
                pc += 1;
            }
            Op::GetReg(r) | Op::GetRegChecked { slot: r, .. } => {
                match *margs.get(r as usize)? {
                    MArg::Obj(ahi) => vstack.push(VSlot::Obj(ahi)),
                    MArg::NumOff(off) => {
                        let dst = next_xmm(vstack)?;
                        a.movsd_xm(dst, Mem::Base(Reg::Rsp, off));
                        vstack.push(VSlot::Num(dst));
                    }
                }
                pc += 1;
            }
            Op::Pop => {
                vstack.pop()?;
                pc += 1;
            }
            Op::Dup => {
                let top = *vstack.last()?;
                match top {
                    VSlot::Num(x) => {
                        let dst = next_xmm(vstack)?;
                        a.movsd_xx(dst, x);
                        vstack.push(VSlot::Num(dst));
                    }
                    VSlot::Obj(hi) => vstack.push(VSlot::Obj(hi)),
                    VSlot::JsMethodFn(hi, mi) => vstack.push(VSlot::JsMethodFn(hi, mi)),
                    _ => return None,
                }
                pc += 1;
            }
            Op::GetProp(ic) => {
                let VSlot::Obj(hi) = vstack.pop()? else { return None };
                let atom = callee.ics.get(ic as usize)?.name;
                load_shaped_prop(a, vstack, hi, atom)?;
                pc += 1;
            }
            Op::GetRegProp { slot: r, name: ic } | Op::GetRegCheckedProp { slot: r, aux: ic } => {
                let real_ic = if matches!(op, Op::GetRegCheckedProp { .. }) {
                    *callee.aux.get(ic as usize + 1)?
                } else {
                    ic
                };
                let MArg::Obj(hi) = *margs.get(r as usize)? else { return None };
                let atom = callee.ics.get(real_ic as usize)?.name;
                load_shaped_prop(a, vstack, hi, atom)?;
                pc += 1;
            }
            Op::GetMethod(ic) => {
                let VSlot::Obj(hi) = vstack.pop()? else { return None };
                let atom = callee.ics.get(ic as usize)?.name;
                let mi = inlined_methods.iter().position(|m| m.recv_hi == hi && m.atom == atom)?;
                vstack.push(VSlot::JsMethodFn(hi, mi));
                vstack.push(VSlot::Obj(hi));
                pc += 1;
            }
            Op::Call(sub_argc) => {
                let mut sub_args = Vec::with_capacity(sub_argc as usize);
                for _ in 0..sub_argc {
                    sub_args.push(vstack.pop()?);
                }
                sub_args.reverse();
                let VSlot::Obj(sub_hi) = vstack.pop()? else { return None };
                let VSlot::JsMethodFn(fn_hi, sub_mi) = vstack.pop()? else { return None };
                if fn_hi != sub_hi {
                    return None;
                }
                emit_inlined_method(
                    a,
                    cold,
                    vstack,
                    layout,
                    sub_hi,
                    &inlined_methods[sub_mi].proto,
                    &sub_args,
                    depth + 1,
                    hoisted,
                    method_prop_slots,
                    inlined_methods,
                    c_one,
                    c_neg_mask,
                )?;
                pc += 1;
            }
            Op::Add | Op::Sub | Op::Mul | Op::Div | Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr | Op::UShr => {
                let sb = vstack.pop()?;
                let sa = vstack.pop()?;
                let xa = to_xmm(a, sa, XMM_TMP1)?;
                let xb = to_xmm(a, sb, XMM_TMP2)?;
                let dst = next_xmm(vstack)?;
                emit_opt_arith(a, cold, op, dst, xa, xb);
                vstack.push(VSlot::Num(dst));
                pc += 1;
            }
            Op::Neg => {
                let top = vstack.pop()?;
                let dst = next_xmm(vstack)?;
                let xa = to_xmm(a, top, dst)?;
                a.movsd_xx(dst, xa);
                a.xorpd_x_label(dst, c_neg_mask);
                vstack.push(VSlot::Num(dst));
                pc += 1;
            }
            Op::Inc => {
                let top = vstack.pop()?;
                let dst = next_xmm(vstack)?;
                let xa = to_xmm(a, top, dst)?;
                a.movsd_xx(dst, xa);
                a.addsd_x_label(dst, c_one);
                vstack.push(VSlot::Num(dst));
                pc += 1;
            }
            Op::Dec => {
                let top = vstack.pop()?;
                let dst = next_xmm(vstack)?;
                let xa = to_xmm(a, top, dst)?;
                a.movsd_xx(dst, xa);
                a.movsd_x_label(XMM_TMP1, c_one);
                a.subsd_xx(dst, XMM_TMP1);
                vstack.push(VSlot::Num(dst));
                pc += 1;
            }
            Op::BitNot => {
                let top = vstack.pop()?;
                let xa = to_xmm(a, top, XMM_TMP1)?;
                emit_opt_to_int32(a, cold, Reg::Rax, xa);
                a.not32_r(Reg::Rax);
                let dst = next_xmm(vstack)?;
                a.cvtsi2sd32(dst, Reg::Rax);
                vstack.push(VSlot::Num(dst));
                pc += 1;
            }
            Op::ArithRR { a: ra, b: rb } => {
                let arith_op = callee.ops[pc + 3];
                let MArg::NumOff(oa) = *margs.get(ra as usize)? else { return None };
                let MArg::NumOff(ob) = *margs.get(rb as usize)? else { return None };
                a.movsd_xm(XMM_TMP1, Mem::Base(Reg::Rsp, oa));
                a.movsd_xm(XMM_TMP2, Mem::Base(Reg::Rsp, ob));
                let dst = next_xmm(vstack)?;
                emit_opt_arith(a, cold, arith_op, dst, XMM_TMP1, XMM_TMP2);
                vstack.push(VSlot::Num(dst));
                pc += 4;
            }
            Op::ArithRI { a: ra, imm } => {
                let arith_op = callee.ops[pc + 3];
                let MArg::NumOff(oa) = *margs.get(ra as usize)? else { return None };
                a.movsd_xm(XMM_TMP1, Mem::Base(Reg::Rsp, oa));
                let c = a.const_f64(imm as f64);
                a.movsd_x_label(XMM_TMP2, c);
                let dst = next_xmm(vstack)?;
                emit_opt_arith(a, cold, arith_op, dst, XMM_TMP1, XMM_TMP2);
                vstack.push(VSlot::Num(dst));
                pc += 4;
            }
            Op::ArithRK { a: ra, k } => {
                let arith_op = callee.ops[pc + 3];
                let MArg::NumOff(oa) = *margs.get(ra as usize)? else { return None };
                let Some(Value::Number(v)) = callee.consts.get(k as usize) else { return None };
                a.movsd_xm(XMM_TMP1, Mem::Base(Reg::Rsp, oa));
                let c = a.const_f64(*v);
                a.movsd_x_label(XMM_TMP2, c);
                let dst = next_xmm(vstack)?;
                emit_opt_arith(a, cold, arith_op, dst, XMM_TMP1, XMM_TMP2);
                vstack.push(VSlot::Num(dst));
                pc += 4;
            }
            Op::ArithTR { b: rb } => {
                let arith_op = callee.ops[pc + 2];
                let MArg::NumOff(ob) = *margs.get(rb as usize)? else { return None };
                let sa = vstack.pop()?;
                let xa = to_xmm(a, sa, XMM_TMP1)?;
                a.movsd_xm(XMM_TMP2, Mem::Base(Reg::Rsp, ob));
                let dst = next_xmm(vstack)?;
                emit_opt_arith(a, cold, arith_op, dst, xa, XMM_TMP2);
                vstack.push(VSlot::Num(dst));
                pc += 3;
            }
            Op::ArithTI { imm } => {
                let arith_op = callee.ops[pc + 2];
                let sa = vstack.pop()?;
                let xa = to_xmm(a, sa, XMM_TMP1)?;
                let c = a.const_f64(imm as f64);
                a.movsd_x_label(XMM_TMP2, c);
                let dst = next_xmm(vstack)?;
                emit_opt_arith(a, cold, arith_op, dst, xa, XMM_TMP2);
                vstack.push(VSlot::Num(dst));
                pc += 3;
            }
            Op::ArithTK { k } => {
                let arith_op = callee.ops[pc + 2];
                let Some(Value::Number(v)) = callee.consts.get(k as usize) else { return None };
                let sa = vstack.pop()?;
                let xa = to_xmm(a, sa, XMM_TMP1)?;
                let c = a.const_f64(*v);
                a.movsd_x_label(XMM_TMP2, c);
                let dst = next_xmm(vstack)?;
                emit_opt_arith(a, cold, arith_op, dst, xa, XMM_TMP2);
                vstack.push(VSlot::Num(dst));
                pc += 3;
            }
            Op::Return => return Some(()),
            _ => return None,
        }
    }
    None
}
