//! ABI bridge and verified memory-layout constants between Rust (`slop_js`) and JIT code.
//!
//! JIT code never assumes unstable Rust field offsets on `Runtime`, `Heap`, or `Vec`:
//! instead, the entry trampoline passes a `#[repr(C)]` [`JitCtx`] holding raw pointers
//! and lengths, and every helper refreshes `JitCtx` after mutating VM stacks.

#![allow(dead_code)]

use crate::bytecode::PropIc;
use crate::heap::{ArrayData, BufferData, Dict, Env, EnvId, Kind, Object, Prop, PropMap, PropVec, Shape, Slot, TaKind, TypedArrayData};
use crate::interp::Runtime;
use crate::value::Value;
use std::cell::UnsafeCell;
use std::mem::offset_of;
use std::rc::Rc;
use std::sync::OnceLock;

/// Direct-mapped inline cache entry for `Op::SetGlobal(atom)` (32 bytes, power-of-2 stride).
pub const GLOBAL_SET_IC_LEN: usize = 128;
pub const GLOBAL_SET_IC_MASK: usize = GLOBAL_SET_IC_LEN - 1;

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub struct GlobalSetIc {
    /// `Dict::token` of the global object (0 = empty; dict tokens are globally unique & odd).
    pub shape: usize,
    /// `Atom.0` of the global variable name.
    pub atom: u32,
    /// `rt.global_lex_gen` at the time the entry was cached.
    pub lex_gen: u32,
    /// Entry index inside `global.props.dict.entries`.
    pub slot: u32,
    pub _pad0: u32,
    pub _pad1: u64,
}

const _: () = assert!(std::mem::size_of::<GlobalSetIc>() == 32);

pub const GSIC_SIZE: i32 = std::mem::size_of::<GlobalSetIc>() as i32;
pub const GSIC_OFF_SHAPE: i32 = offset_of!(GlobalSetIc, shape) as i32;
pub const GSIC_OFF_ATOM: i32 = offset_of!(GlobalSetIc, atom) as i32;
pub const GSIC_OFF_LEX_GEN: i32 = offset_of!(GlobalSetIc, lex_gen) as i32;
pub const GSIC_OFF_SLOT: i32 = offset_of!(GlobalSetIc, slot) as i32;

thread_local! {
    /// Per-thread direct-mapped `Op::SetGlobal` inline cache table (4 KB, L1-resident).
    /// Safe across multiple `Runtime`s on the same thread because `Dict::token` is globally
    /// unique per `Dict` and never reused.
    pub static GLOBAL_SET_ICS: UnsafeCell<[GlobalSetIc; GLOBAL_SET_IC_LEN]> = const {
        UnsafeCell::new([GlobalSetIc {
            shape: 0,
            atom: 0,
            lex_gen: 0,
            slot: 0,
            _pad0: 0,
            _pad1: 0,
        }; GLOBAL_SET_IC_LEN])
    };
}

/// Returns the fixed thread-local pointer to the `GlobalSetIc` table.
#[inline(always)]
pub fn global_set_ic_table_ptr() -> *const GlobalSetIc {
    GLOBAL_SET_ICS.with(|c| c.get() as *const GlobalSetIc)
}

/// Updates the thread-local `GlobalSetIc` entry for `atom`.
#[inline(always)]
pub fn update_global_set_ic(atom: u32, shape: usize, lex_gen: u32, slot: u32) {
    GLOBAL_SET_ICS.with(|c| {
        // SAFETY: `Runtime` and JIT code are single-threaded; no aliasing `&` reference exists here.
        let table = unsafe { &mut *c.get() };
        table[(atom as usize) & GLOBAL_SET_IC_MASK] = GlobalSetIc {
            shape,
            atom,
            lex_gen,
            slot,
            _pad0: 0,
            _pad1: 0,
        };
    });
}

// ---- Verified `Value` / `Option<Value>` layout constants ----

pub const VALUE_SIZE: i32 = 16;

pub const TAG_UNDEFINED: u8 = 0;
pub const TAG_NULL: u8 = 1;
pub const TAG_BOOL: u8 = 2;
pub const TAG_NUMBER: u8 = 3;
pub const TAG_STRING: u8 = 4;
pub const TAG_SYMBOL: u8 = 5;
pub const TAG_OBJECT: u8 = 6;
pub const TAG_BIGINT: u8 = 7;
/// `Option::<Value>::None` niche discriminant, derived directly from the compiler's layout.
pub const TAG_NONE: u8 = {
    let none: Option<Value> = None;
    // SAFETY: `Option<Value>` is 16 bytes and `None` has no initialized `Rc` payload.
    let bytes: [u8; 16] = unsafe { std::mem::transmute(none) };
    bytes[0]
};

/// Byte offsets inside a 16-byte `#[repr(u8)] Value`.
pub const VAL_OFF_TAG: i32 = 0;
pub const VAL_OFF_BOOL: i32 = 1;
pub const VAL_OFF_OBJ: i32 = 4;
pub const VAL_OFF_NUM: i32 = 8;

const _: () = assert!(std::mem::size_of::<Value>() == VALUE_SIZE as usize);
const _: () = assert!(std::mem::size_of::<Option<Value>>() == VALUE_SIZE as usize);

// ---- JIT exit codes ----

/// Function executed `Op::Return` normally; return value sits on `val_stack`
/// (or `Value::Undefined` if `val_len == stack_base`).
pub const EXIT_RETURN: u32 = 0;
/// Clean side-exit back to the bytecode interpreter at `ctx.exit_pc`.
pub const EXIT_BAILOUT: u32 = 1;
/// A JS exception (or termination) was raised; the thrown value is in `ctx.thrown`.
pub const EXIT_THROW: u32 = 2;

