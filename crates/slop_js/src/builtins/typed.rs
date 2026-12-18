//! ArrayBuffer, SharedArrayBuffer, typed arrays and DataView (ECMA-262
//! §23.2, §25.1, §25.2, §25.3). Resizable buffers with length-tracking
//! views, detaching through `transfer` (or the host), and growable shared
//! buffers whose block (`slop_shmem`) other agents' threads hold too. The
//! prototype methods are in typed_proto.rs; `Atomics` is in atomics.rs.

use crate::bigint::BigInt;
use super::R;
use crate::heap::*;
use crate::interner::{atoms, sym};
use crate::interp::Runtime;
use crate::numconv;
use crate::ops::arg;
use crate::value::{ObjId, PropKey, Value};

#[path = "typed_proto.rs"]
mod proto;

const KINDS: [(TaKind, &str, usize); 12] = [
    (TaKind::I8, "Int8Array", 1),
    (TaKind::U8, "Uint8Array", 1),
    (TaKind::U8C, "Uint8ClampedArray", 1),
    (TaKind::I16, "Int16Array", 2),
    (TaKind::U16, "Uint16Array", 2),
    (TaKind::I32, "Int32Array", 4),
    (TaKind::U32, "Uint32Array", 4),
    (TaKind::F32, "Float32Array", 4),
    (TaKind::F64, "Float64Array", 8),
    (TaKind::I64, "BigInt64Array", 8),
    (TaKind::U64, "BigUint64Array", 8),
    (TaKind::F16, "Float16Array", 2),
];

fn kind_index(k: TaKind) -> usize {
    KINDS.iter().position(|x| x.0 == k).unwrap_or(0)
}
#[inline(always)]
pub(crate) fn elem_size(k: TaKind) -> usize {
    match k {
        TaKind::I8 | TaKind::U8 | TaKind::U8C => 1,
        TaKind::I16 | TaKind::U16 | TaKind::F16 => 2,
        TaKind::I32 | TaKind::U32 | TaKind::F32 => 4,
        TaKind::F64 | TaKind::I64 | TaKind::U64 => 8,
    }
}
pub(crate) fn is_big(k: TaKind) -> bool {
    matches!(k, TaKind::I64 | TaKind::U64)
}

pub(crate) fn init(rt: &mut Runtime) {
    let op = rt.intr.object_proto;
    // ArrayBuffer
    let abp = rt.heap.alloc(Object::new(Some(op), Kind::Ordinary));
    rt.intr.arraybuffer_proto = abp;
    let abc = rt.make_ctor("ArrayBuffer", 1, arraybuffer_ctor, abp);
    rt.def_global("ArrayBuffer", Value::Object(abc));
    rt.def_fn(abc, "isView", 1, is_view);
    rt.def_getter(abp, "byteLength", ab_byte_length);
    rt.def_getter(abp, "maxByteLength", ab_max_byte_length);
    rt.def_getter(abp, "resizable", ab_resizable);
    rt.def_getter(abp, "detached", ab_detached);
    rt.def_fn(abp, "resize", 1, ab_resize);
    let slice = rt.def_fn(abp, "slice", 2, ab_slice);
    // slice's default species constructor: %ArrayBuffer%.
    if let Kind::Native(n) = &mut rt.heap.get_mut(slice).kind {
        n.slots.push(Value::Object(abc));
    }
    rt.def_fn(abp, "transfer", 0, ab_transfer);
    rt.def_fn(abp, "transferToFixedLength", 0, ab_transfer_fixed);
    rt.def_tag(abp, "ArrayBuffer");
    rt.def_getter_sym(abc, sym::SPECIES, "[Symbol.species]", super::promise::species);

    // SharedArrayBuffer (§25.2). The host removes the global where the
    // agent cluster is not cross-origin isolated (HTML 8.1.3.1).
    let sabp = rt.heap.alloc(Object::new(Some(op), Kind::Ordinary));
    rt.intr.sab_proto = sabp;
    let sabc = rt.make_ctor("SharedArrayBuffer", 1, sab_ctor, sabp);
    rt.def_global("SharedArrayBuffer", Value::Object(sabc));
    rt.def_getter(sabp, "byteLength", sab_byte_length);
    rt.def_fn(sabp, "grow", 1, sab_grow);
    rt.def_getter(sabp, "growable", sab_growable);
    rt.def_getter(sabp, "maxByteLength", sab_max_byte_length);
    let slice = rt.def_fn(sabp, "slice", 2, sab_slice);
    if let Kind::Native(n) = &mut rt.heap.get_mut(slice).kind {
        n.slots.push(Value::Object(sabc));
    }
    rt.def_tag(sabp, "SharedArrayBuffer");
    rt.def_getter_sym(sabc, sym::SPECIES, "[Symbol.species]", super::promise::species);

    // %TypedArray%
    let tap = rt.heap.alloc(Object::new(Some(op), Kind::Ordinary));
    rt.heap.get_mut(tap).props.init_dict(44);
    rt.intr.typed_array_proto = tap;
    let tac = rt.make_ctor("TypedArray", 0, abstract_ctor, tap);
    rt.intr.typed_array_ctor = tac;
    rt.def_getter_sym(tac, sym::SPECIES, "[Symbol.species]", super::promise::species);
    rt.def_getter(tap, "buffer", ta_buffer);
    rt.def_getter(tap, "byteLength", ta_byte_length);
    rt.def_getter(tap, "byteOffset", ta_byte_offset);
    rt.def_getter(tap, "length", ta_length);
    // Kept as an intrinsic: the interpreter answers for this getter itself.
    let length_key = rt.key("length");
    if let Some(Prop { slot: Slot::Accessor { get: Some(g), .. }, .. }) = rt.heap.get(tap).props.get(length_key) {
        rt.intr.typed_length_getter = *g;
    }
    rt.def_getter_sym(tap, sym::TO_STRING_TAG, "[Symbol.toStringTag]", ta_tag);
    proto::init(rt, tap, tac);
    for (i, (_, name, size)) in KINDS.iter().enumerate() {
        let p = rt.heap.alloc(Object::new(Some(tap), Kind::Ordinary));
        let c = rt.make_ctor(name, 3, typed_ctor, p);
        rt.heap.set_proto(c, Some(tac));
        if let Kind::Native(n) = &mut rt.heap.get_mut(c).kind {
            n.slots.push(Value::Number(i as f64));
        }
        rt.def_val(c, "BYTES_PER_ELEMENT", Value::Number(*size as f64), 0);
        rt.def_val(p, "BYTES_PER_ELEMENT", Value::Number(*size as f64), 0);
        rt.intr.typed_protos[i] = p;
        rt.intr.typed_ctors[i] = c;
        rt.def_global(name, Value::Object(c));
    }
    let u8i = kind_index(TaKind::U8);
    super::base64::init(rt, rt.intr.typed_ctors[u8i], rt.intr.typed_protos[u8i]);

    // DataView
    let dvp = rt.heap.alloc(Object::new(Some(op), Kind::Ordinary));
    rt.intr.dataview_proto = dvp;
    let dvc = rt.make_ctor("DataView", 1, dataview_ctor, dvp);
    rt.def_global("DataView", Value::Object(dvc));
    rt.def_getter(dvp, "buffer", dv_buffer);
    rt.def_getter(dvp, "byteLength", dv_byte_length);
    rt.def_getter(dvp, "byteOffset", dv_byte_offset);
    rt.def_tag(dvp, "DataView");
    macro_rules! dv {
        ($($get:expr, $set:expr, $kind:expr;)*) => {
            $({
                fn g(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
                    dv_get(rt, this, args, $kind)
                }
                fn s(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
                    dv_set(rt, this, args, $kind)
                }
                rt.def_fn(dvp, $get, 1, g);
                rt.def_fn(dvp, $set, 2, s);
            })*
        };
    }
    dv! {
        "getInt8", "setInt8", TaKind::I8;
        "getUint8", "setUint8", TaKind::U8;
        "getInt16", "setInt16", TaKind::I16;
        "getUint16", "setUint16", TaKind::U16;
        "getInt32", "setInt32", TaKind::I32;
        "getUint32", "setUint32", TaKind::U32;
        "getFloat16", "setFloat16", TaKind::F16;
        "getFloat32", "setFloat32", TaKind::F32;
        "getFloat64", "setFloat64", TaKind::F64;
        "getBigInt64", "setBigInt64", TaKind::I64;
        "getBigUint64", "setBigUint64", TaKind::U64;
    }
}

