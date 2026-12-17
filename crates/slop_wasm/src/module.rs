//! The binary format (WebAssembly core specification, chapter 5): a module
//! decoded into its sections. Function bodies are validated and translated
//! as they are read (`compile.rs`).

use crate::compile::{self, FuncCode};
use std::collections::HashMap;
use std::rc::Rc;

/// Why a module was refused: malformed bytes or failed validation.
#[derive(Debug, Clone, PartialEq)]
pub struct Error {
    pub message: String,
    /// Byte offset in the module where the problem was found.
    pub offset: usize,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (at byte {})", self.message, self.offset)
    }
}

impl std::error::Error for Error {}

pub(crate) type Res<T> = Result<T, Error>;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum HeapType {
    Func,
    Extern,
    Exn,
    Any,
    Eq,
    I31,
    Struct,
    Array,
    None,
    NoExtern,
    NoFunc,
    NoExn,
    Concrete(u32),
}

impl HeapType {
    pub fn from_abs_byte(b: u8) -> Option<HeapType> {
        Some(match b {
            0x70 => HeapType::Func,
            0x6f => HeapType::Extern,
            0x69 => HeapType::Exn,
            0x6e => HeapType::Any,
            0x6d => HeapType::Eq,
            0x6c => HeapType::I31,
            0x6b => HeapType::Struct,
            0x6a => HeapType::Array,
            0x71 => HeapType::None,
            0x72 => HeapType::NoExtern,
            0x73 => HeapType::NoFunc,
            0x74 => HeapType::NoExn,
            _ => return None,
        })
    }
    pub fn abs_byte(self) -> Option<u8> {
        Some(match self {
            HeapType::Func => 0x70,
            HeapType::Extern => 0x6f,
            HeapType::Exn => 0x69,
            HeapType::Any => 0x6e,
            HeapType::Eq => 0x6d,
            HeapType::I31 => 0x6c,
            HeapType::Struct => 0x6b,
            HeapType::Array => 0x6a,
            HeapType::None => 0x71,
            HeapType::NoExtern => 0x72,
            HeapType::NoFunc => 0x73,
            HeapType::NoExn => 0x74,
            HeapType::Concrete(_) => return None,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum StorageType {
    Val(ValType),
    I8,
    I16,
}

impl StorageType {
    /// The unpacked value type when reading/writing this field in Wasm.
    pub fn unpacked(self) -> ValType {
        match self {
            StorageType::Val(v) => v,
            StorageType::I8 | StorageType::I16 => ValType::I32,
        }
    }
    pub fn is_packed(self) -> bool {
        matches!(self, StorageType::I8 | StorageType::I16)
    }
    pub fn defaultable(self) -> bool {
        match self {
            StorageType::Val(v) => v.defaultable(),
            StorageType::I8 | StorageType::I16 => true,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub struct FieldType {
    pub storage: StorageType,
    pub mutable: bool,
}

#[derive(Clone, PartialEq, Eq, Debug, Hash)]
pub enum CompositeType {
    Func(FuncType),
    Array(FieldType),
    Struct(Vec<FieldType>),
}

#[derive(Clone, PartialEq, Eq, Debug, Hash)]
pub struct TypeDef {
    pub comp: CompositeType,
    pub is_final: bool,
    pub super_type: Option<u32>,
    /// Length of the enclosing `rec` group (1 for standalone types).
    pub rec_len: u32,
    /// Position of this type inside its enclosing `rec` group.
    pub rec_idx: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum ValType {
    I32,
    I64,
    F32,
    F64,
    /// 128 bits (the SIMD proposal): two slots, the low half first.
    V128,
    FuncRef,
    ExternRef,
    /// A caught exception (the exception handling proposal).
    ExnRef,
    /// A reference of one of the abstract heap types of the garbage
    /// collection proposal (anyref, eqref, ..., by its type code).
    GcRef(u8),
    /// A non-nullable or concrete reference type (`ref ht` / `ref null idx`).
    Ref {
        nullable: bool,
        heap: HeapType,
    },
}

impl ValType {
    /// Build a canonical reference type: nullable abstract refs map to the
    /// shorthand variants (`FuncRef`, `ExternRef`, `ExnRef`, `GcRef`).
    pub fn make_ref(nullable: bool, heap: HeapType) -> ValType {
        if nullable {
            match heap {
                HeapType::Func => ValType::FuncRef,
                HeapType::Extern => ValType::ExternRef,
                HeapType::Exn => ValType::ExnRef,
                HeapType::Concrete(_) => ValType::Ref { nullable: true, heap },
                other => ValType::GcRef(other.abs_byte().expect("abstract heap type")),
            }
        } else {
            ValType::Ref { nullable: false, heap }
        }
    }
    pub fn as_ref(self) -> Option<(bool, HeapType)> {
        Some(match self {
            ValType::FuncRef => (true, HeapType::Func),
            ValType::ExternRef => (true, HeapType::Extern),
            ValType::ExnRef => (true, HeapType::Exn),
            ValType::GcRef(b) => (true, HeapType::from_abs_byte(b)?),
            ValType::Ref { nullable, heap } => (nullable, heap),
            _ => return None,
        })
    }
    pub fn is_ref(self) -> bool {
        matches!(self, ValType::FuncRef | ValType::ExternRef | ValType::ExnRef | ValType::GcRef(_) | ValType::Ref { .. })
    }
    pub fn defaultable(self) -> bool {
        !matches!(self, ValType::Ref { nullable: false, .. })
    }
    /// How many 64-bit slots a value of this type takes.
    pub fn slots(self) -> u32 {
        if self == ValType::V128 { 2 } else { 1 }
    }
    /// The name the JavaScript API uses.
    pub fn name(self) -> &'static str {
        match self {
            ValType::I32 => "i32",
            ValType::I64 => "i64",
            ValType::F32 => "f32",
            ValType::F64 => "f64",
            ValType::V128 => "v128",
            ValType::FuncRef => "funcref",
            ValType::ExternRef => "externref",
            ValType::ExnRef => "exnref",
            ValType::GcRef(0x6e) => "anyref",
            ValType::GcRef(0x6d) => "eqref",
            ValType::GcRef(0x6c) => "i31ref",
            ValType::GcRef(0x6b) => "structref",
            ValType::GcRef(0x6a) => "arrayref",
            ValType::GcRef(0x71) => "nullref",
            ValType::GcRef(0x72) => "nullexternref",
            ValType::GcRef(0x73) => "nullfuncref",
            ValType::GcRef(_) => "nullexnref",
            ValType::Ref { heap: HeapType::Extern, .. } => "externref",
            ValType::Ref { heap: HeapType::Func, .. } => "funcref",
            ValType::Ref { heap: HeapType::Exn, .. } => "exnref",
            ValType::Ref { heap: HeapType::Any, .. } => "anyref",
            ValType::Ref { heap: HeapType::Eq, .. } => "eqref",
            ValType::Ref { heap: HeapType::I31, .. } => "i31ref",
            ValType::Ref { heap: HeapType::Struct, .. } => "structref",
            ValType::Ref { heap: HeapType::Array, .. } => "arrayref",
            ValType::Ref { heap: HeapType::None, .. } => "nullref",
            ValType::Ref { heap: HeapType::NoExtern, .. } => "nullexternref",
            ValType::Ref { heap: HeapType::NoFunc, .. } => "nullfuncref",
            ValType::Ref { heap: HeapType::NoExn, .. } => "nullexnref",
            ValType::Ref { heap: HeapType::Concrete(_), .. } => "ref",
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug, Hash, Default)]
pub struct FuncType {
    pub params: Vec<ValType>,
    pub results: Vec<ValType>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Limits {
    pub min: u32,
    pub max: Option<u32>,
    /// Addressed with i64 (the memory64 proposal).
    pub idx64: bool,
    /// A shared memory (the threads proposal).
    pub shared: bool,
}

impl Limits {
    pub fn new(min: u32, max: Option<u32>) -> Limits {
        Limits { min, max, idx64: false, shared: false }
    }
    /// The type of addresses and sizes.
    pub fn addr_type(self) -> ValType {
        if self.idx64 { ValType::I64 } else { ValType::I32 }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TableType {
    pub elem: ValType,
    pub limits: Limits,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct GlobalType {
    pub ty: ValType,
    pub mutable: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ImportDesc {
    /// A function of this type (an index into the module's types).
    Func(u32),
    Table(TableType),
    Memory(Limits),
    Global(GlobalType),
    /// An exception tag of this type (its parameters are the payload).
    Tag(u32),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Import {
    pub module: String,
    pub name: String,
    pub desc: ImportDesc,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ExternKind {
    Func,
    Table,
    Memory,
    Global,
    Tag,
}

impl ExternKind {
    pub fn name(self) -> &'static str {
        match self {
            ExternKind::Func => "function",
            ExternKind::Table => "table",
            ExternKind::Memory => "memory",
            ExternKind::Global => "global",
            ExternKind::Tag => "tag",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Export {
    pub name: String,
    pub kind: ExternKind,
    pub index: u32,
}

/// One instruction of a constant expression.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ConstOp {
    /// A number as its bits, or a null reference (0).
    Value(u64),
    V128(u128),
    GlobalGet(u32),
    RefFunc(u32),
    // The extended constant expressions proposal.
    I32Add,
    I32Sub,
    I32Mul,
    I64Add,
    I64Sub,
    I64Mul,
    // The garbage collection proposal.
    StructNew(u32),
    StructNewDefault(u32),
    ArrayNew(u32),
    ArrayNewDefault(u32),
    ArrayNewFixed(u32, u32),
    AnyConvertExtern,
    ExternConvertAny,
    RefI31,
}

/// A constant expression: what initialises globals and places segments.
#[derive(Clone, Debug, PartialEq)]
pub struct ConstExpr(pub Vec<ConstOp>);

#[derive(Clone, Debug, PartialEq)]
pub struct Global {
    pub ty: GlobalType,
    pub init: ConstExpr,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SegmentMode {
    /// Copied into table or memory `index` at `offset` on instantiation.
    Active { index: u32, offset: ConstExpr },
    Passive,
    Declarative,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Element {
    pub ty: ValType,
    pub items: Vec<ConstExpr>,
    pub mode: SegmentMode,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Data {
    pub bytes: Vec<u8>,
    pub mode: SegmentMode,
}

/// A decoded and validated module.
#[derive(Debug, Default)]
pub struct Module {
    pub type_defs: Vec<TypeDef>,
    pub imports: Vec<Import>,
    /// The type index of every function: imported ones first.
    pub funcs: Vec<u32>,
    /// Every table: imported ones first. Likewise memories and globals.
    pub tables: Vec<TableType>,
    pub memories: Vec<Limits>,
    pub globals: Vec<GlobalType>,
    /// The type index of every tag: imported ones first.
    pub tags: Vec<u32>,
    /// The initial value of each table the module defines, if given.
    pub table_inits: Vec<Option<ConstExpr>>,
    /// The initialisers of the globals the module defines itself.
    pub global_inits: Vec<ConstExpr>,
    pub exports: Vec<Export>,
    pub start: Option<u32>,
    pub elements: Vec<Element>,
    pub data: Vec<Data>,
    /// The bodies of the functions the module defines itself.
    pub code: Vec<Rc<FuncCode>>,
    pub custom: Vec<(String, Vec<u8>)>,
    pub imported_funcs: u32,
    pub imported_tables: u32,
    pub imported_memories: u32,
    pub imported_globals: u32,
    pub imported_tags: u32,
    /// The count the DataCount section announced.
    pub(crate) data_count: Option<u32>,
    /// Functions `ref.func` may name: those mentioned outside function bodies.
    pub(crate) declared: Vec<bool>,
    /// Iso-recursive canonical type ID for each type in `type_defs` (equal IDs = equivalent types).
    pub(crate) canon_ids: Vec<u32>,
}

impl Module {
    /// Decode and validate a module.
    pub fn new(bytes: &[u8]) -> Result<Module, Error> {
        decode(bytes)
    }
    pub fn func_type_at(&self, idx: u32) -> Option<&FuncType> {
        match &self.type_defs.get(idx as usize)?.comp {
            CompositeType::Func(f) => Some(f),
            _ => None,
        }
    }
    pub fn array_type_at(&self, idx: u32) -> Option<FieldType> {
        match &self.type_defs.get(idx as usize)?.comp {
            CompositeType::Array(f) => Some(*f),
            _ => None,
        }
    }
    pub fn struct_type_at(&self, idx: u32) -> Option<&[FieldType]> {
        match &self.type_defs.get(idx as usize)?.comp {
            CompositeType::Struct(fields) => Some(fields),
            _ => None,
        }
    }
    pub fn func_type(&self, func: u32) -> &FuncType {
        self.func_type_at(self.funcs[func as usize]).expect("validated function type")
    }
    /// The top abstract heap type of `ht`'s hierarchy (`any`, `func`, `extern`, or `exn`).
    pub fn top_heap_type(&self, ht: HeapType) -> HeapType {
        match ht {
            HeapType::Func | HeapType::NoFunc => HeapType::Func,
            HeapType::Extern | HeapType::NoExtern => HeapType::Extern,
            HeapType::Exn | HeapType::NoExn => HeapType::Exn,
            HeapType::Any | HeapType::Eq | HeapType::I31 | HeapType::Struct | HeapType::Array | HeapType::None => HeapType::Any,
            HeapType::Concrete(idx) => match self.type_defs.get(idx as usize).map(|d| &d.comp) {
                Some(CompositeType::Func(_)) => HeapType::Func,
                _ => HeapType::Any,
            },
        }
    }
    /// Whether `got` is a subtype of `want` in this module's type space.
    pub fn is_subtype(&self, got: ValType, want: ValType) -> bool {
        val_subtype_defs(&self.type_defs, &self.canon_ids, got, want)
    }
    pub fn heap_subtype(&self, got: HeapType, want: HeapType) -> bool {
        heap_subtype_defs(&self.type_defs, &self.canon_ids, got, want)
    }
}

/// Largest memory an implementation can give, in 64 KiB pages.
pub const MAX_PAGES: u32 = 65536;

pub(crate) struct Reader<'a> {
    pub data: &'a [u8],
    pub pos: usize,
    /// Where `data` ends for the part being read (a section or a body).
    pub end: usize,
}

impl<'a> Reader<'a> {
    pub fn err<T>(&self, message: impl Into<String>) -> Res<T> {
        Err(Error { message: message.into(), offset: self.pos })
    }
    pub fn byte(&mut self) -> Res<u8> {
        if self.pos >= self.end {
            return self.err("unexpected end");
        }
        self.pos += 1;
        Ok(self.data[self.pos - 1])
    }
    pub fn peek(&self) -> Option<u8> {
        (self.pos < self.end).then(|| self.data[self.pos])
    }
    pub fn bytes(&mut self, n: usize) -> Res<&'a [u8]> {
        if n > self.end - self.pos {
            return self.err("unexpected end");
        }
        self.pos += n;
        Ok(&self.data[self.pos - n..self.pos])
    }
    /// An unsigned LEB128 integer of at most `bits` bits.
    pub fn unsigned(&mut self, bits: u32) -> Res<u64> {
        let mut result = 0u64;
        let mut shift = 0;
        loop {
            let b = self.byte()?;
            if shift + 7 > bits && (b & 0x7f) >> (bits - shift) != 0 {
                return self.err("integer too large");
            }
            result |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Ok(result);
            }
            shift += 7;
            if shift >= bits {
                return self.err("integer representation too long");
            }
        }
    }
    /// A signed LEB128 integer of at most `bits` bits.
    fn signed(&mut self, bits: u32) -> Res<i64> {
        let mut result = 0i64;
        let mut shift = 0;
        loop {
            let b = self.byte()?;
            if shift + 7 > bits {
                // The last byte: its unused bits must repeat the sign bit.
                let used = bits - shift;
                let rest = (b & 0x7f) >> (used - 1);
                if rest != 0 && rest != (0x7f >> (used - 1)) {
                    return self.err("integer too large");
                }
            }
            result |= i64::from(b & 0x7f) << shift;
            shift += 7;
            if b & 0x80 == 0 {
                if shift < 64 && b & 0x40 != 0 {
                    result |= -1i64 << shift;
                }
                return Ok(result);
            }
            if shift >= bits {
                return self.err("integer representation too long");
            }
        }
    }
    pub fn u32(&mut self) -> Res<u32> {
        Ok(self.unsigned(32)? as u32)
    }
    pub fn s32(&mut self) -> Res<i32> {
        Ok(self.signed(32)? as i32)
    }
    pub fn s33(&mut self) -> Res<i64> {
        self.signed(33)
    }
    pub fn s64(&mut self) -> Res<i64> {
        self.signed(64)
    }
    pub fn f32_bits(&mut self) -> Res<u32> {
        Ok(u32::from_le_bytes(self.bytes(4)?.try_into().unwrap()))
    }
    pub fn f64_bits(&mut self) -> Res<u64> {
        Ok(u64::from_le_bytes(self.bytes(8)?.try_into().unwrap()))
    }
    pub fn name(&mut self) -> Res<String> {
        let n = self.u32()? as usize;
        let at = self.pos;
        match std::str::from_utf8(self.bytes(n)?) {
            Ok(s) => Ok(s.to_string()),
            Err(_) => Err(Error { message: "malformed UTF-8 encoding".into(), offset: at }),
        }
    }
    pub fn val_type(&mut self) -> Res<ValType> {
        let b = self.byte()?;
        match val_type(b) {
            Some(t) => Ok(t),
            None if b == 0x63 => self.ref_type_with(true),
            None if b == 0x64 => self.ref_type_with(false),
            None => self.err(format!("malformed value type 0x{b:02x}")),
        }
    }
    pub fn val_type_checked(&mut self, type_count: usize) -> Res<ValType> {
        let t = self.val_type()?;
        if !val_type_in_bounds(t, type_count) {
            return self.err("unknown type");
        }
        Ok(t)
    }
    /// `ref [null] ht` for an abstract or concrete heap type.
    fn ref_type_with(&mut self, nullable: bool) -> Res<ValType> {
        let ht = self.heap_type()?;
        Ok(ValType::make_ref(nullable, ht))
    }
    fn heap_type(&mut self) -> Res<HeapType> {
        let at = self.pos;
        match self.s33()? {
            n if n >= 0 => {
                let idx = u32::try_from(n).map_err(|_| Error { message: "malformed heap type".into(), offset: at })?;
                Ok(HeapType::Concrete(idx))
            }
            n if n >= -0x40 => HeapType::from_abs_byte((n + 0x80) as u8).ok_or_else(|| Error { message: "malformed heap type".into(), offset: at }),
            _ => Err(Error { message: "malformed heap type".into(), offset: at }),
        }
    }
    pub fn ref_type(&mut self, type_count: usize) -> Res<ValType> {
        match self.val_type_checked(type_count)? {
            t if t.is_ref() => Ok(t),
            _ => self.err("malformed reference type"),
        }
    }
    /// The count of a vector, checked against what is left to read (each
    /// item takes at least one byte), so that it is safe to reserve.
    pub fn count(&mut self) -> Res<usize> {
        let n = self.u32()? as usize;
        if n > self.end - self.pos {
            return self.err("unexpected end");
        }
        Ok(n)
    }
    /// Limits; `memory` says whose: memories may be shared, and their
    /// sizes count pages.
    fn limits(&mut self, memory: bool) -> Res<Limits> {
        let flags = self.byte()?;
        let (has_max, shared, idx64) = (flags & 1 != 0, flags & 2 != 0, flags & 4 != 0);
        if flags > 7 || (shared && !memory) {
            return self.err("malformed limits flags");
        }
        let read = |r: &mut Self| if idx64 { r.unsigned(64) } else { r.unsigned(32) };
        let min = read(self)?;
        let max = if has_max { Some(read(self)?) } else { None };
        let (bound, what) = match (memory, idx64) {
            (true, false) => (u64::from(MAX_PAGES), "memory size must be at most 65536 pages (4GiB)"),
            (true, true) => (1 << 48, "memory size must be at most 2^48 pages"),
            (false, false) => (u64::from(u32::MAX), "table size must be at most 2^32-1"),
            (false, true) => (u64::MAX, "table size"),
        };
        if min > bound || max.is_some_and(|m| m > bound) {
            return self.err(what);
        }
        if max.is_some_and(|m| m < min) {
            return self.err("size minimum must not be greater than maximum");
        }
        if shared && max.is_none() {
            return self.err("shared memory must have maximum");
        }
        let clamp = |n: u64| u32::try_from(n).unwrap_or(u32::MAX);
        Ok(Limits { min: clamp(min), max: max.map(clamp), idx64, shared })
    }
    /// The heap type of `ref.null` or GC casts: an abstract or concrete heap type, bounds-checked.
    pub fn heap_type_checked(&mut self, type_count: usize) -> Res<HeapType> {
        let at = self.pos;
        let ht = self.heap_type()?;
        if let HeapType::Concrete(idx) = ht
            && idx as usize >= type_count
        {
            return Err(Error { message: format!("unknown type {idx}"), offset: at });
        }
        Ok(ht)
    }
    /// The heap type of `ref.null`: an abstract or concrete heap type.
    pub fn ref_type_heap(&mut self, type_count: usize) -> Res<ValType> {
        let ht = self.heap_type_checked(type_count)?;
        Ok(ValType::make_ref(true, ht))
    }
    fn table_type(&mut self, type_count: usize) -> Res<TableType> {
        let elem = self.ref_type(type_count)?;
        let limits = self.limits(false)?;
        Ok(TableType { elem, limits })
    }
    fn global_type(&mut self, type_count: usize) -> Res<GlobalType> {
        let ty = self.val_type_checked(type_count)?;
        let mutable = match self.byte()? {
            0 => false,
            1 => true,
            _ => return self.err("malformed mutability"),
        };
        Ok(GlobalType { ty, mutable })
    }
    fn storage_type(&mut self) -> Res<StorageType> {
        match self.peek() {
            Some(0x78) => {
                self.pos += 1;
                Ok(StorageType::I8)
            }
            Some(0x77) => {
                self.pos += 1;
                Ok(StorageType::I16)
            }
            _ => Ok(StorageType::Val(self.val_type()?)),
        }
    }
    fn field_type(&mut self) -> Res<FieldType> {
        let storage = self.storage_type()?;
        let mutable = match self.byte()? {
            0 => false,
            1 => true,
            _ => return self.err("malformed mutability"),
        };
        Ok(FieldType { storage, mutable })
    }
}

fn val_type_in_bounds(t: ValType, limit: usize) -> bool {
    match t {
        ValType::Ref { heap: HeapType::Concrete(idx), .. } => (idx as usize) < limit,
        _ => true,
    }
}

fn decode_composite(r: &mut Reader) -> Res<CompositeType> {
    match r.byte()? {
        0x60 => {
            let mut params = Vec::new();
            for _ in 0..r.count()? {
                params.push(r.val_type()?);
            }
            let mut results = Vec::new();
            for _ in 0..r.count()? {
                results.push(r.val_type()?);
            }
            Ok(CompositeType::Func(FuncType { params, results }))
        }
        0x5e => Ok(CompositeType::Array(r.field_type()?)),
        0x5f => {
            let n = r.count()?;
            let mut fields = Vec::with_capacity(n);
            for _ in 0..n {
                fields.push(r.field_type()?);
            }
            Ok(CompositeType::Struct(fields))
        }
        _ => r.err("malformed composite type"),
    }
}

fn decode_subtype(r: &mut Reader) -> Res<TypeDef> {
    match r.peek() {
        Some(0x4f | 0x50) => {
            let tag = r.byte()?;
            let is_final = tag == 0x4f;
            let n = r.count()?;
            if n > 1 {
                return r.err("multiple supertypes are not supported");
            }
            let super_type = if n == 1 { Some(r.u32()?) } else { None };
            let comp = decode_composite(r)?;
            Ok(TypeDef { comp, is_final, super_type, rec_len: 1, rec_idx: 0 })
        }
        _ => {
            let comp = decode_composite(r)?;
            Ok(TypeDef { comp, is_final: true, super_type: None, rec_len: 1, rec_idx: 0 })
        }
    }
}

const REC_LOCAL_BIT: u32 = 1u32 << 31;

#[derive(Clone, PartialEq, Eq, Hash)]
struct ModuleCanonEntry {
    comp: CompositeType,
    is_final: bool,
    super_type: Option<u32>,
}

fn canon_idx_in_group(idx: u32, start: usize, canon_ids: &[u32]) -> u32 {
    if (idx as usize) >= start {
        REC_LOCAL_BIT | (idx - start as u32)
    } else {
        canon_ids[idx as usize]
    }
}

fn canon_val_in_group(t: ValType, start: usize, canon_ids: &[u32]) -> ValType {
    match t {
        ValType::Ref { nullable, heap: HeapType::Concrete(idx) } => ValType::Ref {
            nullable,
            heap: HeapType::Concrete(canon_idx_in_group(idx, start, canon_ids)),
        },
        other => other,
    }
}

fn canon_field_in_group(f: FieldType, start: usize, canon_ids: &[u32]) -> FieldType {
    let storage = match f.storage {
        StorageType::Val(t) => StorageType::Val(canon_val_in_group(t, start, canon_ids)),
        other => other,
    };
    FieldType { storage, mutable: f.mutable }
}

fn intern_module_rec_group(defs: &[TypeDef], start: usize, canon_ids: &mut Vec<u32>, groups: &mut HashMap<Vec<ModuleCanonEntry>, u32>) {
    let end = defs.len();
    if start == end {
        return;
    }
    let key: Vec<ModuleCanonEntry> = defs[start..end]
        .iter()
        .map(|td| {
            let comp = match &td.comp {
                CompositeType::Func(f) => CompositeType::Func(FuncType {
                    params: f.params.iter().map(|&t| canon_val_in_group(t, start, canon_ids)).collect(),
                    results: f.results.iter().map(|&t| canon_val_in_group(t, start, canon_ids)).collect(),
                }),
                CompositeType::Array(f) => CompositeType::Array(canon_field_in_group(*f, start, canon_ids)),
                CompositeType::Struct(fs) => CompositeType::Struct(fs.iter().map(|&f| canon_field_in_group(f, start, canon_ids)).collect()),
            };
            let super_type = td.super_type.map(|s| canon_idx_in_group(s, start, canon_ids));
            ModuleCanonEntry { comp, is_final: td.is_final, super_type }
        })
        .collect();
    let base = *groups.entry(key).or_insert(start as u32);
    for i in 0..(end - start) {
        canon_ids.push(base + i as u32);
    }
}

fn canon_id_of(canon_ids: &[u32], idx: u32) -> u32 {
    canon_ids.get(idx as usize).copied().unwrap_or(idx)
}

fn heap_subtype_defs(defs: &[TypeDef], canon_ids: &[u32], got: HeapType, want: HeapType) -> bool {
    if got == want {
        return true;
    }
    match (got, want) {
        (HeapType::Concrete(mut g), HeapType::Concrete(w)) => {
            let want_c = canon_id_of(canon_ids, w);
            if canon_id_of(canon_ids, g) == want_c {
                return true;
            }
            while let Some(sup) = defs.get(g as usize).and_then(|d| d.super_type) {
                if sup == w || canon_id_of(canon_ids, sup) == want_c {
                    return true;
                }
                g = sup;
            }
            false
        }
        (HeapType::Concrete(g), HeapType::Func) => matches!(defs.get(g as usize).map(|d| &d.comp), Some(CompositeType::Func(_))),
        (HeapType::Concrete(g), HeapType::Array) => matches!(defs.get(g as usize).map(|d| &d.comp), Some(CompositeType::Array(_))),
        (HeapType::Concrete(g), HeapType::Struct) => matches!(defs.get(g as usize).map(|d| &d.comp), Some(CompositeType::Struct(_))),
        (HeapType::Concrete(g), HeapType::Eq | HeapType::Any) => {
            matches!(defs.get(g as usize).map(|d| &d.comp), Some(CompositeType::Array(_) | CompositeType::Struct(_)))
        }
        (HeapType::Array | HeapType::Struct | HeapType::I31, HeapType::Eq | HeapType::Any) => true,
        (HeapType::Eq, HeapType::Any) => true,
        (HeapType::None, HeapType::Any | HeapType::Eq | HeapType::I31 | HeapType::Struct | HeapType::Array) => true,
        (HeapType::None, HeapType::Concrete(w)) => {
            matches!(defs.get(w as usize).map(|d| &d.comp), Some(CompositeType::Array(_) | CompositeType::Struct(_)))
        }
        (HeapType::NoFunc, HeapType::Func) => true,
        (HeapType::NoFunc, HeapType::Concrete(w)) => matches!(defs.get(w as usize).map(|d| &d.comp), Some(CompositeType::Func(_))),
        (HeapType::NoExtern, HeapType::Extern) => true,
        (HeapType::NoExn, HeapType::Exn) => true,
        _ => false,
    }
}

fn val_subtype_defs(defs: &[TypeDef], canon_ids: &[u32], got: ValType, want: ValType) -> bool {
    if got == want {
        return true;
    }
    let (Some((gn, gh)), Some((wn, wh))) = (got.as_ref(), want.as_ref()) else {
        return false;
    };
    if gn && !wn {
        return false;
    }
    heap_subtype_defs(defs, canon_ids, gh, wh)
}

fn field_subtype_defs(defs: &[TypeDef], canon_ids: &[u32], sub: FieldType, sup: FieldType) -> bool {
    if sub.mutable != sup.mutable {
        return false;
    }
    if sub.mutable {
        return match (sub.storage, sup.storage) {
            (StorageType::Val(a), StorageType::Val(b)) => val_subtype_defs(defs, canon_ids, a, b) && val_subtype_defs(defs, canon_ids, b, a),
            (a, b) => a == b,
        };
    }
    match (sub.storage, sup.storage) {
        (StorageType::Val(a), StorageType::Val(b)) => val_subtype_defs(defs, canon_ids, a, b),
        (a, b) => a == b,
    }
}

fn validate_type_group(defs: &[TypeDef], canon_ids: &[u32], start: usize) -> Result<(), String> {
    let end = defs.len();
    for (offset, d) in defs[start..end].iter().enumerate() {
        let cur_idx = start + offset;
        match &d.comp {
            CompositeType::Func(f) => {
                if !f.params.iter().chain(&f.results).all(|&t| val_type_in_bounds(t, end)) {
                    return Err("unknown type".into());
                }
            }
            CompositeType::Array(f) => {
                if let StorageType::Val(t) = f.storage
                    && !val_type_in_bounds(t, end)
                {
                    return Err("unknown type".into());
                }
            }
            CompositeType::Struct(fields) => {
                for f in fields {
                    if let StorageType::Val(t) = f.storage
                        && !val_type_in_bounds(t, end)
                    {
                        return Err("unknown type".into());
                    }
                }
            }
        }
        if let Some(sup) = d.super_type {
            if sup as usize >= cur_idx {
                return Err(format!("invalid supertype index {sup}"));
            }
            let sdef = &defs[sup as usize];
            if sdef.is_final {
                return Err("sub type cannot extend final type".into());
            }
            match (&d.comp, &sdef.comp) {
                (CompositeType::Func(sub_f), CompositeType::Func(sup_f)) => {
                    if sub_f.params.len() != sup_f.params.len()
                        || sub_f.results.len() != sup_f.results.len()
                        || !sup_f.params.iter().zip(&sub_f.params).all(|(&sp, &bp)| val_subtype_defs(defs, canon_ids, sp, bp))
                        || !sub_f.results.iter().zip(&sup_f.results).all(|(&br, &sr)| val_subtype_defs(defs, canon_ids, br, sr))
                    {
                        return Err("sub type does not match super type".into());
                    }
                }
                (CompositeType::Array(sub_a), CompositeType::Array(sup_a)) => {
                    if !field_subtype_defs(defs, canon_ids, *sub_a, *sup_a) {
                        return Err("sub type does not match super type".into());
                    }
                }
                (CompositeType::Struct(sub_s), CompositeType::Struct(sup_s)) => {
                    if sub_s.len() < sup_s.len()
                        || !sub_s.iter().zip(sup_s).all(|(&sub_f, &sup_f)| field_subtype_defs(defs, canon_ids, sub_f, sup_f))
                    {
                        return Err("sub type does not match super type".into());
                    }
                }
                _ => return Err("sub type mismatch".into()),
            }
        }
    }
    Ok(())
}

pub(crate) fn val_type(b: u8) -> Option<ValType> {
    Some(match b {
        0x7f => ValType::I32,
        0x7e => ValType::I64,
        0x7d => ValType::F32,
        0x7c => ValType::F64,
        0x7b => ValType::V128,
        0x70 => ValType::FuncRef,
        0x6f => ValType::ExternRef,
        0x69 => ValType::ExnRef,
        0x6a..=0x6e | 0x71..=0x74 => ValType::GcRef(b),
        _ => return None,
    })
}

/// A constant expression of type `want`, closed by `end`. `globals` is
/// how many globals it may read (those before the one it initialises).
fn const_expr(r: &mut Reader, m: &mut Module, want: ValType, globals: usize) -> Res<ConstExpr> {
    use ValType::{I32, I64};
    let mut ops = Vec::new();
    let mut types: Vec<ValType> = Vec::new();
    loop {
        let op = r.byte()?;
        let (o, ty) = match op {
            0x0b => break,
            0x41 => (ConstOp::Value(r.s32()? as u32 as u64), I32),
            0x42 => (ConstOp::Value(r.s64()? as u64), I64),
            0x43 => (ConstOp::Value(u64::from(r.f32_bits()?)), ValType::F32),
            0x44 => (ConstOp::Value(r.f64_bits()?), ValType::F64),
            0x23 => {
                let i = r.u32()?;
                if i as usize >= globals {
                    return r.err(format!("unknown global {i}"));
                }
                let g = m.globals[i as usize];
                if g.mutable {
                    return r.err("constant expression required: the global is mutable");
                }
                (ConstOp::GlobalGet(i), g.ty)
            }
            0xd0 => {
                let t = r.ref_type_heap(m.type_defs.len())?;
                (ConstOp::Value(0), t)
            }
            0xd2 => {
                let i = r.u32()?;
                if i as usize >= m.funcs.len() {
                    return r.err(format!("unknown function {i}"));
                }
                m.declared[i as usize] = true;
                (ConstOp::RefFunc(i), ValType::make_ref(false, HeapType::Concrete(m.funcs[i as usize])))
            }
            0x6a | 0x6b | 0x6c | 0x7c | 0x7d | 0x7e => {
                let t = if op < 0x70 { I32 } else { I64 };
                for _ in 0..2 {
                    if types.pop() != Some(t) {
                        return r.err("type mismatch in a constant expression");
                    }
                }
                let o = match op {
                    0x6a => ConstOp::I32Add,
                    0x6b => ConstOp::I32Sub,
                    0x6c => ConstOp::I32Mul,
                    0x7c => ConstOp::I64Add,
                    0x7d => ConstOp::I64Sub,
                    _ => ConstOp::I64Mul,
                };
                (o, t)
            }
            0xfb => {
                let gcop = r.u32()?;
                match gcop {
                    0x00 => {
                        let ty = r.u32()?;
                        let Some(fields) = m.struct_type_at(ty).map(|fs| fs.to_vec()) else {
                            return r.err(format!("type {ty} is not a struct type"));
                        };
                        for f in fields.iter().rev() {
                            let want_f = f.storage.unpacked();
                            if !types.pop().is_some_and(|g| m.is_subtype(g, want_f)) {
                                return r.err("type mismatch in a constant expression");
                            }
                        }
                        (ConstOp::StructNew(ty), ValType::make_ref(false, HeapType::Concrete(ty)))
                    }
                    0x01 => {
                        let ty = r.u32()?;
                        let Some(fields) = m.struct_type_at(ty) else {
                            return r.err(format!("type {ty} is not a struct type"));
                        };
                        if !fields.iter().all(|f| f.storage.defaultable()) {
                            return r.err("struct field is not defaultable");
                        }
                        (ConstOp::StructNewDefault(ty), ValType::make_ref(false, HeapType::Concrete(ty)))
                    }
                    0x06 => {
                        let ty = r.u32()?;
                        let Some(field) = m.array_type_at(ty) else {
                            return r.err(format!("type {ty} is not an array type"));
                        };
                        if types.pop() != Some(I32) || !types.pop().is_some_and(|g| m.is_subtype(g, field.storage.unpacked())) {
                            return r.err("type mismatch in a constant expression");
                        }
                        (ConstOp::ArrayNew(ty), ValType::make_ref(false, HeapType::Concrete(ty)))
                    }
                    0x07 => {
                        let ty = r.u32()?;
                        let Some(field) = m.array_type_at(ty) else {
                            return r.err(format!("type {ty} is not an array type"));
                        };
                        if !field.storage.defaultable() {
                            return r.err("array element type is not defaultable");
                        }
                        if types.pop() != Some(I32) {
                            return r.err("type mismatch in a constant expression");
                        }
                        (ConstOp::ArrayNewDefault(ty), ValType::make_ref(false, HeapType::Concrete(ty)))
                    }
                    0x08 => {
                        let ty = r.u32()?;
                        let n = r.u32()?;
                        let Some(field) = m.array_type_at(ty) else {
                            return r.err(format!("type {ty} is not an array type"));
                        };
                        let elem_ty = field.storage.unpacked();
                        for _ in 0..n {
                            if !types.pop().is_some_and(|g| m.is_subtype(g, elem_ty)) {
                                return r.err("type mismatch in a constant expression");
                            }
                        }
                        (ConstOp::ArrayNewFixed(ty, n), ValType::make_ref(false, HeapType::Concrete(ty)))
                    }
                    0x1a => {
                        if !types.pop().is_some_and(|g| m.is_subtype(g, ValType::ExternRef)) {
                            return r.err("type mismatch in a constant expression");
                        }
                        (ConstOp::AnyConvertExtern, ValType::GcRef(0x6e))
                    }
                    0x1b => {
                        if !types.pop().is_some_and(|g| m.is_subtype(g, ValType::GcRef(0x6e))) {
                            return r.err("type mismatch in a constant expression");
                        }
                        (ConstOp::ExternConvertAny, ValType::ExternRef)
                    }
                    0x1c => {
                        if types.pop() != Some(I32) {
                            return r.err("type mismatch in a constant expression");
                        }
                        (ConstOp::RefI31, ValType::make_ref(false, HeapType::I31))
                    }
                    _ => return r.err("constant expression required"),
                }
            }
            0xfd => {
                if r.u32()? != 12 {
                    return r.err("constant expression required");
                }
                let b = r.bytes(16)?;
                (ConstOp::V128(u128::from_le_bytes(b.try_into().expect("16 bytes"))), ValType::V128)
            }
            _ => return r.err("constant expression required"),
        };
        ops.push(o);
        types.push(ty);
    }
    if types.len() != 1 || !m.is_subtype(types[0], want) {
        let found = types.iter().map(|t| t.name()).collect::<Vec<_>>().join(" ");
        return r.err(format!("type mismatch: the constant expression is [{found}], expected {}", want.name()));
    }
    Ok(ConstExpr(ops))
}

fn decode(bytes: &[u8]) -> Res<Module> {
    let mut r = Reader { data: bytes, pos: 0, end: bytes.len() };
    if bytes.len() < 4 || &bytes[..4] != b"\0asm" {
        return r.err("magic header not detected");
    }
    if bytes.len() < 8 || bytes[4..8] != [1, 0, 0, 0] {
        r.pos = 4;
        return r.err("unknown binary version");
    }
    r.pos = 8;
    let mut m = Module::default();
    // The type indices of the functions the module defines (function section).
    let mut defined: Vec<u32> = Vec::new();
    let mut last = 0u8;
    let mut code_seen = false;
    // Sections come in this order: Tag (13) between Memory and Global,
    // DataCount (12) between Element and Code.
    let order = |id: u8| match id {
        13 => 6,
        6..=9 => id + 1,
        12 => 11,
        10 => 12,
        11 => 13,
        n => n,
    };
    while r.pos < bytes.len() {
        r.end = bytes.len();
        let id = r.byte()?;
        let size = r.u32()? as usize;
        if size > bytes.len() - r.pos {
            return r.err("section size out of bounds");
        }
        let section_end = r.pos + size;
        r.end = section_end;
        if id != 0 {
            if id > 13 {
                return r.err(format!("malformed section id {id}"));
            }
            if order(id) <= last {
                return r.err("unexpected content after last section (sections out of order)");
            }
            last = order(id);
        }
        match id {
            0 => {
                let name = r.name()?;
                let rest = r.bytes(section_end - r.pos)?;
                m.custom.push((name, rest.to_vec()));
            }
            1 => {
                let mut rec_groups: HashMap<Vec<ModuleCanonEntry>, u32> = HashMap::new();
                for _ in 0..r.count()? {
                    let start = m.type_defs.len();
                    if r.peek() == Some(0x4e) {
                        r.pos += 1;
                        let n = r.count()?;
                        for idx in 0..n {
                            let mut td = decode_subtype(&mut r)?;
                            td.rec_len = n as u32;
                            td.rec_idx = idx as u32;
                            m.type_defs.push(td);
                        }
                    } else {
                        m.type_defs.push(decode_subtype(&mut r)?);
                    }
                    if let Err(msg) = validate_type_group(&m.type_defs, &m.canon_ids, start) {
                        return r.err(msg);
                    }
                    intern_module_rec_group(&m.type_defs, start, &mut m.canon_ids, &mut rec_groups);
                }
            }
            2 => {
                let tc = m.type_defs.len();
                for _ in 0..r.count()? {
                    let module = r.name()?;
                    let name = r.name()?;
                    let desc = match r.byte()? {
                        0 => {
                            let t = r.u32()?;
                            if t as usize >= m.type_defs.len() {
                                return r.err(format!("unknown type {t}"));
                            }
                            if m.func_type_at(t).is_none() {
                                return r.err(format!("type {t} is not a function type"));
                            }
                            m.funcs.push(t);
                            m.imported_funcs += 1;
                            ImportDesc::Func(t)
                        }
                        1 => {
                            let t = r.table_type(tc)?;
                            m.tables.push(t);
                            m.imported_tables += 1;
                            ImportDesc::Table(t)
                        }
                        2 => {
                            let l = r.limits(true)?;
                            m.memories.push(l);
                            m.imported_memories += 1;
                            ImportDesc::Memory(l)
                        }
                        3 => {
                            let g = r.global_type(tc)?;
                            m.globals.push(g);
                            m.imported_globals += 1;
                            ImportDesc::Global(g)
                        }
                        4 => {
                            let t = tag_type(&mut r, &m)?;
                            m.tags.push(t);
                            m.imported_tags += 1;
                            ImportDesc::Tag(t)
                        }
                        _ => return r.err("malformed import kind"),
                    };
                    m.imports.push(Import { module, name, desc });
                }
            }
            3 => {
                for _ in 0..r.count()? {
                    let t = r.u32()?;
                    if t as usize >= m.type_defs.len() {
                        return r.err(format!("unknown type {t}"));
                    }
                    if m.func_type_at(t).is_none() {
                        return r.err(format!("type {t} is not a function type"));
                    }
                    defined.push(t);
                }
            }
            4 => {
                reserve_funcs(&mut m, &mut defined);
                let tc = m.type_defs.len();
                for _ in 0..r.count()? {
                    // 0x40 0x00: a table type with an initial value.
                    let init = r.peek() == Some(0x40);
                    if init {
                        r.pos += 1;
                        if r.byte()? != 0 {
                            return r.err("malformed table");
                        }
                    }
                    let t = r.table_type(tc)?;
                    if !init && !t.elem.defaultable() {
                        return r.err("table with non-defaultable element type requires initializer");
                    }
                    m.tables.push(t);
                    let e = if init {
                        let n = m.globals.len();
                        Some(const_expr(&mut r, &mut m, t.elem, n)?)
                    } else {
                        None
                    };
                    m.table_inits.push(e);
                }
            }
            5 => {
                for _ in 0..r.count()? {
                    let l = r.limits(true)?;
                    m.memories.push(l);
                }
            }
            13 => {
                for _ in 0..r.count()? {
                    let t = tag_type(&mut r, &m)?;
                    m.tags.push(t);
                }
            }
            6 => {
                // Constant expressions may name any function; see below.
                reserve_funcs(&mut m, &mut defined);
                let tc = m.type_defs.len();
                for _ in 0..r.count()? {
                    let ty = r.global_type(tc)?;
                    let n = m.globals.len();
                    let init = const_expr(&mut r, &mut m, ty.ty, n)?;
                    m.globals.push(ty);
                    m.global_inits.push(init);
                }
            }
            7 => {
                reserve_funcs(&mut m, &mut defined);
                for _ in 0..r.count()? {
                    let name = r.name()?;
                    if m.exports.iter().any(|e| e.name == name) {
                        return r.err(format!("duplicate export name \"{name}\""));
                    }
                    let kind = match r.byte()? {
                        0 => ExternKind::Func,
                        1 => ExternKind::Table,
                        2 => ExternKind::Memory,
                        3 => ExternKind::Global,
                        4 => ExternKind::Tag,
                        _ => return r.err("malformed export kind"),
                    };
                    let index = r.u32()?;
                    let space = match kind {
                        ExternKind::Func => m.funcs.len(),
                        ExternKind::Table => m.tables.len(),
                        ExternKind::Memory => m.memories.len(),
                        ExternKind::Global => m.globals.len(),
                        ExternKind::Tag => m.tags.len(),
                    };
                    if index as usize >= space {
                        return r.err(format!("unknown {} {index}", kind.name()));
                    }
                    if kind == ExternKind::Func {
                        m.declared[index as usize] = true;
                    }
                    m.exports.push(Export { name, kind, index });
                }
            }
            8 => {
                reserve_funcs(&mut m, &mut defined);
                let f = r.u32()?;
                if f as usize >= m.funcs.len() {
                    return r.err(format!("unknown function {f}"));
                }
                let t = m.func_type(f);
                if !t.params.is_empty() || !t.results.is_empty() {
                    return r.err("the start function must take and return nothing");
                }
                m.start = Some(f);
            }
            9 => {
                reserve_funcs(&mut m, &mut defined);
                for _ in 0..r.count()? {
                    let e = element(&mut r, &mut m)?;
                    m.elements.push(e);
                }
            }
            12 => m.data_count = Some(r.u32()?),
            10 => {
                reserve_funcs(&mut m, &mut defined);
                code_seen = true;
                let n = r.count()?;
                if n != m.funcs.len() - m.imported_funcs as usize {
                    return r.err("function and code section have inconsistent lengths");
                }
                for i in 0..n {
                    let size = r.u32()? as usize;
                    if size > section_end - r.pos {
                        return r.err("unexpected end of section or function");
                    }
                    let body_end = r.pos + size;
                    r.end = body_end;
                    let func = m.imported_funcs + i as u32;
                    let code = compile::function(&mut r, &m, func)?;
                    if r.pos != body_end {
                        return r.err("section size mismatch: bytes after the end of a function body");
                    }
                    r.end = section_end;
                    m.code.push(Rc::new(code));
                }
            }
            11 => {
                reserve_funcs(&mut m, &mut defined);
                let n = r.count()?;
                if m.data_count.is_some_and(|c| c as usize != n) {
                    return r.err("data count and data section have inconsistent lengths");
                }
                for _ in 0..n {
                    let flag = r.u32()?;
                    let mode = match flag {
                        0 | 2 => {
                            let index = if flag == 2 { r.u32()? } else { 0 };
                            if index as usize >= m.memories.len() {
                                return r.err(format!("unknown memory {index}"));
                            }
                            let (t, n) = (m.memories[index as usize].addr_type(), m.globals.len());
                            SegmentMode::Active { index, offset: const_expr(&mut r, &mut m, t, n)? }
                        }
                        1 => SegmentMode::Passive,
                        _ => return r.err("malformed data segment flag"),
                    };
                    let n = r.u32()? as usize;
                    let bytes = r.bytes(n)?.to_vec();
                    m.data.push(Data { bytes, mode });
                }
            }
            _ => unreachable!(),
        }
        if r.pos != section_end {
            return r.err("section size mismatch");
        }
    }
    reserve_funcs(&mut m, &mut defined);
    r.end = bytes.len();
    if !code_seen && m.funcs.len() > m.imported_funcs as usize {
        return r.err("function and code section have inconsistent lengths");
    }
    if m.data_count.is_some_and(|c| c as usize != m.data.len()) {
        return r.err("data count and data section have inconsistent lengths");
    }
    Ok(m)
}

/// A tag's type: an attribute (0, an exception) and a function type
/// without results.
fn tag_type(r: &mut Reader, m: &Module) -> Res<u32> {
    if r.byte()? != 0 {
        return r.err("malformed tag attribute");
    }
    let t = r.u32()?;
    if t as usize >= m.type_defs.len() {
        return r.err(format!("unknown type {t}"));
    }
    match m.func_type_at(t) {
        None => r.err(format!("type {t} is not a function type")),
        Some(ty) if !ty.results.is_empty() => r.err("non-empty tag result type"),
        Some(_) => Ok(t),
    }
}

/// Add the functions the module defines to the function index space, once
/// the import and function sections are behind us.
fn reserve_funcs(m: &mut Module, defined: &mut Vec<u32>) {
    m.funcs.append(defined);
    m.declared.resize(m.funcs.len(), false);
}

fn element(r: &mut Reader, m: &mut Module) -> Res<Element> {
    let flag = r.u32()?;
    if flag > 7 {
        return r.err("malformed element segment flag");
    }
    let exprs = flag & 4 != 0;
    let mut table = 0;
    let mut offset = None;
    if flag & 1 == 0 {
        if flag & 2 != 0 {
            table = r.u32()?;
        }
        if table as usize >= m.tables.len() {
            return r.err(format!("unknown table {table}"));
        }
        let (t, n) = (m.tables[table as usize].limits.addr_type(), m.globals.len());
        offset = Some(const_expr(r, m, t, n)?);
    }
    // Forms 0 and 4 leave the type out: funcref.
    let ty = if flag & 3 == 0 {
        ValType::FuncRef
    } else if exprs {
        r.ref_type(m.type_defs.len())?
    } else {
        if r.byte()? != 0 {
            return r.err("malformed element kind");
        }
        ValType::FuncRef
    };
    let mut items = Vec::new();
    for _ in 0..r.count()? {
        if exprs {
            let n = m.globals.len();
            items.push(const_expr(r, m, ty, n)?);
        } else {
            let f = r.u32()?;
            if f as usize >= m.funcs.len() {
                return r.err(format!("unknown function {f}"));
            }
            m.declared[f as usize] = true;
            items.push(ConstExpr(vec![ConstOp::RefFunc(f)]));
        }
    }
    let mode = match offset {
        Some(offset) => {
            if !m.is_subtype(ty, m.tables[table as usize].elem) {
                return r.err("type mismatch: the element segment and its table differ in type");
            }
            SegmentMode::Active { index: table, offset }
        }
        None if flag & 2 != 0 => SegmentMode::Declarative,
        None => SegmentMode::Passive,
    };
    Ok(Element { ty, items, mode })
}