/// Fixed-layout execution context passed in `C_ARG_REGS[0]` (pinned in `rbx` inside JIT).
#[repr(C)]
pub struct JitCtx {
    pub rt: *mut Runtime,
    /// Pointer to `&mut heap.reg_stack[reg_base]` (may be dangling when `nregs == 0`).
    pub regs_ptr: *mut Option<Value>,
    /// Pointer to `heap.val_stack.as_mut_ptr()`.
    pub val_ptr: *mut Value,
    /// Current `heap.val_stack.len()` (synced before helper calls and on exit).
    pub val_len: usize,
    /// Current `heap.val_stack.capacity()`.
    pub val_cap: usize,
    /// `frame.stack_base as usize`.
    pub stack_base: usize,
    /// `frame.reg_base as usize` (used by helpers to refresh `regs_ptr` after realloc).
    pub reg_base: usize,
    /// `frame.code.consts.as_ptr()`.
    pub consts_ptr: *const Value,
    /// `tbase` passed into `run_inner` for `safepoint` / `temp_roots.truncate`.
    pub tbase: usize,
    /// Fast loop-back-edge countdown; when it reaches 0, JIT calls `jit_safepoint`.
    pub tick: u32,
    /// One of `EXIT_RETURN`, `EXIT_BAILOUT`, `EXIT_THROW`.
    pub exit_kind: u32,
    /// Bytecode `pc` to resume at when `exit_kind == EXIT_BAILOUT`.
    pub exit_pc: usize,
    /// Non-zero if `rt.steps_left.is_some()` (safepoint must run every loop iteration).
    pub has_steps: u32,
    pub _pad: u32,
    /// Pointer to `heap.objects.as_mut_ptr()` (refreshed after any helper that can alloc/GC).
    pub objs_ptr: *mut crate::heap::Object,
    /// `heap.objects.len()`.
    pub objs_len: usize,
    /// Pointer to `frame.code.ics.as_ptr()`.
    pub ics_ptr: *const crate::bytecode::PropIc,
    /// Pointer to `&frame.this`.
    pub this_ptr: *const Value,
    /// Pointer to `heap.envs.as_mut_ptr()`.
    pub envs_ptr: *mut Env,
    /// `heap.envs.len()`.
    pub envs_len: usize,
    /// Current frame's `env.0`.
    pub cur_env: u32,
    /// Current realm's `global.0`.
    pub global_obj: u32,
    /// Current `rt.global_lex_gen`.
    pub global_lex_gen: u32,
    /// `rt.html_dda` (the object ToBoolean calls false), or `u32::MAX`.
    pub html_dda: u32,
    /// Pointer to the thread-local `[GlobalSetIc; GLOBAL_SET_IC_LEN]` table.
    pub global_set_ic_ptr: *const GlobalSetIc,
    /// Thrown JS value when `exit_kind == EXIT_THROW` (Option-wrapped so Drop runs cleanly).
    pub thrown: Option<Value>,
}

pub const CTX_OFF_RT: i32 = offset_of!(JitCtx, rt) as i32;
pub const CTX_OFF_REGS_PTR: i32 = offset_of!(JitCtx, regs_ptr) as i32;
pub const CTX_OFF_VAL_PTR: i32 = offset_of!(JitCtx, val_ptr) as i32;
pub const CTX_OFF_VAL_LEN: i32 = offset_of!(JitCtx, val_len) as i32;
pub const CTX_OFF_VAL_CAP: i32 = offset_of!(JitCtx, val_cap) as i32;
pub const CTX_OFF_STACK_BASE: i32 = offset_of!(JitCtx, stack_base) as i32;
pub const CTX_OFF_REG_BASE: i32 = offset_of!(JitCtx, reg_base) as i32;
pub const CTX_OFF_CONSTS_PTR: i32 = offset_of!(JitCtx, consts_ptr) as i32;
pub const CTX_OFF_TBASE: i32 = offset_of!(JitCtx, tbase) as i32;
pub const CTX_OFF_TICK: i32 = offset_of!(JitCtx, tick) as i32;
pub const CTX_OFF_EXIT_KIND: i32 = offset_of!(JitCtx, exit_kind) as i32;
pub const CTX_OFF_EXIT_PC: i32 = offset_of!(JitCtx, exit_pc) as i32;
pub const CTX_OFF_HAS_STEPS: i32 = offset_of!(JitCtx, has_steps) as i32;
pub const CTX_OFF_OBJS_PTR: i32 = offset_of!(JitCtx, objs_ptr) as i32;
pub const CTX_OFF_OBJS_LEN: i32 = offset_of!(JitCtx, objs_len) as i32;
pub const CTX_OFF_ICS_PTR: i32 = offset_of!(JitCtx, ics_ptr) as i32;
pub const CTX_OFF_THIS_PTR: i32 = offset_of!(JitCtx, this_ptr) as i32;
pub const CTX_OFF_ENVS_PTR: i32 = offset_of!(JitCtx, envs_ptr) as i32;
pub const CTX_OFF_ENVS_LEN: i32 = offset_of!(JitCtx, envs_len) as i32;
pub const CTX_OFF_CUR_ENV: i32 = offset_of!(JitCtx, cur_env) as i32;
pub const CTX_OFF_GLOBAL_OBJ: i32 = offset_of!(JitCtx, global_obj) as i32;
pub const CTX_OFF_GLOBAL_LEX_GEN: i32 = offset_of!(JitCtx, global_lex_gen) as i32;
pub const CTX_OFF_HTML_DDA: i32 = offset_of!(JitCtx, html_dda) as i32;
pub const CTX_OFF_GLOBAL_SET_IC_PTR: i32 = offset_of!(JitCtx, global_set_ic_ptr) as i32;

/// Verified byte offsets and discriminant tags for inline x86-64 access to `Heap` structures.
///
/// Computed once at runtime from `std::mem::offset_of!` and live Rust instances so JIT code
/// never depends on hardcoded unstable Rust enum/Vec layouts.
#[derive(Copy, Clone, Debug)]
pub struct HeapLayout {
    pub obj_size: i32,
    pub obj_proto: i32,
    pub obj_props: i32,
    pub obj_kind: i32,
    pub obj_host: i32,
    pub obj_has_host_hooks: i32,
    pub obj_extensible: i32,
    /// For `Option<ObjId>`: byte offset of discriminant (0 or 4), tag for `Some`, and payload offset.
    pub opt_obj_tag_off: i32,
    pub opt_obj_tag_some: u8,
    pub opt_obj_val_off: i32,