fn read(bytes: &[u8], kind: TaKind, little: bool) -> Value {
    let mut b = [0u8; 8];
    let n = elem_size(kind);
    if bytes.len() < n {
        return Value::Undefined;
    }
    b[..n].copy_from_slice(&bytes[..n]);
    if !little {
        b[..n].reverse();
    }
    Value::Number(match kind {
        TaKind::I64 => return super::bigint::big(BigInt::from_i64(i64::from_le_bytes(b))),
        TaKind::U64 => return super::bigint::big(BigInt::from_u64(u64::from_le_bytes(b))),
        TaKind::I8 => b[0] as i8 as f64,
        TaKind::U8 | TaKind::U8C => b[0] as f64,
        TaKind::I16 => i16::from_le_bytes([b[0], b[1]]) as f64,
        TaKind::U16 => u16::from_le_bytes([b[0], b[1]]) as f64,
        TaKind::I32 => i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64,
        TaKind::U32 => u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64,
        TaKind::F16 => numconv::f16_to_f64(u16::from_le_bytes([b[0], b[1]])),
        TaKind::F32 => f32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64,
        TaKind::F64 => f64::from_le_bytes(b),
    })
}

/// Writes an element; `v` is a Number, or a BigInt for the 64-bit kinds.
fn write(bytes: &mut [u8], kind: TaKind, v: &Value, little: bool) {
    let n = elem_size(kind);
    if bytes.len() < n {
        return;
    }
    let mut b = [0u8; 8];
    if is_big(kind) {
        if let Value::BigInt(x) = v {
            b = x.to_u64_wrapping().to_le_bytes();
        }
        if !little {
            b.reverse();
        }
        bytes[..8].copy_from_slice(&b);
        return;
    }
    let v = match v {
        Value::Number(n) => *n,
        _ => f64::NAN,
    };
    match kind {
        TaKind::I64 | TaKind::U64 => {}
        TaKind::I8 | TaKind::U8 => b[0] = numconv::to_int32(v) as u8,
        TaKind::U8C => {
            // Round half to even, clamped.
            let c = if v.is_nan() { 0.0 } else { v.clamp(0.0, 255.0) };
            let f = c.floor();
            let r = if c - f > 0.5 || (c - f == 0.5 && f % 2.0 == 1.0) { f + 1.0 } else { f };
            b[0] = r as u8;
        }
        TaKind::I16 | TaKind::U16 => b[..2].copy_from_slice(&(numconv::to_int32(v) as u16).to_le_bytes()),
        TaKind::I32 | TaKind::U32 => b[..4].copy_from_slice(&(numconv::to_int32(v) as u32).to_le_bytes()),
        TaKind::F16 => b[..2].copy_from_slice(&numconv::f64_to_f16(v).to_le_bytes()),
        TaKind::F32 => b[..4].copy_from_slice(&(v as f32).to_le_bytes()),
        TaKind::F64 => b = v.to_le_bytes(),
    }
    if !little {
        b[..n].reverse();
    }
    bytes[..n].copy_from_slice(&b[..n]);
}

impl Runtime {
    /// The current length (elements; bytes for a DataView) of a view, `None`
    /// when its buffer is detached or it is out of bounds after a resize
    /// (IsTypedArrayOutOfBounds / IsViewOutOfBounds).
    fn view_len(&self, t: &TypedArrayData) -> Option<usize> {
        let b = match &self.heap.get(t.buffer).kind {
            Kind::ArrayBuffer(b) => b,
            _ => return None,
        };
        if b.detached || t.offset > b.len() {
            return None;
        }
        // A DataView is stored with kind U8, so its unit is a byte.
        let sz = elem_size(t.kind);
        if t.tracking {
            Some((b.len() - t.offset) / sz)
        } else if t.offset + t.len * sz > b.len() {
            None
        } else {
            Some(t.len)
        }
    }
    /// (kind, buffer, byte offset, current length); the length is 0 when the
    /// view is detached or out of bounds.
    pub(crate) fn typed_info(&self, o: ObjId) -> Option<(TaKind, ObjId, usize, usize)> {
        match &self.heap.get(o).kind {
            Kind::TypedArray(t) | Kind::DataView(t) => Some((t.kind, t.buffer, t.offset, self.view_len(t).unwrap_or(0))),
            _ => None,
        }
    }
    /// `Some(None)` for a detached or out-of-bounds view, `None` for a non-view.
    pub(crate) fn typed_bounds(&self, o: ObjId) -> Option<Option<usize>> {
        match &self.heap.get(o).kind {
            Kind::TypedArray(t) | Kind::DataView(t) => Some(self.view_len(t)),
            _ => None,
        }
    }
    /// Element `i` of typed array `o`, for the interpreter's `a[i]` fast
    /// path: `None` if `o` is not a typed array or `i` is not one of its
    /// indices now (out of range, detached), which the general path handles.
    #[inline(never)]
    pub(crate) fn typed_elem_heap(heap: &Heap, o: ObjId, i: usize) -> Option<Value> {
        let Kind::TypedArray(t) = &heap.get(o).kind else { return None };
        let Kind::ArrayBuffer(b) = &heap.get(t.buffer).kind else { return None };
        if b.detached || t.offset > b.len() {
            return None;
        }
        let sz = elem_size(t.kind);
        let len = if t.tracking {
            (b.len() - t.offset) / sz
        } else if t.offset + t.len * sz > b.len() {
            return None;
        } else {
            t.len
        };
        if i >= len {
            return None;
        }
        let off = t.offset + i * sz;
        let mut tmp = [0u8; 8];
        let s = &mut tmp[..sz];
        if !b.read(off, s) {
            return None;
        }
        let s = &*s;
        Some(match t.kind {
            TaKind::F64 => Value::Number(f64::from_le_bytes(s.try_into().ok()?)),
            TaKind::F32 => Value::Number(f32::from_le_bytes(s.try_into().ok()?) as f64),
            TaKind::I32 => Value::Number(i32::from_le_bytes(s.try_into().ok()?) as f64),
            TaKind::U32 => Value::Number(u32::from_le_bytes(s.try_into().ok()?) as f64),
            TaKind::U8 | TaKind::U8C => Value::Number(s[0] as f64),
            TaKind::I8 => Value::Number(s[0] as i8 as f64),
            TaKind::I16 => Value::Number(i16::from_le_bytes(s.try_into().ok()?) as f64),
            TaKind::U16 => Value::Number(u16::from_le_bytes(s.try_into().ok()?) as f64),
            _ => read(s, t.kind, true),
        })
    }
    /// Stores the number `v` at index `i` of typed array `o`, for the
    /// `a[i] = v` fast path. False (nothing done) unless `o` is a typed
    /// array of numbers and `i` one of its indices now.
    #[inline(never)]
    pub(crate) fn typed_store_number(&mut self, o: ObjId, i: usize, v: &Value) -> bool {
        let Value::Number(num) = *v else { return false };
        let (kind, buf, off, t_len, tracking) = match &self.heap.get(o).kind {
            Kind::TypedArray(t) if !is_big(t.kind) => (t.kind, t.buffer, t.offset, t.len, t.tracking),
            _ => return false,
        };
        let sz = elem_size(kind);
        let Kind::ArrayBuffer(b) = &mut self.heap.get_mut(buf).kind else { return false };
        if b.detached || off > b.len() {
            return false;
        }
        let len = if tracking {
            (b.len() - off) / sz
        } else if off + t_len * sz > b.len() {
            return false;
        } else {
            t_len
        };
        if i >= len {
            return false;
        }
        let start = off + i * sz;
        let mut tmp = [0u8; 8];
        let s = &mut tmp[..sz];
        match kind {
            TaKind::F64 => s.copy_from_slice(&num.to_le_bytes()),
            TaKind::F32 => s.copy_from_slice(&(num as f32).to_le_bytes()),
            TaKind::I32 => s.copy_from_slice(&numconv::to_int32(num).to_le_bytes()),
            TaKind::U32 => s.copy_from_slice(&(numconv::to_int32(num) as u32).to_le_bytes()),
            TaKind::U8 => s[0] = numconv::to_int32(num) as u8,
            TaKind::I8 => s[0] = numconv::to_int32(num) as i8 as u8,
            TaKind::I16 | TaKind::U16 => s.copy_from_slice(&(numconv::to_int32(num) as u16).to_le_bytes()),
            _ => write(s, kind, v, true),
        }
        b.write(start, s)
    }
    /// What the `length` getter answers for typed array `o` (0 when it is
    /// detached or out of bounds).
    #[inline(never)]
    pub(crate) fn typed_length_heap(heap: &Heap, o: ObjId) -> usize {
        let (kind, buf, off, t_len, tracking) = match &heap.get(o).kind {
            Kind::TypedArray(t) | Kind::DataView(t) => (t.kind, t.buffer, t.offset, t.len, t.tracking),
            _ => return 0,
        };
        let Kind::ArrayBuffer(b) = &heap.get(buf).kind else { return 0 };
        if b.detached || off > b.len() {
            return 0;
        }
        let sz = elem_size(kind);
        if tracking {
            (b.len() - off) / sz
        } else if off + t_len * sz > b.len() {
            0
        } else {
            t_len
        }
    }
    #[inline(always)]
    pub(crate) fn typed_length(&self, o: ObjId) -> usize {
        Self::typed_length_heap(&self.heap, o)
    }
    pub(crate) fn typed_get(&self, o: ObjId, i: usize) -> Option<Value> {
        let (kind, buf, off, len) = self.typed_info(o)?;
        if i >= len {
            return None;
        }
        let sz = elem_size(kind);
        match &self.heap.get(buf).kind {
            Kind::ArrayBuffer(b) => b.read_vec(off + i * sz, sz).map(|s| read(&s, kind, true)),
            _ => None,
        }
    }
    /// Converts a value for storing into typed array `o` (ToNumber, or
    /// ToBigInt for BigInt64Array/BigUint64Array).
    pub(crate) fn typed_coerce(&mut self, o: ObjId, v: &Value) -> Result<Value, Value> {
        let big = self.typed_info(o).map(|t| is_big(t.0)).unwrap_or(false);
        if big {
            Ok(Value::BigInt(self.to_bigint(v)?))
        } else {
            Ok(Value::Number(self.to_num(v)?))
        }
    }
    pub(crate) fn typed_set(&mut self, o: ObjId, i: usize, v: &Value) {
        if let Some((kind, buf, off, len)) = self.typed_info(o) {
            if i >= len {
                return;
            }
            let sz = elem_size(kind);
            if let Kind::ArrayBuffer(b) = &mut self.heap.get_mut(buf).kind {
                let mut tmp = [0u8; 8];
                write(&mut tmp[..sz], kind, v, true);
                b.write(off + i * sz, &tmp[..sz]);
            }
        }
    }
    /// The integer-indexed exotic object's view of a key (§10.4.5): `None` when
    /// `o` is not a typed array or `k` is not a CanonicalNumericIndexString,
    /// else `Some(Some(i))` for a valid integer index and `Some(None)` for a
    /// numeric key that is not one (out of bounds, negative, `-0`, fractional,
    /// detached buffer).
    pub(crate) fn typed_numeric_key(&self, o: ObjId, k: PropKey) -> Option<Option<usize>> {
        let t = match &self.heap.get(o).kind {
            Kind::TypedArray(t) => t,
            _ => return None,
        };
        let i = match k {
            PropKey::Index(i) => i as f64,
            PropKey::Atom(a) => {
                let s = self.interner.get(a).as_slice();
                // Quick reject: canonical numeric strings start with a digit, '-', 'I' or 'N'.
                match s.first() {
                    Some(&c) if (b'0' as u16..=b'9' as u16).contains(&c) || c == b'-' as u16 || c == b'I' as u16 || c == b'N' as u16 => {}
                    _ => return None,
                }
                if s == [b'-' as u16, b'0' as u16] {
                    return Some(None);
                }
                let n = numconv::str_to_number(s);
                if !numconv::num_to_string(n).encode_utf16().eq(s.iter().copied()) {
                    return None;
                }
                n
            }
            PropKey::Sym(_) => return None,
        };
        let len = self.view_len(t).unwrap_or(0);
        if i.fract() == 0.0 && i >= 0.0 && i < len as f64 {
            Some(Some(i as usize))
        } else {
            Some(None)
        }
    }
    /// The element count of a typed array, `None` when it is detached or out of bounds.
    pub(crate) fn typed_view_len(&self, o: ObjId) -> Option<usize> {
        self.typed_bounds(o).flatten()
    }
    /// ValidateTypedArray: the current length, or a TypeError when `o` is
    /// detached or out of bounds.
    pub(crate) fn typed_validate(&mut self, o: ObjId) -> Result<usize, Value> {
        match self.typed_bounds(o) {
            Some(Some(n)) => Ok(n),
            Some(None) => Err(self.type_error("Cannot perform this operation on a detached or out-of-bounds TypedArray")),
            None => Err(self.type_error("this is not a typed array")),
        }
    }
    /// Copies the bytes of a typed array's view (`None` when detached or out of bounds).
    pub(crate) fn typed_read_bytes(&self, o: ObjId) -> Option<Vec<u8>> {
        let len = self.typed_view_len(o)?;
        let (kind, buf, off, _) = self.typed_info(o)?;
        match &self.heap.get(buf).kind {
            Kind::ArrayBuffer(b) => b.read_vec(off, len * elem_size(kind)),
            _ => None,
        }
    }
    /// Writes raw bytes into a typed array's view at byte `at`, clipped to the view.
    pub(crate) fn typed_write_bytes(&mut self, o: ObjId, at: usize, bytes: &[u8]) {
        if let Some((kind, buf, off, len)) = self.typed_info(o) {
            let end = off + len * elem_size(kind);
            if let Kind::ArrayBuffer(b) = &mut self.heap.get_mut(buf).kind {
                let start = (off + at).min(end);
                let n = bytes.len().min(end - start);
                b.write(start, &bytes[..n]);
            }
        }
    }
    pub(crate) fn typed_fill_range(&mut self, o: ObjId, from: usize, to: usize, v: &Value) {
        let Some((kind, buf, off, len)) = self.typed_info(o) else { return };
        let end = to.min(len);
        if from >= end {
            return;
        }
        let sz = elem_size(kind);
        let mut tmp = [0u8; 8];
        write(&mut tmp[..sz], kind, v, true);
        let start_b = off + from * sz;
        let end_b = off + end * sz;
        if let Kind::ArrayBuffer(b) = &mut self.heap.get_mut(buf).kind {
            if b.shared.is_none() && end_b <= b.bytes.len() {
                if sz == 1 {
                    b.bytes[start_b..end_b].fill(tmp[0]);
                } else {
                    for chunk in b.bytes[start_b..end_b].chunks_exact_mut(sz) {
                        chunk.copy_from_slice(&tmp[..sz]);
                    }
                }
            } else {
                for i in from..end {
                    b.write(off + i * sz, &tmp[..sz]);
                }
            }
        }
    }
    pub(crate) fn typed_set_convert(&mut self, dst: ObjId, t0: usize, src: ObjId, slen: usize) {
        let Some((dkind, _, _, _)) = self.typed_info(dst) else { return };
        let Some((skind, _, _, _)) = self.typed_info(src) else { return };
        let Some(src_bytes) = self.typed_read_bytes(src) else { return };
        let ssz = elem_size(skind);
        let dsz = elem_size(dkind);
        let count = slen.min(src_bytes.len() / ssz);
        let mut out = vec![0u8; count * dsz];
        for i in 0..count {
            let v = read(&src_bytes[i * ssz..(i + 1) * ssz], skind, true);
            write(&mut out[i * dsz..(i + 1) * dsz], dkind, &v, true);
        }
        self.typed_write_bytes(dst, t0 * dsz, &out);
    }
    pub(crate) fn typed_reverse_in_place(&mut self, o: ObjId) {
        let Some((kind, buf, off, len)) = self.typed_info(o) else { return };
        if len <= 1 {
            return;
        }
        let sz = elem_size(kind);
        let end_b = off + len * sz;
        if let Kind::ArrayBuffer(b) = &mut self.heap.get_mut(buf).kind {
            if b.shared.is_none() && end_b <= b.bytes.len() {
                let slice = &mut b.bytes[off..end_b];
                match sz {
                    1 => slice.reverse(),
                    2 => {
                        let (mut lo, mut hi) = (0, len - 1);
                        while lo < hi {
                            let a = lo * 2;
                            let c = hi * 2;
                            slice.swap(a, c);
                            slice.swap(a + 1, c + 1);
                            lo += 1;
                            hi -= 1;
                        }
                    }
                    4 => {
                        let (mut lo, mut hi) = (0, len - 1);
                        while lo < hi {
                            let a = lo * 4;
                            let c = hi * 4;
                            let tmp = [slice[a], slice[a + 1], slice[a + 2], slice[a + 3]];
                            slice.copy_within(c..c + 4, a);
                            slice[c..c + 4].copy_from_slice(&tmp);
                            lo += 1;
                            hi -= 1;
                        }
                    }
                    _ => {
                        let (mut lo, mut hi) = (0, len - 1);
                        let mut tmp = [0u8; 8];
                        while lo < hi {
                            let a = lo * sz;
                            let c = hi * sz;
                            tmp[..sz].copy_from_slice(&slice[a..a + sz]);
                            slice.copy_within(c..c + sz, a);
                            slice[c..c + sz].copy_from_slice(&tmp[..sz]);
                            lo += 1;
                            hi -= 1;
                        }
                    }
                }
            } else {
                let (mut lo, mut hi) = (0, len - 1);
                let mut a_buf = [0u8; 8];
                let mut c_buf = [0u8; 8];
                while lo < hi {
                    let a = off + lo * sz;
                    let c = off + hi * sz;
                    if b.read(a, &mut a_buf[..sz]) && b.read(c, &mut c_buf[..sz]) {
                        b.write(a, &c_buf[..sz]);
                        b.write(c, &a_buf[..sz]);
                    }
                    lo += 1;
                    hi -= 1;
                }
            }
        }
    }
    /// `len_before` is the length read before `fromIndex` was coerced
    /// (§23.2.3.16/17 step 3); if coercion resized or detached the buffer,
    /// the spec loop over the old length must run, so this returns None.
    pub(crate) fn typed_index_of_fast(&self, o: ObjId, start: usize, target: &Value, len_before: usize) -> Option<i64> {
        let (kind, buf, off, len) = self.typed_info(o)?;
        if len != len_before {
            return None;
        }
        if start >= len {
            return Some(-1);
        }
        if is_big(kind) {
            if !matches!(target, Value::BigInt(_)) {
                return Some(-1);
            }
            return None;
        }
        let Value::Number(t) = *target else { return Some(-1) };
        if t.is_nan() {
            return Some(-1);
        }
        let Kind::ArrayBuffer(b) = &self.heap.get(buf).kind else { return Some(-1) };
        if b.shared.is_some() {
            return None;
        }
        let sz = elem_size(kind);
        let end_b = off + len * sz;
        if end_b > b.bytes.len() {
            return None;
        }
        let slice = &b.bytes[off + start * sz..end_b];
        match kind {
            TaKind::U8 | TaKind::U8C => {
                if t.fract() != 0.0 || t < 0.0 || t > 255.0 {
                    return Some(-1);
                }
                let needle = t as u8;
                return Some(slice.iter().position(|&x| x == needle).map_or(-1, |i| (start + i) as i64));
            }
            TaKind::I8 => {
                if t.fract() != 0.0 || t < -128.0 || t > 127.0 {
                    return Some(-1);
                }
                let needle = (t as i8) as u8;
                return Some(slice.iter().position(|&x| x == needle).map_or(-1, |i| (start + i) as i64));
            }
            TaKind::U16 => {
                if t.fract() != 0.0 || t < 0.0 || t > 65535.0 {
                    return Some(-1);
                }
                let needle = (t as u16).to_le_bytes();
                return Some(slice.chunks_exact(2).position(|c| c == needle).map_or(-1, |i| (start + i) as i64));
            }
            TaKind::I16 => {
                if t.fract() != 0.0 || t < -32768.0 || t > 32767.0 {
                    return Some(-1);
                }
                let needle = (t as i16).to_le_bytes();
                return Some(slice.chunks_exact(2).position(|c| c == needle).map_or(-1, |i| (start + i) as i64));
            }
            TaKind::U32 => {
                if t.fract() != 0.0 || t < 0.0 || t > u32::MAX as f64 {
                    return Some(-1);
                }
                let needle = (t as u32).to_le_bytes();
                return Some(slice.chunks_exact(4).position(|c| c == needle).map_or(-1, |i| (start + i) as i64));
            }
            TaKind::I32 => {
                if t.fract() != 0.0 || t < i32::MIN as f64 || t > i32::MAX as f64 {
                    return Some(-1);
                }
                let needle = (t as i32).to_le_bytes();
                return Some(slice.chunks_exact(4).position(|c| c == needle).map_or(-1, |i| (start + i) as i64));
            }
            _ => None,
        }
    }
    /// Checks and charges an allocation of `len` bytes.
    fn charge_buffer(&mut self, len: usize) -> Result<(), Value> {
        if len > MAX_BUFFER || self.memory_limit.map(|l| len > l).unwrap_or(false) {
            return Err(self.range_error("Array buffer allocation failed"));
        }
        self.charge(len);
        if self.terminated {
            return Err(Value::Undefined);
        }
        Ok(())
    }
    fn new_buffer(&mut self, len: usize) -> Result<ObjId, Value> {
        self.new_buffer_with(vec![0; 0], len, None)
    }
    /// A buffer of `len` bytes starting with `init` (zero-filled after it).
    fn new_buffer_with(&mut self, mut init: Vec<u8>, len: usize, max: Option<usize>) -> Result<ObjId, Value> {
        self.charge_buffer(len)?;
        init.resize(len, 0);
        let p = self.intr.arraybuffer_proto;
        Ok(self.alloc(Object::new(Some(p), Kind::ArrayBuffer(Box::new(BufferData::new(init, max, false))))))
    }
    pub(crate) fn new_typed(&mut self, kind: TaKind, len: usize) -> Result<ObjId, Value> {
        let buf = self.new_buffer(len.saturating_mul(elem_size(kind)))?;
        let p = self.intr.typed_protos[kind_index(kind)];
        Ok(self.alloc(Object::new(Some(p), Kind::TypedArray(Box::new(TypedArrayData { kind, buffer: buf, offset: 0, len, tracking: false })))))
    }
    pub(crate) fn new_buffer_with_bytes(&mut self, bytes: Vec<u8>) -> Result<ObjId, Value> {
        let len = bytes.len();
        self.new_buffer_with(bytes, len, None)
    }
    pub(crate) fn new_u8_view(&mut self, buffer: ObjId, len: usize) -> ObjId {
        let p = self.intr.typed_protos[kind_index(TaKind::U8)];
        self.alloc(Object::new(Some(p), Kind::TypedArray(Box::new(TypedArrayData { kind: TaKind::U8, buffer, offset: 0, len, tracking: false }))))
    }
    /// DetachArrayBuffer: empties the buffer; every view on it becomes out of bounds.
    pub(crate) fn detach_buffer(&mut self, b: ObjId) {
        if let Kind::ArrayBuffer(d) = &mut self.heap.get_mut(b).kind {
            d.bytes = Vec::new();
            d.detached = true;
        }
    }
}