    pub env_size: i32,
    pub env_parent: i32,
    pub env_slots: i32,
    pub env_inline: i32,
    pub env_inline_one: i32,
    /// For `Option<EnvId>`: byte offset of discriminant, tag for `Some`, and payload offset.
    pub opt_env_tag_off: i32,
    pub opt_env_tag_some: u8,
    pub opt_env_val_off: i32,

    pub dict_entries: i32,
    pub dict_token: i32,
    pub dict_entry_size: i32,
    pub dict_entry_tag_off: i32,
    pub dict_entry_tag_some: u8,
    pub dict_entry_prop_off: i32,

    pub pmap_shape: i32,
    pub pmap_vals_ptr: i32,
    pub pmap_vals_len: i32,
    pub pmap_dict: i32,
    /// `Rc::as_ptr(&s) as usize - raw_rc_ptr` (typically 16 on 64-bit).
    pub rc_data_off: i32,
    /// Offset of `StrInner.len` from the raw `RcBox<StrInner>` pointer stored at `Value + 8`.
    pub str_rc_len_off: i32,

    pub vec_ptr: i32,
    pub vec_len: i32,
    pub vec_cap: i32,

    pub prop_size: i32,
    pub prop_slot: i32,
    pub prop_flags: i32,
    pub slot_tag_off: i32,
    pub slot_tag_data: u8,
    pub slot_tag_accessor: u8,
    pub slot_data_val_off: i32,
    pub slot_acc_get_off: i32,

    pub ic_size: i32,
    pub ic_shape: i32,
    pub ic_holder: i32,
    pub ic_holder_shape: i32,
    pub ic_slot: i32,

    pub kind_tag_off: i32,
    pub kind_tag_ordinary: u8,
    pub kind_tag_array: u8,
    pub kind_tag_typed_array: u8,
    pub kind_tag_array_buffer: u8,
    pub kind_tag_proxy: u8,
    pub kind_tag_map: u8,
    pub kind_tag_closure: u8,
    /// Byte offset from `&obj.kind` to `ArrayData` inside `Kind::Array(ArrayData)`.
    pub kind_array_off: i32,
    /// Byte offset from `&obj.kind` to `Box<TypedArrayData>` pointer inside `Kind::TypedArray`.
    pub kind_ta_box_off: i32,
    /// Byte offset from `&obj.kind` to `Box<BufferData>` pointer inside `Kind::ArrayBuffer`.
    pub kind_ab_box_off: i32,
    /// Byte offset from `&obj.kind` to `Box<MapData>` pointer inside `Kind::Map`.
    pub kind_map_box_off: i32,

    pub arr_elems: i32,
    pub arr_len: i32,
    pub arr_len_writable: i32,
    pub arr_sparse: i32,

    pub ta_kind: i32,
    pub ta_buffer: i32,
    pub ta_offset: i32,
    pub ta_len: i32,
    pub ta_tracking: i32,
    pub ta_kind_f64: u8,
    pub ta_kind_i32: u8,
    pub ta_kind_u8: u8,
    pub ta_kind_u8c: u8,

    pub buf_bytes: i32,
    pub buf_detached: i32,
    pub buf_max_tag: i32,
    pub buf_max_none_tag: u8,
}

fn probe_vec_layout() -> (i32, i32, i32) {
    let mut v: Vec<u64> = Vec::with_capacity(7);
    v.push(11);
    v.push(22);
    let ptr = v.as_ptr() as usize;
    let len = v.len();
    let cap = v.capacity();
    let words: [usize; 3] = unsafe { std::ptr::read(&v as *const Vec<u64> as *const [usize; 3]) };
    let ptr_idx = words.iter().position(|&w| w == ptr).expect("Vec ptr offset");
    let len_idx = words.iter().position(|&w| w == len).expect("Vec len offset");
    let cap_idx = words.iter().position(|&w| w == cap).expect("Vec cap offset");
    assert_ne!(ptr_idx, len_idx);
    assert_ne!(ptr_idx, cap_idx);
    assert_ne!(len_idx, cap_idx);
    ((ptr_idx * 8) as i32, (len_idx * 8) as i32, (cap_idx * 8) as i32)
}

fn probe_rc_data_off() -> i32 {
    let s = Shape::of(&[]);
    let data_ptr = Rc::as_ptr(&s) as usize;
    let raw_word: usize = unsafe { std::ptr::read(&s as *const Rc<Shape> as *const usize) };
    let diff = data_ptr.checked_sub(raw_word).expect("Rc data offset");
    assert!(diff <= 32);
    diff as i32
}