/// Largest buffer this engine allocates (also the cap on growth by `resize`).
const MAX_BUFFER: usize = 1 << 30;

fn arraybuffer_ctor(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    if rt.new_target.is_undefined() {
        return Err(rt.type_error("Constructor ArrayBuffer requires 'new'"));
    }
    let len = rt.to_index(&arg(args, 0))?;
    // GetArrayBufferMaxByteLengthOption.
    let max = match arg(args, 1) {
        Value::Object(o) => {
            let m = rt.get_str(o, "maxByteLength")?;
            if m.is_undefined() { None } else { Some(rt.to_index(&m)?) }
        }
        _ => None,
    };
    // AllocateArrayBuffer checks the lengths before reading the prototype.
    if max.is_some_and(|m| len > m) {
        return Err(rt.range_error("byteLength exceeds maxByteLength"));
    }
    let proto = rt.proto_for_new(rt.intr.arraybuffer_proto)?;
    if let Some(m) = max {
        if m > MAX_BUFFER {
            return Err(rt.range_error("Invalid array buffer max length"));
        }
    }
    let b = rt.new_buffer_with(Vec::new(), len, max)?;
    rt.heap.set_proto(b, Some(proto));
    Ok(Value::Object(b))
}

fn is_view(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    Ok(Value::Bool(matches!(arg(args, 0), Value::Object(o) if matches!(rt.heap.get(o).kind, Kind::TypedArray(_) | Kind::DataView(_)))))
}

fn this_buffer(rt: &mut Runtime, this: &Value) -> Result<ObjId, Value> {
    match this {
        Value::Object(o) if matches!(&rt.heap.get(*o).kind, Kind::ArrayBuffer(b) if !b.is_shared()) => Ok(*o),
        _ => Err(rt.type_error("not an ArrayBuffer")),
    }
}

// ----- SharedArrayBuffer ---------------------------------------------------------------------

fn sab_ctor(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    if rt.new_target.is_undefined() {
        return Err(rt.type_error("Constructor SharedArrayBuffer requires 'new'"));
    }
    let len = rt.to_index(&arg(args, 0))?;
    let max = match arg(args, 1) {
        Value::Object(o) => {
            let m = rt.get_str(o, "maxByteLength")?;
            if m.is_undefined() { None } else { Some(rt.to_index(&m)?) }
        }
        _ => None,
    };
    // AllocateSharedArrayBuffer: the lengths, then the prototype, then the block.
    if max.is_some_and(|m| len > m) {
        return Err(rt.range_error("byteLength exceeds maxByteLength"));
    }
    let proto = rt.proto_for_new(rt.intr.sab_proto)?;
    if len > MAX_BUFFER || max.is_some_and(|m| m > MAX_BUFFER) {
        return Err(rt.range_error("Invalid array buffer length"));
    }
    let b = rt.new_shared_buffer_obj(len, max)?;
    rt.heap.set_proto(b, Some(proto));
    Ok(Value::Object(b))
}