pub fn heap_layout() -> &'static HeapLayout {
    static LAYOUT: OnceLock<HeapLayout> = OnceLock::new();
    LAYOUT.get_or_init(|| {
        let (vec_ptr, vec_len, vec_cap) = probe_vec_layout();
        let rc_data_off = probe_rc_data_off();

        // Verify `Value::String(JsStr)` stores raw `RcBox<StrInner>` ptr at offset 8 (`VAL_OFF_NUM`),
        // `strong_count` sits at `RcBox + 0`, and `StrInner.len` sits at `RcBox + str_rc_len_off`.
        let str_rc_len_off = {
            let v = Value::String(crate::value::JsStr::from_slice(&[0x41, 0x42, 0x43, 0x44, 0x45]));
            let words: [usize; 2] = unsafe { std::ptr::read(&v as *const Value as *const [usize; 2]) };
            assert_eq!(words[0] as u8, TAG_STRING);
            let raw_rc = words[1];
            assert_ne!(raw_rc, 0);
            let c1 = unsafe { *(raw_rc as *const usize) };
            let v2 = v.clone();
            let c2 = unsafe { *(raw_rc as *const usize) };
            drop(v2);
            let c3 = unsafe { *(raw_rc as *const usize) };
            assert!(c1 == 1 && c2 == 2 && c3 == 1, "RcBox strong_count probe failed: {c1}/{c2}/{c3}");
            let len_off = rc_data_off + offset_of!(crate::value::StrInner, len) as i32;
            let probed_len = unsafe { *((raw_rc as *const u8).add(len_off as usize) as *const usize) };
            assert_eq!(probed_len, 5, "StrInner.len probe failed");
            len_off
        };

        // `Slot` is `#[repr(u8)]`: tag is guaranteed at byte 0.
        let s_data = Slot::Data(Value::Number(12345.5));
        let val_off = match &s_data {
            Slot::Data(v) => (v as *const Value as usize) - (&s_data as *const Slot as usize),
            _ => unreachable!(),
        };
        let slot_tag_off = 0usize;
        let slot_tag_data = unsafe { *(&s_data as *const Slot as *const u8) };
        let s_acc = Slot::Accessor { get: Some(crate::value::ObjId(0x1122_3344)), set: None };
        let slot_tag_accessor = unsafe { *(&s_acc as *const Slot as *const u8) };
        let slot_acc_get_off = match &s_acc {
            Slot::Accessor { get, .. } => (get as *const Option<crate::value::ObjId> as usize) - (&s_acc as *const Slot as usize),
            _ => unreachable!(),
        };

        // `Kind` is `#[repr(u8)]`: tag is guaranteed at byte 0.
        let k_ord = Kind::Ordinary;
        let k_arr = Kind::Array(ArrayData { elems: Vec::new(), len: 0x5566_7788, len_writable: true, sparse: 0 });
        let k_ta = Kind::TypedArray(Box::new(TypedArrayData {
            kind: TaKind::F64,
            buffer: crate::value::ObjId(1),
            offset: 0,
            len: 0,
            tracking: false,
        }));
        let k_ab = Kind::ArrayBuffer(Box::new(BufferData::new(Vec::new(), None, false)));
        let k_proxy = Kind::Proxy(Box::new(crate::heap::ProxyData {
            target: None,
            handler: None,
            callable: false,
            constructor: false,
        }));
        let k_map = Kind::Map(Box::new(crate::heap::MapData::default()));
        let kind_array_off = match &k_arr {
            Kind::Array(ad) => (ad as *const ArrayData as usize) - (&k_arr as *const Kind as usize),
            _ => unreachable!(),
        };
        let kind_ta_box_off = match &k_ta {
            Kind::TypedArray(b) => (b as *const Box<TypedArrayData> as usize) - (&k_ta as *const Kind as usize),
            _ => unreachable!(),
        };
        let kind_ab_box_off = match &k_ab {
            Kind::ArrayBuffer(b) => (b as *const Box<BufferData> as usize) - (&k_ab as *const Kind as usize),
            _ => unreachable!(),
        };
        let kind_map_box_off = match &k_map {
            Kind::Map(b) => (b as *const Box<crate::heap::MapData> as usize) - (&k_map as *const Kind as usize),
            _ => unreachable!(),
        };
        let byte_at = |k: &Kind, i: usize| unsafe { *((k as *const Kind as *const u8).add(i)) };
        let kind_tag_off = 0usize;

        // Probe Closure tag using a dummy closure if needed? We only need Ordinary/Array/TypedArray/ArrayBuffer/Proxy!
        let ta_kind_f64 = TaKind::F64 as u8;
        let ta_kind_i32 = TaKind::I32 as u8;
        let ta_kind_u8 = TaKind::U8 as u8;
        let ta_kind_u8c = TaKind::U8C as u8;

        // Probe `Option<usize>` layout for `BufferData.max`.
        let opt_u_some: Option<usize> = Some(0x1234_5678);
        let opt_u_none: Option<usize> = None;
        let bus = unsafe { std::slice::from_raw_parts(&opt_u_some as *const _ as *const u8, std::mem::size_of::<Option<usize>>()) };
        let bun = unsafe { std::slice::from_raw_parts(&opt_u_none as *const _ as *const u8, std::mem::size_of::<Option<usize>>()) };
        let opt_u_val_off = match &opt_u_some {
            Some(v) => (v as *const usize as usize) - (&opt_u_some as *const _ as usize),
            None => unreachable!(),
        };
        let mut opt_u_tag_off = None;
        for i in 0..bus.len() {
            if (i < opt_u_val_off || i >= opt_u_val_off + std::mem::size_of::<usize>()) && bus[i] != bun[i] {
                opt_u_tag_off = Some(i);
                break;
            }
        }
        let opt_u_tag_off = opt_u_tag_off.expect("failed to probe Option<usize> tag");
        let opt_u_none_tag = bun[opt_u_tag_off];

        // Probe `Option<ObjId>` layout.
        let opt_some = Some(crate::value::ObjId(0x1234_5678));
        let opt_none: Option<crate::value::ObjId> = None;
        let bs = unsafe { std::slice::from_raw_parts(&opt_some as *const _ as *const u8, std::mem::size_of::<Option<crate::value::ObjId>>()) };
        let bn = unsafe { std::slice::from_raw_parts(&opt_none as *const _ as *const u8, std::mem::size_of::<Option<crate::value::ObjId>>()) };
        let opt_obj_val_off = match &opt_some {
            Some(id) => (id as *const crate::value::ObjId as usize) - (&opt_some as *const _ as usize),
            None => unreachable!(),
        };
        let mut opt_obj_tag_off = None;
        for i in 0..bs.len() {
            if (i < opt_obj_val_off || i >= opt_obj_val_off + 4) && bs[i] != bn[i] {
                opt_obj_tag_off = Some(i);
                break;
            }
        }
        let opt_obj_tag_off = opt_obj_tag_off.expect("Option<ObjId> tag offset");
        let opt_obj_tag_some = bs[opt_obj_tag_off];

        // Probe `Option<EnvId>` layout for `Env::parent`.
        let opt_env_some = Some(EnvId(0x1234_5678));
        let opt_env_none: Option<EnvId> = None;
        let es = unsafe { std::slice::from_raw_parts(&opt_env_some as *const _ as *const u8, std::mem::size_of::<Option<EnvId>>()) };
        let en = unsafe { std::slice::from_raw_parts(&opt_env_none as *const _ as *const u8, std::mem::size_of::<Option<EnvId>>()) };
        let opt_env_val_off = match &opt_env_some {
            Some(id) => (id as *const EnvId as usize) - (&opt_env_some as *const _ as usize),
            None => unreachable!(),
        };
        let mut opt_env_tag_off = None;
        for i in 0..es.len() {
            if (i < opt_env_val_off || i >= opt_env_val_off + 4) && es[i] != en[i] {
                opt_env_tag_off = Some(i);
                break;
            }
        }
        let opt_env_tag_off = opt_env_tag_off.expect("Option<EnvId> tag offset");
        let opt_env_tag_some = es[opt_env_tag_off];

        // Probe `Option<(PropKey, Prop)>` layout for dictionary-mode `GetGlobal`.
        let de_some: Option<(crate::value::PropKey, Prop)> = Some((
            crate::value::PropKey::Atom(crate::value::Atom(1)),
            Prop::data(Value::Number(1.0), crate::heap::WEC),
        ));
        let de_none: Option<(crate::value::PropKey, Prop)> = None;
        let dict_entry_size = std::mem::size_of::<Option<(crate::value::PropKey, Prop)>>();
        let dict_entry_prop_off = match &de_some {
            Some((_, p)) => (p as *const Prop as usize) - (&de_some as *const _ as usize),
            None => unreachable!(),
        };
        let ds_bytes = unsafe { std::slice::from_raw_parts(&de_some as *const _ as *const u8, dict_entry_size) };
        let dn_bytes = unsafe { std::slice::from_raw_parts(&de_none as *const _ as *const u8, dict_entry_size) };
        let mut dict_entry_tag_off = None;
        for i in 0..dict_entry_size {
            if (i < dict_entry_prop_off || i >= dict_entry_prop_off + std::mem::size_of::<Prop>()) && ds_bytes[i] != dn_bytes[i] {
                // Make sure this byte is not inside PropKey (check against a second Some with different key).
                let de_some2: Option<(crate::value::PropKey, Prop)> = Some((
                    crate::value::PropKey::Index(0xDEAD_BEEF),
                    Prop::data(Value::Undefined, 0),
                ));
                let ds2_bytes = unsafe { std::slice::from_raw_parts(&de_some2 as *const _ as *const u8, dict_entry_size) };
                if ds_bytes[i] == ds2_bytes[i] {
                    dict_entry_tag_off = Some(i);
                    break;
                }
            }
        }
        let dict_entry_tag_off = dict_entry_tag_off.expect("Dict entry tag offset");
        let dict_entry_tag_some = ds_bytes[dict_entry_tag_off];

        HeapLayout {
            obj_size: std::mem::size_of::<Object>() as i32,
            obj_proto: offset_of!(Object, proto) as i32,
            obj_props: offset_of!(Object, props) as i32,
            obj_kind: offset_of!(Object, kind) as i32,
            obj_host: offset_of!(Object, host) as i32,
            obj_has_host_hooks: offset_of!(Object, has_host_hooks) as i32,
            obj_extensible: offset_of!(Object, extensible) as i32,
            opt_obj_tag_off: opt_obj_tag_off as i32,
            opt_obj_tag_some,
            opt_obj_val_off: opt_obj_val_off as i32,

            env_size: std::mem::size_of::<Env>() as i32,
            env_parent: offset_of!(Env, parent) as i32,
            env_slots: offset_of!(Env, slots) as i32,
            env_inline: offset_of!(Env, inline) as i32,
            env_inline_one: offset_of!(Env, inline_one) as i32,
            opt_env_tag_off: opt_env_tag_off as i32,
            opt_env_tag_some,
            opt_env_val_off: opt_env_val_off as i32,

            dict_entries: offset_of!(Dict, entries) as i32,
            dict_token: offset_of!(Dict, token) as i32,
            dict_entry_size: dict_entry_size as i32,
            dict_entry_tag_off: dict_entry_tag_off as i32,
            dict_entry_tag_some,
            dict_entry_prop_off: dict_entry_prop_off as i32,

            pmap_shape: offset_of!(PropMap, shape) as i32,
            pmap_vals_ptr: (offset_of!(PropMap, vals) + offset_of!(PropVec, ptr)) as i32,
            pmap_vals_len: (offset_of!(PropMap, vals) + offset_of!(PropVec, len)) as i32,
            pmap_dict: offset_of!(PropMap, dict) as i32,
            rc_data_off,
            str_rc_len_off,

            vec_ptr,
            vec_len,
            vec_cap,

            prop_size: std::mem::size_of::<Prop>() as i32,
            prop_slot: offset_of!(Prop, slot) as i32,
            prop_flags: offset_of!(Prop, flags) as i32,
            slot_tag_off: slot_tag_off as i32,
            slot_tag_data,
            slot_tag_accessor,
            slot_data_val_off: val_off as i32,
            slot_acc_get_off: slot_acc_get_off as i32,

            ic_size: std::mem::size_of::<PropIc>() as i32,
            ic_shape: offset_of!(PropIc, shape) as i32,
            ic_holder: offset_of!(PropIc, holder) as i32,
            ic_holder_shape: offset_of!(PropIc, holder_shape) as i32,
            ic_slot: offset_of!(PropIc, slot) as i32,

            kind_tag_off: kind_tag_off as i32,
            kind_tag_ordinary: byte_at(&k_ord, kind_tag_off),
            kind_tag_array: byte_at(&k_arr, kind_tag_off),
            kind_tag_typed_array: byte_at(&k_ta, kind_tag_off),
            kind_tag_array_buffer: byte_at(&k_ab, kind_tag_off),
            kind_tag_proxy: byte_at(&k_proxy, kind_tag_off),
            kind_tag_map: byte_at(&k_map, kind_tag_off),
            kind_tag_closure: 0,
            kind_array_off: kind_array_off as i32,
            kind_ta_box_off: kind_ta_box_off as i32,
            kind_ab_box_off: kind_ab_box_off as i32,
            kind_map_box_off: kind_map_box_off as i32,

            arr_elems: offset_of!(ArrayData, elems) as i32,
            arr_len: offset_of!(ArrayData, len) as i32,
            arr_len_writable: offset_of!(ArrayData, len_writable) as i32,
            arr_sparse: offset_of!(ArrayData, sparse) as i32,

            ta_kind: offset_of!(TypedArrayData, kind) as i32,
            ta_buffer: offset_of!(TypedArrayData, buffer) as i32,
            ta_offset: offset_of!(TypedArrayData, offset) as i32,
            ta_len: offset_of!(TypedArrayData, len) as i32,
            ta_tracking: offset_of!(TypedArrayData, tracking) as i32,
            ta_kind_f64,
            ta_kind_i32,
            ta_kind_u8,
            ta_kind_u8c,

            buf_bytes: offset_of!(BufferData, bytes) as i32,
            buf_detached: offset_of!(BufferData, detached) as i32,
            buf_max_tag: offset_of!(BufferData, max) as i32 + opt_u_tag_off as i32,
            buf_max_none_tag: opt_u_none_tag,
        }
    })
}