impl Runtime {
    /// A new SharedArrayBuffer with a fresh zeroed block.
    pub(crate) fn new_shared_buffer_obj(&mut self, len: usize, max: Option<usize>) -> Result<ObjId, Value> {
        self.charge_buffer(len)?;
        let Some(mem) = slop_shmem::SharedMemory::new(len, max) else {
            return Err(self.range_error("Array buffer allocation failed"));
        };
        Ok(self.shared_buffer_over(mem, if max.is_some() { None } else { Some(len) }))
    }
    /// A SharedArrayBuffer object over a block (of fixed length `len`, or
    /// growable when `len` is `None`).
    pub(crate) fn shared_buffer_over(&mut self, mem: std::sync::Arc<slop_shmem::SharedMemory>, len: Option<usize>) -> ObjId {
        let p = self.intr.sab_proto;
        self.alloc(Object::new(Some(p), Kind::ArrayBuffer(Box::new(BufferData::new_shared(mem, len)))))
    }
}

/// The receiver as a SharedArrayBuffer: (object, length now, growable).
fn this_sab(rt: &mut Runtime, this: &Value, what: &str) -> Result<(ObjId, usize, Option<usize>), Value> {
    if let Value::Object(o) = this {
        if let Kind::ArrayBuffer(b) = &rt.heap.get(*o).kind {
            if b.is_shared() {
                return Ok((*o, b.len(), b.max));
            }
        }
    }
    Err(rt.type_error(&format!("SharedArrayBuffer.prototype.{what} called on an object that is not a SharedArrayBuffer")))
}

fn sab_byte_length(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let (_, len, _) = this_sab(rt, this, "byteLength")?;
    Ok(Value::Number(len as f64))
}

fn sab_growable(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let (_, _, max) = this_sab(rt, this, "growable")?;
    Ok(Value::Bool(max.is_some()))
}

fn sab_max_byte_length(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let (_, len, max) = this_sab(rt, this, "maxByteLength")?;
    Ok(Value::Number(max.unwrap_or(len) as f64))
}

fn sab_grow(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let (b, _, max) = this_sab(rt, this, "grow")?;
    let Some(max) = max else {
        return Err(rt.type_error("SharedArrayBuffer.prototype.grow called on a buffer that is not growable"));
    };
    let new_len = rt.to_index(&arg(args, 0))?;
    if new_len > max {
        return Err(rt.range_error("SharedArrayBuffer.prototype.grow: the new length exceeds maxByteLength"));
    }
    let mem = match &rt.heap.get(b).kind {
        Kind::ArrayBuffer(d) => d.shared.clone(),
        _ => None,
    };
    let Some(mem) = mem else { return Err(rt.type_error("not a SharedArrayBuffer")) };
    // HostGrowSharedArrayBuffer: the block grows in place, atomically with
    // respect to other agents' grows; shrinking is a RangeError.
    let cur = mem.len();
    if new_len < cur {
        return Err(rt.range_error("SharedArrayBuffer.prototype.grow: a SharedArrayBuffer cannot shrink"));
    }
    if new_len > cur {
        rt.charge_buffer(new_len - cur)?;
    }
    if !mem.grow(new_len) {
        return Err(rt.range_error("SharedArrayBuffer.prototype.grow: the buffer cannot grow to that length"));
    }
    Ok(Value::Undefined)
}

fn sab_slice(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let (b, len, _) = this_sab(rt, this, "slice")?;
    let lenf = len as f64;
    let from = rt.rel_index(&arg(args, 0), lenf, 0.0)? as usize;
    let to = rt.rel_index(&arg(args, 1), lenf, lenf)? as usize;
    let new_len = to.saturating_sub(from);
    let default = match rt.native_slot(0) {
        Value::Object(c) => c,
        _ => return Err(rt.type_error("SharedArrayBuffer.prototype.slice: no constructor")),
    };
    let ctor = rt.species_constructor(b, default)?;
    let nv = rt.construct_value(&ctor, &[Value::Number(new_len as f64)], None)?;
    let nb = match nv {
        Value::Object(o) if matches!(&rt.heap.get(o).kind, Kind::ArrayBuffer(d) if d.is_shared()) => o,
        _ => return Err(rt.type_error("the species constructor did not return a SharedArrayBuffer")),
    };
    let same_block = match (&rt.heap.get(nb).kind, &rt.heap.get(b).kind) {
        (Kind::ArrayBuffer(x), Kind::ArrayBuffer(y)) => match (&x.shared, &y.shared) {
            (Some(p), Some(q)) => std::sync::Arc::ptr_eq(p, q),
            _ => false,
        },
        _ => false,
    };
    if nb == b || same_block {
        return Err(rt.type_error("the species constructor returned the same SharedArrayBuffer"));
    }
    if buffer_state(rt, nb).0 < new_len {
        return Err(rt.type_error("the species constructor returned a too small SharedArrayBuffer"));
    }
    let bytes = match &rt.heap.get(b).kind {
        Kind::ArrayBuffer(v) => v.read_vec(from, new_len).unwrap_or_default(),
        _ => Vec::new(),
    };
    if let Kind::ArrayBuffer(v) = &mut rt.heap.get_mut(nb).kind {
        v.write(0, &bytes);
    }
    Ok(Value::Object(nb))
}

/// (byte length, max byte length if resizable, detached).
fn buffer_state(rt: &Runtime, b: ObjId) -> (usize, Option<usize>, bool) {
    match &rt.heap.get(b).kind {
        Kind::ArrayBuffer(d) => (d.len(), d.max, d.detached),
        _ => (0, None, true),
    }
}

fn ab_byte_length(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let b = this_buffer(rt, this)?;
    Ok(Value::Number(buffer_state(rt, b).0 as f64))
}

fn ab_max_byte_length(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let b = this_buffer(rt, this)?;
    let (len, max, detached) = buffer_state(rt, b);
    Ok(Value::Number(if detached { 0 } else { max.unwrap_or(len) } as f64))
}

fn ab_resizable(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let b = this_buffer(rt, this)?;
    Ok(Value::Bool(buffer_state(rt, b).1.is_some()))
}

fn ab_detached(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let b = this_buffer(rt, this)?;
    Ok(Value::Bool(buffer_state(rt, b).2))
}

fn detached_error(rt: &mut Runtime) -> Value {
    rt.type_error("Cannot perform this operation on a detached ArrayBuffer")
}