/// Native entry signature of every JIT-compiled function and OSR entry point.
pub type JitEntryFn = unsafe extern "C" fn(*mut JitCtx);

impl JitCtx {
    /// Initializes a `JitCtx` from the top frame of `rt`.
    #[inline]
    pub fn from_runtime(rt: &mut Runtime, tbase: usize) -> JitCtx {
        let f = rt.frames.last().expect("JitCtx requires an active frame");
        let stack_base = f.stack_base as usize;
        let reg_base = f.reg_base as usize;
        let consts_ptr = f.code.consts.as_ptr();
        let ics_ptr = f.code.ics.as_ptr();
        let this_ptr: *const Value = &f.this;
        let cur_env = f.env.0;
        let global_obj = rt.global.0;
        let global_lex_gen = rt.global_lex_gen;
        let rt_html_dda = rt.html_dda.map_or(u32::MAX, |o| o.0);
        let has_steps = u32::from(rt.steps_left.is_some() || rt.heap.threshold == 0);
        let rt_ptr: *mut Runtime = rt;
        // SAFETY: `rt_ptr` is valid; we derive raw pointers from its heap vectors.
        let (regs_ptr, val_ptr, val_len, val_cap, objs_ptr, objs_len, envs_ptr, envs_len) = unsafe {
            let h = &mut (*rt_ptr).heap;
            let rp = if reg_base < h.reg_stack.len() {
                h.reg_stack.as_mut_ptr().add(reg_base)
            } else {
                h.reg_stack.as_mut_ptr()
            };
            (
                rp,
                h.val_stack.as_mut_ptr(),
                h.val_stack.len(),
                h.val_stack.capacity(),
                h.objects.as_mut_ptr(),
                h.objects.len(),
                h.envs.as_mut_ptr(),
                h.envs.len(),
            )
        };
        let tick = if has_steps != 0 { 1 } else { 256 };
        JitCtx {
            rt: rt_ptr,
            regs_ptr,
            val_ptr,
            val_len,
            val_cap,
            stack_base,
            reg_base,
            consts_ptr,
            tbase,
            tick,
            exit_kind: EXIT_RETURN,
            exit_pc: 0,
            has_steps,
            _pad: 0,
            objs_ptr,
            objs_len,
            ics_ptr,
            this_ptr,
            envs_ptr,
            envs_len,
            cur_env,
            global_obj,
            global_lex_gen,
            html_dda: rt_html_dda,
            global_set_ic_ptr: global_set_ic_table_ptr(),
            thrown: None,
        }
    }