fn ab_resize(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let b = this_buffer(rt, this)?;
    let max = match buffer_state(rt, b).1 {
        Some(m) => m,
        None => return Err(rt.type_error("ArrayBuffer.prototype.resize called on a fixed-length buffer")),
    };
    let new_len = rt.to_index(&arg(args, 0))?;
    let (len, _, detached) = buffer_state(rt, b);
    if detached {
        return Err(detached_error(rt));
    }
    if new_len > max {
        return Err(rt.range_error("new length exceeds maxByteLength"));
    }
    if new_len > len {
        rt.charge_buffer(new_len - len)?;
    }
    if let Kind::ArrayBuffer(d) = &mut rt.heap.get_mut(b).kind {
        d.bytes.resize(new_len, 0);
    }
    Ok(Value::Undefined)
}

fn ab_slice(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let b = this_buffer(rt, this)?;
    let (len, _, detached) = buffer_state(rt, b);
    if detached {
        return Err(detached_error(rt));
    }
    let len = len as f64;
    let from = rt.rel_index(&arg(args, 0), len, 0.0)? as usize;
    let to = rt.rel_index(&arg(args, 1), len, len)? as usize;
    let new_len = to.saturating_sub(from);
    let default = match rt.native_slot(0) {
        Value::Object(c) => c,
        _ => return Err(rt.type_error("ArrayBuffer.prototype.slice: no constructor")),
    };
    let ctor = rt.species_constructor(b, default)?;
    let nb = if matches!(ctor, Value::Object(c) if c == default) {
        rt.new_buffer(new_len)?
    } else {
        let nv = rt.construct_value(&ctor, &[Value::Number(new_len as f64)], None)?;
        let nb = match nv {
            Value::Object(o) if matches!(&rt.heap.get(o).kind, Kind::ArrayBuffer(d) if !d.is_shared()) => o,
            _ => return Err(rt.type_error("the species constructor did not return an ArrayBuffer")),
        };
        let (nlen, _, ndetached) = buffer_state(rt, nb);
        if ndetached {
            return Err(detached_error(rt));
        }
        if nb == b {
            return Err(rt.type_error("the species constructor returned the same ArrayBuffer"));
        }
        if nlen < new_len {
            return Err(rt.type_error("the species constructor returned a too small ArrayBuffer"));
        }
        nb
    };
    // The coercions above may have detached or shrunk the buffer.
    let (cur, _, detached) = buffer_state(rt, b);
    if detached {
        return Err(detached_error(rt));
    }
    let bytes: Vec<u8> = match &rt.heap.get(b).kind {
        Kind::ArrayBuffer(v) if from < cur => v.read_vec(from, (from + new_len).min(cur) - from).unwrap_or_default(),
        _ => Vec::new(),
    };
    if let Kind::ArrayBuffer(v) = &mut rt.heap.get_mut(nb).kind {
        v.write(0, &bytes);
    }
    Ok(Value::Object(nb))
}

/// ArrayBufferCopyAndDetach: moves the contents into a new buffer of the
/// requested length and detaches the receiver.
fn copy_and_detach(rt: &mut Runtime, this: &Value, args: &[Value], preserve_resizable: bool) -> R {
    let b = this_buffer(rt, this)?;
    let new_len = match arg(args, 0) {
        Value::Undefined => buffer_state(rt, b).0,
        v => rt.to_index(&v)?,
    };
    let (_, max, detached) = buffer_state(rt, b);
    if detached {
        return Err(detached_error(rt));
    }
    if matches!(&rt.heap.get(b).kind, Kind::ArrayBuffer(d) if d.host_owned) {
        return Err(rt.type_error("Cannot transfer a non-transferable ArrayBuffer"));
    }
    let max = if preserve_resizable { max } else { None };
    if let Some(m) = max {
        if new_len > m {
            return Err(rt.range_error("new length exceeds maxByteLength"));
        }
    }
    rt.charge_buffer(new_len)?;
    let mut bytes = match &mut rt.heap.get_mut(b).kind {
        Kind::ArrayBuffer(d) => std::mem::take(&mut d.bytes),
        _ => Vec::new(),
    };
    rt.detach_buffer(b);
    bytes.resize(new_len, 0);
    let p = rt.intr.arraybuffer_proto;
    Ok(Value::Object(rt.alloc(Object::new(Some(p), Kind::ArrayBuffer(Box::new(BufferData::new(bytes, max, false)))))))
}

fn ab_transfer(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    copy_and_detach(rt, this, args, true)
}

fn ab_transfer_fixed(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    copy_and_detach(rt, this, args, false)
}

fn abstract_ctor(rt: &mut Runtime, _this: &Value, _args: &[Value]) -> R {
    Err(rt.type_error("Abstract class TypedArray not directly constructable"))
}

fn typed_ctor(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    if rt.new_target.is_undefined() {
        return Err(rt.type_error("Constructor requires 'new'"));
    }
    let ki = rt.native_slot(0).as_number().unwrap_or(0.0) as usize;
    let kind = KINDS[ki.min(KINDS.len() - 1)].0;
    let sz = elem_size(kind);
    let default_proto = rt.intr.typed_protos[kind_index(kind)];
    let first = arg(args, 0);
    let (ta, proto) = match &first {
        Value::Object(o) => {
            let proto = rt.proto_for_new(default_proto)?;
            let o = *o;
            let t = if matches!(rt.heap.get(o).kind, Kind::ArrayBuffer(_)) {
                let off = rt.to_index(&arg(args, 1))?;
                if off % sz != 0 {
                    return Err(rt.range_error("start offset must be a multiple of the element size"));
                }
                let given = if arg(args, 2).is_undefined() { None } else { Some(rt.to_index(&arg(args, 2))?) };
                let (blen, max, detached) = buffer_state(rt, o);
                if detached {
                    return Err(detached_error(rt));
                }
                let (len, tracking) = match given {
                    None if max.is_some() => {
                        if off > blen {
                            return Err(rt.range_error("Start offset is outside the bounds of the buffer"));
                        }
                        (0, true)
                    }
                    None => {
                        if blen % sz != 0 || off > blen {
                            return Err(rt.range_error("byte length of buffer should be a multiple of the element size"));
                        }
                        ((blen - off) / sz, false)
                    }
                    Some(l) => {
                        if l.checked_mul(sz).and_then(|n| n.checked_add(off)).is_none_or(|end| end > blen) {
                            return Err(rt.range_error("Invalid typed array length"));
                        }
                        (l, false)
                    }
                };
                rt.alloc(Object::new(Some(proto), Kind::TypedArray(Box::new(TypedArrayData { kind, buffer: o, offset: off, len, tracking }))))
            } else {
                let items: Vec<Value> = if matches!(rt.heap.get(o).kind, Kind::TypedArray(_)) {
                    let len = rt.typed_validate(o)?;
                    (0..len).map(|i| rt.typed_get(o, i).unwrap_or(Value::Undefined)).collect()
                } else {
                    let m = rt.get_method(&first, PropKey::Sym(sym::ITERATOR))?;
                    match m {
                        Some(_) => rt.iterate_to_vec(&first)?,
                        None => rt.list_from_array_like(&first)?,
                    }
                };
                let t = rt.new_typed(kind, items.len())?;
                for (i, v) in items.iter().enumerate() {
                    let n = rt.typed_coerce(t, v)?;
                    rt.typed_set(t, i, &n);
                }
                t
            };
            (t, proto)
        }
        _ => {
            // ToIndex comes before the prototype is read.
            let len = rt.to_index(&first)?;
            let proto = rt.proto_for_new(default_proto)?;
            (rt.new_typed(kind, len)?, proto)
        }
    };
    rt.heap.set_proto(ta, Some(proto));
    Ok(Value::Object(ta))
}

/// (object, kind, buffer, byte offset, current length) of a typed array
/// receiver; the length is 0 when it is detached or out of bounds.
fn this_ta_raw(rt: &mut Runtime, this: &Value) -> Result<(ObjId, TaKind, ObjId, usize, usize), Value> {
    if let Value::Object(o) = this {
        if matches!(rt.heap.get(*o).kind, Kind::TypedArray(_)) {
            if let Some((k, b, off, len)) = rt.typed_info(*o) {
                return Ok((*o, k, b, off, len));
            }
        }
    }
    Err(rt.type_error("this is not a typed array"))
}

/// Like `this_ta_raw`, but ValidateTypedArray: detached or out of bounds is a TypeError.
fn this_ta(rt: &mut Runtime, this: &Value) -> Result<(ObjId, TaKind, ObjId, usize, usize), Value> {
    let t = this_ta_raw(rt, this)?;
    rt.typed_validate(t.0)?;
    Ok(t)
}

fn ta_buffer(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let (_, _, b, _, _) = this_ta_raw(rt, this)?;
    Ok(Value::Object(b))
}
fn dv_buffer(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let (_, b, _) = this_dv(rt, this)?;
    Ok(Value::Object(b))
}
fn ta_byte_length(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let (_, kind, _, _, len) = this_ta_raw(rt, this)?;
    Ok(Value::Number((len * elem_size(kind)) as f64))
}
fn ta_byte_offset(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let (o, _, _, off, _) = this_ta_raw(rt, this)?;
    Ok(Value::Number(if rt.typed_view_len(o).is_some() { off } else { 0 } as f64))
}
fn ta_length(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let (_, _, _, _, len) = this_ta_raw(rt, this)?;
    Ok(Value::Number(len as f64))
}
fn ta_tag(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    if let Value::Object(o) = this {
        if let Kind::TypedArray(t) = &rt.heap.get(*o).kind {
            return Ok(Value::str(KINDS[kind_index(t.kind)].1));
        }
    }
    Ok(Value::Undefined)
}














fn dataview_ctor(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    if rt.new_target.is_undefined() {
        return Err(rt.type_error("Constructor DataView requires 'new'"));
    }
    let buf = match arg(args, 0) {
        Value::Object(o) if matches!(rt.heap.get(o).kind, Kind::ArrayBuffer(_)) => o,
        _ => return Err(rt.type_error("First argument to DataView constructor must be an ArrayBuffer")),
    };
    let off = rt.to_index(&arg(args, 1))?;
    let (blen, max, detached) = buffer_state(rt, buf);
    if detached {
        return Err(detached_error(rt));
    }
    if off > blen {
        return Err(rt.range_error("Start offset is outside the bounds of the buffer"));
    }
    let given = if arg(args, 2).is_undefined() { None } else { Some(rt.to_index(&arg(args, 2))?) };
    let (len, tracking) = match given {
        None => (blen - off, max.is_some()),
        Some(l) => {
            if off.checked_add(l).is_none_or(|end| end > blen) {
                return Err(rt.range_error("Invalid DataView length"));
            }
            (l, false)
        }
    };
    let proto = rt.proto_for_new(rt.intr.dataview_proto)?;
    // Getting the prototype may have run code that detached or shrank the buffer.
    let (blen, _, detached) = buffer_state(rt, buf);
    if detached {
        return Err(detached_error(rt));
    }
    if off > blen || (given.is_some() && off + len > blen) {
        return Err(rt.range_error("Invalid DataView length"));
    }
    Ok(Value::Object(rt.alloc(Object::new(Some(proto), Kind::DataView(Box::new(TypedArrayData { kind: TaKind::U8, buffer: buf, offset: off, len, tracking }))))))
}

/// (view, buffer, byte offset) of a DataView receiver.
fn this_dv(rt: &mut Runtime, this: &Value) -> Result<(ObjId, ObjId, usize), Value> {
    if let Value::Object(o) = this {
        if let Kind::DataView(t) = &rt.heap.get(*o).kind {
            return Ok((*o, t.buffer, t.offset));
        }
    }
    Err(rt.type_error("this is not a DataView"))
}

/// The view's current byte length; a TypeError when detached or out of bounds.
fn dv_len(rt: &mut Runtime, o: ObjId) -> Result<usize, Value> {
    match rt.typed_view_len(o) {
        Some(n) => Ok(n),
        None => Err(rt.type_error("DataView is detached or out of bounds")),
    }
}

fn dv_byte_length(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let (o, _, _) = this_dv(rt, this)?;
    // An out-of-bounds (or detached) view reports 0.
    Ok(Value::Number(rt.typed_view_len(o).unwrap_or(0) as f64))
}

fn dv_byte_offset(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let (o, _, off) = this_dv(rt, this)?;
    Ok(Value::Number(if rt.typed_view_len(o).is_some() { off } else { 0 } as f64))
}

fn dv_get(rt: &mut Runtime, this: &Value, args: &[Value], kind: TaKind) -> R {
    let (o, buf, off) = this_dv(rt, this)?;
    let i = rt.to_index(&arg(args, 0))?;
    let little = rt.to_boolean(&arg(args, 1));
    let len = dv_len(rt, o)?;
    let sz = elem_size(kind);
    if i + sz > len {
        return Err(rt.range_error("Offset is outside the bounds of the DataView"));
    }
    match &rt.heap.get(buf).kind {
        Kind::ArrayBuffer(b) => Ok(b.read_vec(off + i, sz).map(|s| read(&s, kind, little)).unwrap_or(Value::Undefined)),
        _ => Ok(Value::Undefined),
    }
}

fn dv_set(rt: &mut Runtime, this: &Value, args: &[Value], kind: TaKind) -> R {
    let (o, buf, off) = this_dv(rt, this)?;
    let i = rt.to_index(&arg(args, 0))?;
    let v = if is_big(kind) { Value::BigInt(rt.to_bigint(&arg(args, 1))?) } else { Value::Number(rt.to_num(&arg(args, 1))?) };
    let little = rt.to_boolean(&arg(args, 2));
    let len = dv_len(rt, o)?;
    let sz = elem_size(kind);
    if i + sz > len {
        return Err(rt.range_error("Offset is outside the bounds of the DataView"));
    }
    if let Kind::ArrayBuffer(b) = &mut rt.heap.get_mut(buf).kind {
        let mut tmp = [0u8; 8];
        write(&mut tmp[..sz], kind, &v, little);
        b.write(off + i, &tmp[..sz]);
    }
    Ok(Value::Undefined)
}

#[allow(dead_code)]
fn unused() -> crate::value::Atom {
    atoms::LENGTH
}