    /// Commits `self.val_len` back to `rt.heap.val_stack` before running Rust code.
    ///
    /// # Safety
    /// Every element in `0..self.val_len` must be a valid initialized `Value`.
    #[inline(always)]
    pub unsafe fn sync_to_rt(&mut self) -> &mut Runtime {
        // SAFETY: `self.rt` is uniquely borrowed for the duration of the JIT call.
        let rt = unsafe { &mut *self.rt };
        unsafe {
            rt.heap.val_stack.set_len(self.val_len);
        }
        rt
    }

    /// Refreshes cached heap pointers/lengths from `rt` after Rust code may have
    /// reallocated vectors or run GC.
    #[inline(always)]
    pub unsafe fn refresh_from_rt(&mut self) {
        let rt = unsafe { &mut *self.rt };
        let h = &mut rt.heap;
        self.regs_ptr = if self.reg_base < h.reg_stack.len() {
            unsafe { h.reg_stack.as_mut_ptr().add(self.reg_base) }
        } else {
            h.reg_stack.as_mut_ptr()
        };
        self.val_ptr = h.val_stack.as_mut_ptr();
        self.val_len = h.val_stack.len();
        self.val_cap = h.val_stack.capacity();
        self.objs_ptr = h.objects.as_mut_ptr();
        self.objs_len = h.objects.len();
        self.envs_ptr = h.envs.as_mut_ptr();
        self.envs_len = h.envs.len();
        if let Some(f) = rt.frames.last() {
            self.this_ptr = &f.this;
            self.cur_env = f.env.0;
        }
        self.global_obj = rt.global.0;
        self.global_lex_gen = rt.global_lex_gen;
        self.html_dda = rt.html_dda.map_or(u32::MAX, |o| o.0);
        self.has_steps = u32::from(rt.steps_left.is_some() || rt.heap.threshold == 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::ObjId;

    fn raw_bytes<T>(v: &T) -> [u8; 16] {
        assert_eq!(std::mem::size_of::<T>(), 16);
        let mut out = [0u8; 16];
        unsafe {
            std::ptr::copy_nonoverlapping(v as *const T as *const u8, out.as_mut_ptr(), 16);
        }
        out
    }

    #[test]
    fn value_and_option_layout_matches_jit_constants() {
        let b_undef = raw_bytes(&Value::Undefined);
        assert_eq!(b_undef[VAL_OFF_TAG as usize], TAG_UNDEFINED);

        let b_null = raw_bytes(&Value::Null);
        assert_eq!(b_null[VAL_OFF_TAG as usize], TAG_NULL);

        let b_true = raw_bytes(&Value::Bool(true));
        assert_eq!(b_true[VAL_OFF_TAG as usize], TAG_BOOL);
        assert_eq!(b_true[VAL_OFF_BOOL as usize], 1);

        let b_false = raw_bytes(&Value::Bool(false));
        assert_eq!(b_false[VAL_OFF_TAG as usize], TAG_BOOL);
        assert_eq!(b_false[VAL_OFF_BOOL as usize], 0);

        let num = 123.75f64;
        let b_num = raw_bytes(&Value::Number(num));
        assert_eq!(b_num[VAL_OFF_TAG as usize], TAG_NUMBER);
        let got_bits = u64::from_le_bytes(b_num[VAL_OFF_NUM as usize..VAL_OFF_NUM as usize + 8].try_into().unwrap());
        assert_eq!(got_bits, num.to_bits());

        let b_str = raw_bytes(&Value::str("hi"));
        assert_eq!(b_str[VAL_OFF_TAG as usize], TAG_STRING);

        let b_sym = raw_bytes(&Value::Symbol(crate::value::Symbol(0x11223344)));
        assert_eq!(b_sym[VAL_OFF_TAG as usize], TAG_SYMBOL);
        assert_eq!(u32::from_le_bytes(b_sym[VAL_OFF_OBJ as usize..VAL_OFF_OBJ as usize + 4].try_into().unwrap()), 0x11223344);

        let b_obj = raw_bytes(&Value::Object(ObjId(0xCAFE_BABE)));
        assert_eq!(b_obj[VAL_OFF_TAG as usize], TAG_OBJECT);
        assert_eq!(u32::from_le_bytes(b_obj[VAL_OFF_OBJ as usize..VAL_OFF_OBJ as usize + 4].try_into().unwrap()), 0xCAFE_BABE);

        let b_big = raw_bytes(&Value::BigInt(std::rc::Rc::new(crate::bigint::BigInt { neg: false, mag: vec![7] })));
        assert_eq!(b_big[VAL_OFF_TAG as usize], TAG_BIGINT);

        let opt_none: Option<Value> = None;
        let b_none = raw_bytes(&opt_none);
        assert_eq!(b_none[VAL_OFF_TAG as usize], TAG_NONE);

        let opt_num: Option<Value> = Some(Value::Number(-42.5));
        let b_opt_num = raw_bytes(&opt_num);
        assert_eq!(b_opt_num[VAL_OFF_TAG as usize], TAG_NUMBER);
        let got_opt_bits = u64::from_le_bytes(b_opt_num[VAL_OFF_NUM as usize..VAL_OFF_NUM as usize + 8].try_into().unwrap());
        assert_eq!(got_opt_bits, (-42.5f64).to_bits());
    }

    #[test]
    fn heap_layout_offsets_match_live_objects() {
        let l = heap_layout();
        // 1. Shaped ordinary object property access
        let k0 = crate::value::PropKey::Atom(crate::value::Atom(100));
        let k1 = crate::value::PropKey::Atom(crate::value::Atom(101));
        let mut obj = Object::new(None, Kind::Ordinary);
        obj.props.insert(k0, Prop::data(Value::Number(11.5), crate::heap::WEC));
        obj.props.insert(k1, Prop::data(Value::Number(22.25), crate::heap::WEC));
        let expected_tok = obj.props.shaped_token();
        assert_ne!(expected_tok, 0);

        unsafe {
            let base = &obj as *const Object as *const u8;
            // host is None (null pointer) and has_host_hooks is false
            let host_word = *(base.add(l.obj_host as usize) as *const usize);
            assert_eq!(host_word, 0);
            let has_hooks = *base.add(l.obj_has_host_hooks as usize);
            assert_eq!(has_hooks, 0);
            // kind tag is Ordinary
            let ktag = *base.add((l.obj_kind + l.kind_tag_off) as usize);
            assert_eq!(ktag, l.kind_tag_ordinary);
            // props.dict is None (null)
            let pmap = base.add(l.obj_props as usize);
            let dict_word = *(pmap.add(l.pmap_dict as usize) as *const usize);
            assert_eq!(dict_word, 0);
            // props.shape + rc_data_off == shaped_token()
            let shape_word = *(pmap.add(l.pmap_shape as usize) as *const usize);
            assert_eq!(shape_word + l.rc_data_off as usize, expected_tok);
            // props.vals ptr & len
            let vals_ptr = *(pmap.add(l.pmap_vals_ptr as usize) as *const *const u8);
            let vals_len = *(pmap.add(l.pmap_vals_len as usize) as *const usize);
            assert_eq!(vals_len, 2);
            // Read slot 1 (22.25)
            let prop1 = vals_ptr.add(l.prop_size as usize);
            assert_eq!(*prop1.add(l.prop_flags as usize), crate::heap::WEC);
            let slot1 = prop1.add(l.prop_slot as usize);
            assert_eq!(*slot1.add(l.slot_tag_off as usize), l.slot_tag_data);
            let val1 = &*(slot1.add(l.slot_data_val_off as usize) as *const Value);
            assert_eq!(val1.as_number(), Some(22.25));
        }

        // 2. Dense Array object
        let arr_obj = Object::new(
            None,
            Kind::Array(ArrayData {
                elems: vec![Some(Value::Number(3.5)), None, Some(Value::Number(7.5))],
                len: 3,
                len_writable: true,
                sparse: 0,
            }),
        );
        unsafe {
            let base = &arr_obj as *const Object as *const u8;
            assert_eq!(*base.add((l.obj_kind + l.kind_tag_off) as usize), l.kind_tag_array);
            let ad = base.add((l.obj_kind + l.kind_array_off) as usize);
            assert_eq!(*(ad.add(l.arr_len as usize) as *const u32), 3);
            let elems_ptr = *(ad.add((l.arr_elems + l.vec_ptr) as usize) as *const *const Option<Value>);
            let elems_len = *(ad.add((l.arr_elems + l.vec_len) as usize) as *const usize);
            assert_eq!(elems_len, 3);
            assert_eq!((*elems_ptr.add(0)).as_ref().and_then(Value::as_number), Some(3.5));
            assert!((*elems_ptr.add(1)).is_none());
            assert_eq!((*elems_ptr.add(2)).as_ref().and_then(Value::as_number), Some(7.5));
        }

        // 3. Float64Array + ArrayBuffer
        let mut bytes = vec![0u8; 16];
        bytes[8..16].copy_from_slice(&99.75f64.to_le_bytes());
        let ab_obj = Object::new(
            None,
            Kind::ArrayBuffer(Box::new(BufferData::new(bytes, None, false))),
        );
        let ta_obj = Object::new(
            None,
            Kind::TypedArray(Box::new(TypedArrayData {
                kind: TaKind::F64,
                buffer: ObjId(7),
                offset: 0,
                len: 2,
                tracking: false,
            })),
        );
        unsafe {
            let tbase = &ta_obj as *const Object as *const u8;
            assert_eq!(*tbase.add((l.obj_kind + l.kind_tag_off) as usize), l.kind_tag_typed_array);
            let ta_ptr = *(tbase.add((l.obj_kind + l.kind_ta_box_off) as usize) as *const *const u8);
            assert_eq!(*ta_ptr.add(l.ta_kind as usize), l.ta_kind_f64);
            assert_eq!(*(ta_ptr.add(l.ta_buffer as usize) as *const u32), 7);
            assert_eq!(*(ta_ptr.add(l.ta_len as usize) as *const usize), 2);
            assert_eq!(*ta_ptr.add(l.ta_tracking as usize), 0);

            let abase = &ab_obj as *const Object as *const u8;
            assert_eq!(*abase.add((l.obj_kind + l.kind_tag_off) as usize), l.kind_tag_array_buffer);
            let ab_ptr = *(abase.add((l.obj_kind + l.kind_ab_box_off) as usize) as *const *const u8);
            assert_eq!(*ab_ptr.add(l.buf_detached as usize), 0);
            let bptr = *(ab_ptr.add((l.buf_bytes + l.vec_ptr) as usize) as *const *const u8);
            let blen = *(ab_ptr.add((l.buf_bytes + l.vec_len) as usize) as *const usize);
            assert_eq!(blen, 16);
            let f = f64::from_le_bytes(*(bptr.add(8) as *const [u8; 8]));
            assert_eq!(f, 99.75);
        }

        // 4. Env parent + inline/vec slots
        let env_some = Env {
            parent: Some(EnvId(42)),
            inline: Some(Value::Number(13.5)),
            slots: Vec::new(),
            with_obj: None,
            eval_vars: None,
            inline_one: true,
            marked: false,
            free: false,
        };
        let env_none = Env {
            parent: None,
            inline: None,
            slots: vec![Some(Value::Number(1.0)), Some(Value::Number(2.0))],
            with_obj: None,
            eval_vars: None,
            inline_one: false,
            marked: false,
            free: false,
        };
        unsafe {
            let ebase = &env_some as *const Env as *const u8;
            assert_eq!(*ebase.add((l.env_parent + l.opt_env_tag_off) as usize), l.opt_env_tag_some);
            assert_eq!(*(ebase.add((l.env_parent + l.opt_env_val_off) as usize) as *const u32), 42);
            assert_eq!(*ebase.add(l.env_inline_one as usize), 1);
            let iv = &*(ebase.add(l.env_inline as usize) as *const Option<Value>);
            assert_eq!(iv.as_ref().and_then(Value::as_number), Some(13.5));

            let ebase2 = &env_none as *const Env as *const u8;
            assert_ne!(*ebase2.add((l.env_parent + l.opt_env_tag_off) as usize), l.opt_env_tag_some);
            assert_eq!(*ebase2.add(l.env_inline_one as usize), 0);
            let sptr = *(ebase2.add((l.env_slots + l.vec_ptr) as usize) as *const *const Option<Value>);
            let slen = *(ebase2.add((l.env_slots + l.vec_len) as usize) as *const usize);
            assert_eq!(slen, 2);
            assert_eq!((*sptr.add(1)).as_ref().and_then(Value::as_number), Some(2.0));
        }

        // 5. GlobalSetIc layout
        let gsic = GlobalSetIc {
            shape: 0x1122_3344_5566_7789,
            atom: 99,
            lex_gen: 7,
            slot: 12,
            _pad0: 0,
            _pad1: 0,
        };
        unsafe {
            let gbase = &gsic as *const GlobalSetIc as *const u8;
            assert_eq!(*(gbase.add(GSIC_OFF_SHAPE as usize) as *const usize), 0x1122_3344_5566_7789);
            assert_eq!(*(gbase.add(GSIC_OFF_ATOM as usize) as *const u32), 99);
            assert_eq!(*(gbase.add(GSIC_OFF_LEX_GEN as usize) as *const u32), 7);
            assert_eq!(*(gbase.add(GSIC_OFF_SLOT as usize) as *const u32), 12);
        }
    }
}
