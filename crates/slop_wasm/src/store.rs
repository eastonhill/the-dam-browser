//! The store (core specification, 4.2.3): every function, table, memory
//! and global that exists, addressed by number, and the instances of
//! modules that share them. Nothing is freed before the store is dropped.

use crate::compile::FuncCode;
use crate::exec::{ExecResult, Suspended};
use crate::module::{CompositeType, ConstExpr, ConstOp, ExternKind, FieldType, FuncType, GlobalType, HeapType, ImportDesc, Limits, MAX_PAGES, Module, SegmentMode, StorageType, TableType, ValType};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub use slop_shmem::SharedMemory;

pub const PAGE: usize = 65536;
/// Most entries a table may have.
pub const MAX_TABLE: u32 = 10_000_000;
/// Bit marking a GC array handle inside a reference slot (non-zero, distinct from JS externrefs).
pub const GC_ARRAY_TAG: u64 = 1u64 << 62;
/// Bit marking a GC struct handle inside a reference slot.
pub const GC_STRUCT_TAG: u64 = 2u64 << 62;
/// Bit marking a GC i31ref value inside a reference slot.
pub const GC_I31_TAG: u64 = 3u64 << 62;
/// Mask for the 2-bit GC tag in the top of a reference slot.
pub const GC_TAG_MASK: u64 = 3u64 << 62;

/// Why execution stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trap {
    Unreachable,
    MemoryOutOfBounds,
    TableOutOfBounds,
    UndefinedElement,
    UninitializedElement,
    IndirectCallTypeMismatch,
    DivisionByZero,
    IntegerOverflow,
    InvalidConversion,
    StackExhausted,
    /// An atomic access at an address that is not a multiple of its size.
    UnalignedAtomic,
    /// `memory.atomic.wait` on a memory that is not shared.
    ExpectedSharedMemory,
    /// `memory.atomic.wait` where the agent may not block (a window's
    /// main thread).
    CannotWait,
    /// `throw_ref` of null or null GC reference dereference.
    NullReference,
    /// GC array index out of bounds.
    ArrayOutOfBounds,
    /// `ref.cast` failed at runtime.
    CastFailure,
    /// An exception (its address in the store) that nothing caught.
    Exception(u32),
    /// The embedder asked for execution to stop ([`Host::interrupted`]).
    Interrupted,
    /// A host function failed; the embedder knows why.
    Host,
    /// A suspending host function requested suspension (JSPI).
    Suspend,
}

impl Trap {
    pub fn message(self) -> &'static str {
        match self {
            Trap::Unreachable => "unreachable executed",
            Trap::MemoryOutOfBounds => "memory access out of bounds",
            Trap::TableOutOfBounds => "table index out of bounds",
            Trap::UndefinedElement => "undefined element: table index out of bounds",
            Trap::UninitializedElement => "null function or function signature mismatch: uninitialized element",
            Trap::IndirectCallTypeMismatch => "null function or function signature mismatch: indirect call type mismatch",
            Trap::DivisionByZero => "divide by zero",
            Trap::IntegerOverflow => "integer overflow",
            Trap::InvalidConversion => "invalid conversion to integer",
            Trap::StackExhausted => "call stack exhausted",
            Trap::UnalignedAtomic => "unaligned atomic",
            Trap::ExpectedSharedMemory => "expected shared memory",
            Trap::CannotWait => "Atomics.wait cannot be called in this context",
            Trap::NullReference => "null reference",
            Trap::ArrayOutOfBounds => "array index out of bounds",
            Trap::CastFailure => "cast failure",
            Trap::Exception(_) => "uncaught exception",
            Trap::Interrupted => "interrupted",
            Trap::Host => "host function failed",
            Trap::Suspend => "suspended",
        }
    }
}

impl std::fmt::Display for Trap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

/// The embedder's side of running code.
pub trait Host {
    /// Call host function `id` (see [`Store::new_host_func`]). `args` and
    /// `results` are slots of the types `ty` gives.
    fn call(&mut self, store: &mut Store, id: u32, ty: &FuncType, args: &[u64], results: &mut [u64]) -> Result<(), Trap>;
    /// Asked now and then while code runs: should it stop?
    fn interrupted(&mut self) -> bool {
        false
    }
    /// The agent's [[CanBlock]]: whether `memory.atomic.wait` may suspend
    /// this thread.
    fn can_block(&self) -> bool {
        true
    }
    /// A flag that, once set, ends a `memory.atomic.wait` in progress (the
    /// run is then interrupted).
    fn wait_interrupt(&self) -> Option<Arc<AtomicBool>> {
        None
    }
}

/// A host for modules that import no functions.
pub struct NoHost;

impl Host for NoHost {
    fn call(&mut self, _: &mut Store, _: u32, _: &FuncType, _: &[u64], _: &mut [u64]) -> Result<(), Trap> {
        Err(Trap::Host)
    }
}

/// Something a module imports or exports, by its address in the store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Extern {
    Func(u32),
    Table(u32),
    Memory(u32),
    Global(u32),
    Tag(u32),
}

impl Extern {
    pub fn kind(self) -> ExternKind {
        match self {
            Extern::Func(_) => ExternKind::Func,
            Extern::Table(_) => ExternKind::Table,
            Extern::Memory(_) => ExternKind::Memory,
            Extern::Global(_) => ExternKind::Global,
            Extern::Tag(_) => ExternKind::Tag,
        }
    }
}

/// Why a module could not be instantiated.
#[derive(Debug, Clone, PartialEq)]
pub enum InstantiateError {
    /// The imports do not fit.
    Link(String),
    /// A segment did not fit, or the start function trapped.
    Trap(Trap),
}

pub(crate) enum Func {
    Wasm { code: Rc<FuncCode>, inst: Rc<InstanceIndex> },
    Host { id: u32 },
}

pub(crate) struct FuncInst {
    pub ty: Rc<FuncType>,
    /// The type's number among all types of the store: equal types, equal numbers.
    pub type_id: u32,
    pub func: Func,
}

pub(crate) struct Memory {
    /// The bytes of an unshared memory.
    pub data: Vec<u8>,
    /// The block of a shared memory (the threads proposal): other agents'
    /// stores, on other threads, hold it too. `data` is then empty.
    pub shared: Option<Arc<SharedMemory>>,
    pub limits: Limits,
}

impl Memory {
    pub fn new(limits: Limits, page_limit: u32) -> Option<Memory> {
        let len = limits.min as usize * PAGE;
        if limits.shared {
            // The block never moves: address space up to the largest size
            // the memory may reach here is reserved now.
            let max = limits.max.unwrap_or(MAX_PAGES).min(page_limit) as usize * PAGE;
            let mem = SharedMemory::with_reserve(len, Some(limits.max.unwrap_or(MAX_PAGES) as usize * PAGE), max)?;
            Some(Memory { data: Vec::new(), shared: Some(mem), limits })
        } else {
            Some(Memory { data: vec![0; len], shared: None, limits })
        }
    }
    #[inline]
    pub fn len(&self) -> usize {
        match &self.shared {
            None => self.data.len(),
            Some(m) => m.len(),
        }
    }
    /// The bytes. For a shared memory this is a view of a block other
    /// threads write at the same time: the interpreter's plain loads and
    /// stores through it are the memory model's unordered accesses, and
    /// the atomic instructions go through the block's atomics instead.
    #[inline]
    pub fn bytes(&mut self) -> &mut [u8] {
        match &self.shared {
            None => &mut self.data,
            // SAFETY: the block is valid for `len` bytes for as long as it
            // lives (it never moves or shrinks), and `self` holds it.
            Some(m) => unsafe { std::slice::from_raw_parts_mut(m.as_ptr(), m.len()) },
        }
    }
}

pub(crate) struct Table {
    pub elems: Vec<u64>,
    pub ty: TableType,
}

pub(crate) struct GlobalInst {
    pub value: u64,
    /// The high half of a v128.
    pub hi: u64,
    pub ty: GlobalType,
}

pub(crate) struct TagInst {
    pub ty: Rc<FuncType>,
    #[allow(dead_code)]
    pub type_id: u32,
}

/// A GC array instance in the store.
pub struct ArrayInst {
    pub type_id: u32,
    pub elem: FieldType,
    pub elems: Vec<u64>,
    pub stride: usize,
}

impl ArrayInst {
    pub fn len(&self) -> usize {
        self.elems.len() / self.stride
    }
    pub fn is_empty(&self) -> bool {
        self.elems.is_empty()
    }
}

/// A GC struct instance in the store.
pub struct StructInst {
    pub type_id: u32,
    pub fields: Vec<u64>,
}

/// A thrown exception: its tag and payload (as slots).
pub(crate) struct ExnInst {
    pub tag: u32,
    pub values: Vec<u64>,
}

/// Where an instance's indices lead: fixed once it is made.
pub(crate) struct InstanceIndex {
    pub id: u32,
    pub module: Rc<Module>,
    pub types: Vec<u32>,
    pub funcs: Vec<u32>,
    pub tables: Vec<u32>,
    pub memories: Vec<u32>,
    pub globals: Vec<u32>,
    pub tags: Vec<u32>,
}

/// What changes in an instance: segments are dropped.
pub(crate) struct Instance {
    /// Element segments as slots; empty once dropped.
    pub elems: Vec<Rc<[u64]>>,
    pub data_dropped: Vec<bool>,
    pub exports: Vec<(String, Extern)>,
}

const REC_LOCAL_BIT: u32 = 1u32 << 31;

#[derive(Clone, PartialEq, Eq, Debug, Hash)]
struct CanonType {
    comp: CompositeType,
    is_final: bool,
    super_type: Option<u32>,
}

#[derive(Default)]
pub struct Store {
    pub(crate) funcs: Vec<FuncInst>,
    pub(crate) memories: Vec<Memory>,
    pub(crate) tables: Vec<Table>,
    pub(crate) globals: Vec<GlobalInst>,
    pub(crate) instances: Vec<Instance>,
    pub(crate) tags: Vec<TagInst>,
    pub(crate) exns: Vec<ExnInst>,
    pub(crate) arrays: Vec<ArrayInst>,
    pub(crate) structs: Vec<StructInst>,
    canon_types: Vec<CanonType>,
    rec_groups: HashMap<Vec<CanonType>, u32>,
    /// How many runs of the interpreter are inside one another.
    pub(crate) depth: u32,
    /// Most pages a memory may have (at most [`MAX_PAGES`]).
    page_limit: Option<u32>,
}

impl Store {
    pub fn new() -> Store {
        Store::default()
    }

    /// Refuse to make or grow memories beyond this many pages.
    pub fn set_page_limit(&mut self, pages: u32) {
        self.page_limit = Some(pages.min(MAX_PAGES));
    }
    fn page_limit(&self) -> u32 {
        self.page_limit.unwrap_or(MAX_PAGES)
    }

    fn intern_rec_group(&mut self, group: Vec<CanonType>) -> u32 {
        if let Some(&base) = self.rec_groups.get(&group) {
            return base;
        }
        let base = self.canon_types.len() as u32;
        self.rec_groups.insert(group.clone(), base);
        for ct in group {
            let resolved = resolve_rec_locals(ct, base);
            self.canon_types.push(resolved);
        }
        base
    }

    fn type_id(&mut self, ty: &FuncType) -> u32 {
        self.intern_rec_group(vec![CanonType { comp: CompositeType::Func(ty.clone()), is_final: true, super_type: None }])
    }

    /// Canonicalize all types of `module` into store type IDs (iso-recursive `rec`-group equivalence).
    pub fn canonicalize_module_types(&mut self, module: &Module) -> Vec<u32> {
        let mut ids = Vec::with_capacity(module.type_defs.len());
        let mut i = 0usize;
        while i < module.type_defs.len() {
            let len = module.type_defs[i].rec_len.max(1) as usize;
            let end = (i + len).min(module.type_defs.len());
            let mut group = Vec::with_capacity(end - i);
            for td in &module.type_defs[i..end] {
                let comp = match &td.comp {
                    CompositeType::Func(f) => CompositeType::Func(FuncType {
                        params: f.params.iter().map(|&t| map_val_in_group(t, i, &ids)).collect(),
                        results: f.results.iter().map(|&t| map_val_in_group(t, i, &ids)).collect(),
                    }),
                    CompositeType::Array(field) => CompositeType::Array(map_field_in_group(*field, i, &ids)),
                    CompositeType::Struct(fields) => CompositeType::Struct(fields.iter().map(|&f| map_field_in_group(f, i, &ids)).collect()),
                };
                let super_type = td.super_type.map(|s| map_idx_in_group(s, i, &ids));
                group.push(CanonType { comp, is_final: td.is_final, super_type });
            }
            let base = self.intern_rec_group(group);
            for k in 0..(end - i) {
                ids.push(base + k as u32);
            }
            i = end;
        }
        ids
    }

    /// The canonicalized function type (with store type IDs) for `module`'s type index `idx`.
    pub fn canonicalize_func_type(&mut self, module: &Module, idx: u32) -> FuncType {
        let ids = self.canonicalize_module_types(module);
        let id = ids[idx as usize];
        match &self.canon_types[id as usize].comp {
            CompositeType::Func(f) => f.clone(),
            _ => unreachable!("expected function type"),
        }
    }

    pub fn composite_type(&self, type_id: u32) -> &CompositeType {
        &self.canon_types[type_id as usize].comp
    }

    /// Whether store type `got` is equal to or a subtype of `want`.
    pub fn is_type_subtype(&self, mut got: u32, want: u32) -> bool {
        if got == want {
            return true;
        }
        while let Some(sup) = self.canon_types.get(got as usize).and_then(|c| c.super_type) {
            if sup == want {
                return true;
            }
            got = sup;
        }
        false
    }

    /// Whether runtime reference value `v` matches `(nullable, target_heap)` in an instance with `types`.
    pub(crate) fn ref_matches(&self, v: u64, nullable: bool, target_heap: HeapType, types: &[u32]) -> bool {
        if v == 0 {
            return nullable;
        }
        match target_heap {
            HeapType::None | HeapType::NoFunc | HeapType::NoExtern | HeapType::NoExn => false,
            HeapType::Any | HeapType::Func | HeapType::Extern | HeapType::Exn => true,
            HeapType::Eq => (v & GC_TAG_MASK) != 0,
            HeapType::I31 => (v & GC_TAG_MASK) == GC_I31_TAG,
            HeapType::Struct => (v & GC_TAG_MASK) == GC_STRUCT_TAG,
            HeapType::Array => (v & GC_TAG_MASK) == GC_ARRAY_TAG,
            HeapType::Concrete(idx) => {
                let target_id = types[idx as usize];
                match &self.canon_types[target_id as usize].comp {
                    CompositeType::Func(_) => {
                        let addr = (v - 1) as usize;
                        self.funcs.get(addr).is_some_and(|f| self.is_type_subtype(f.type_id, target_id))
                    }
                    CompositeType::Struct(_) => {
                        if (v & GC_TAG_MASK) != GC_STRUCT_TAG {
                            return false;
                        }
                        let addr = (v & !GC_TAG_MASK) as usize;
                        self.structs.get(addr).is_some_and(|s| self.is_type_subtype(s.type_id, target_id))
                    }
                    CompositeType::Array(_) => {
                        if (v & GC_TAG_MASK) != GC_ARRAY_TAG {
                            return false;
                        }
                        let addr = (v & !GC_TAG_MASK) as usize;
                        self.arrays.get(addr).is_some_and(|a| self.is_type_subtype(a.type_id, target_id))
                    }
                }
            }
        }
    }

    /// Whether store-canonical value type `got` is a subtype of `want`.
    fn is_val_subtype(&self, got: ValType, want: ValType) -> bool {
        if got == want {
            return true;
        }
        let (Some((gn, gh)), Some((wn, wh))) = (got.as_ref(), want.as_ref()) else {
            return false;
        };
        if gn && !wn {
            return false;
        }
        if gh == wh {
            return true;
        }
        match (gh, wh) {
            (HeapType::Concrete(g), HeapType::Concrete(w)) => self.is_type_subtype(g, w),
            (HeapType::Concrete(g), HeapType::Func) => matches!(self.canon_types.get(g as usize).map(|c| &c.comp), Some(CompositeType::Func(_))),
            (HeapType::Concrete(g), HeapType::Array) => matches!(self.canon_types.get(g as usize).map(|c| &c.comp), Some(CompositeType::Array(_))),
            (HeapType::Concrete(g), HeapType::Struct) => matches!(self.canon_types.get(g as usize).map(|c| &c.comp), Some(CompositeType::Struct(_))),
            (HeapType::Concrete(g), HeapType::Eq | HeapType::Any) => {
                matches!(self.canon_types.get(g as usize).map(|c| &c.comp), Some(CompositeType::Array(_) | CompositeType::Struct(_)))
            }
            (HeapType::Array | HeapType::Struct | HeapType::I31, HeapType::Eq | HeapType::Any) => true,
            (HeapType::Eq, HeapType::Any) => true,
            (HeapType::None, HeapType::Any | HeapType::Eq | HeapType::I31 | HeapType::Struct | HeapType::Array) => true,
            (HeapType::None, HeapType::Concrete(w)) => {
                matches!(self.canon_types.get(w as usize).map(|c| &c.comp), Some(CompositeType::Array(_) | CompositeType::Struct(_)))
            }
            (HeapType::NoFunc, HeapType::Func) => true,
            (HeapType::NoFunc, HeapType::Concrete(w)) => matches!(self.canon_types.get(w as usize).map(|c| &c.comp), Some(CompositeType::Func(_))),
            (HeapType::NoExtern, HeapType::Extern) => true,
            (HeapType::NoExn, HeapType::Exn) => true,
            _ => false,
        }
    }

    pub fn array(&self, addr: u32) -> Option<&ArrayInst> {
        self.arrays.get(addr as usize)
    }

    pub fn array_mut(&mut self, addr: u32) -> Option<&mut ArrayInst> {
        self.arrays.get_mut(addr as usize)
    }

    pub fn alloc_array(&mut self, type_id: u32, elem: FieldType, elems: Vec<u64>) -> u32 {
        let stride = if elem.storage == StorageType::Val(ValType::V128) { 2 } else { 1 };
        let addr = self.arrays.len() as u32;
        self.arrays.push(ArrayInst { type_id, elem, elems, stride });
        addr
    }

    pub fn struct_inst(&self, addr: u32) -> Option<&StructInst> {
        self.structs.get(addr as usize)
    }

    pub fn alloc_struct(&mut self, type_id: u32, fields: Vec<u64>) -> u32 {
        let addr = self.structs.len() as u32;
        self.structs.push(StructInst { type_id, fields });
        addr
    }

    pub fn func_type_id(&self, func: u32) -> Option<u32> {
        self.funcs.get(func as usize).map(|f| f.type_id)
    }

    // ----- Functions ------------------------------------------------------------------

    /// A function the embedder implements: calls arrive at [`Host::call`] with `id`.
    pub fn new_host_func(&mut self, ty: FuncType, id: u32) -> u32 {
        let type_id = self.type_id(&ty);
        self.funcs.push(FuncInst { ty: Rc::new(ty), type_id, func: Func::Host { id } });
        self.funcs.len() as u32 - 1
    }
    pub fn func_type(&self, func: u32) -> Rc<FuncType> {
        self.funcs[func as usize].ty.clone()
    }
    /// The id of a host function; `None` for a function of a module.
    pub fn host_func_id(&self, func: u32) -> Option<u32> {
        match self.funcs.get(func as usize)?.func {
            Func::Host { id } => Some(id),
            Func::Wasm { .. } => None,
        }
    }
    /// The index of a module's function in that module (what the JS API
    /// names an exported function after); `None` for a host function.
    pub fn func_index(&self, func: u32) -> Option<u32> {
        match &self.funcs.get(func as usize)?.func {
            Func::Wasm { inst, .. } => inst.funcs.iter().position(|&a| a == func).map(|i| i as u32),
            Func::Host { .. } => None,
        }
    }
    pub fn func_count(&self) -> u32 {
        self.funcs.len() as u32
    }

    /// Call a function with arguments as slots (a v128 takes two, the
    /// low half first); gives its results as slots.
    pub fn call(&mut self, func: u32, args: &[u64], host: &mut dyn Host) -> Result<Vec<u64>, Trap> {
        crate::exec::run(self, host, func, args)
    }

    /// Call a function with JSPI suspension support.
    pub fn call_resumable(&mut self, func: u32, args: &[u64], host: &mut dyn Host) -> Result<ExecResult, Trap> {
        crate::exec::run_resumable(self, host, func, args)
    }

    /// Resume a suspended execution with the settled host call outcome.
    pub fn resume(&mut self, suspended: Suspended, outcome: Result<Vec<u64>, Trap>, host: &mut dyn Host) -> Result<ExecResult, Trap> {
        crate::exec::resume(self, host, suspended, outcome)
    }

    // ----- Memories -------------------------------------------------------------------

    pub fn new_memory(&mut self, limits: Limits) -> Result<u32, String> {
        if limits.min > self.page_limit() {
            return Err(format!("a memory of {} pages is more than this implementation gives", limits.min));
        }
        if limits.shared && limits.max.is_none() {
            return Err("a shared memory must have a maximum".into());
        }
        let m = Memory::new(limits, self.page_limit()).ok_or("could not allocate the memory")?;
        self.memories.push(m);
        Ok(self.memories.len() as u32 - 1)
    }
    /// A memory over a shared block another store made (a shared
    /// `WebAssembly.Memory` posted to this agent).
    pub fn adopt_shared_memory(&mut self, mem: Arc<SharedMemory>, limits: Limits) -> u32 {
        let limits = Limits { shared: true, min: (mem.len() / PAGE) as u32, ..limits };
        self.memories.push(Memory { data: Vec::new(), shared: Some(mem), limits });
        self.memories.len() as u32 - 1
    }
    /// The block of a shared memory.
    pub fn memory_shared(&self, memory: u32) -> Option<Arc<SharedMemory>> {
        self.memories[memory as usize].shared.clone()
    }
    pub fn memory_pages(&self, memory: u32) -> u32 {
        (self.memories[memory as usize].len() / PAGE) as u32
    }
    pub fn memory_max(&self, memory: u32) -> Option<u32> {
        self.memories[memory as usize].limits.max
    }
    pub fn memory_type(&self, memory: u32) -> Limits {
        let m = &self.memories[memory as usize];
        Limits { min: (m.len() / PAGE) as u32, ..m.limits }
    }
    /// Grow a memory by `delta` pages; gives its size before, or `None`
    /// when it may not grow that much.
    pub fn memory_grow(&mut self, memory: u32, delta: u64) -> Option<u32> {
        let limit = self.page_limit();
        let m = &mut self.memories[memory as usize];
        if let Some(shared) = &m.shared {
            // Another agent may grow it at the same time: the block's grow
            // is atomic, and fails if the size changed under it.
            loop {
                let old_len = shared.len();
                let old = (old_len / PAGE) as u64;
                let new = old.checked_add(delta)?;
                if new > u64::from(m.limits.max.unwrap_or(MAX_PAGES).min(limit)) {
                    return None;
                }
                if delta == 0 {
                    return Some(old as u32);
                }
                if shared.grow_from(old_len, new as usize * PAGE)? {
                    return Some(old as u32);
                }
            }
        }
        let old = (m.data.len() / PAGE) as u64;
        let new = old.checked_add(delta)?;
        if new > u64::from(m.limits.max.unwrap_or(MAX_PAGES).min(limit)) {
            return None;
        }
        m.data.resize(new as usize * PAGE, 0);
        Some(old as u32)
    }
    /// Whether a memory of `pages` pages may grow by `delta` (for an
    /// embedder that holds the bytes elsewhere for now).
    pub fn memory_may_grow(&self, memory: u32, pages: u64, delta: u64) -> bool {
        let m = &self.memories[memory as usize];
        pages.checked_add(delta).is_some_and(|new| new <= u64::from(m.limits.max.unwrap_or(MAX_PAGES).min(self.page_limit())))
    }
    pub fn memory(&self, memory: u32) -> &[u8] {
        &self.memories[memory as usize].data
    }
    /// The bytes of a memory. An embedder may take them out (for a view of
    /// its own) while no code runs, and must put back as many.
    pub fn memory_mut(&mut self, memory: u32) -> &mut Vec<u8> {
        &mut self.memories[memory as usize].data
    }

    // ----- Tables ---------------------------------------------------------------------

    pub fn new_table(&mut self, ty: TableType, init: u64) -> Result<u32, String> {
        if ty.limits.min > MAX_TABLE {
            return Err(format!("a table of {} entries is more than this implementation gives", ty.limits.min));
        }
        self.tables.push(Table { elems: vec![init; ty.limits.min as usize], ty });
        Ok(self.tables.len() as u32 - 1)
    }
    pub fn table_type(&self, table: u32) -> TableType {
        self.tables[table as usize].ty
    }
    pub fn table_len(&self, table: u32) -> u32 {
        self.tables[table as usize].elems.len() as u32
    }
    pub fn table_get(&self, table: u32, index: u32) -> Option<u64> {
        self.tables[table as usize].elems.get(index as usize).copied()
    }
    /// False when `index` is out of bounds.
    pub fn table_set(&mut self, table: u32, index: u32, value: u64) -> bool {
        match self.tables[table as usize].elems.get_mut(index as usize) {
            Some(e) => {
                *e = value;
                true
            }
            None => false,
        }
    }
    /// Grow a table by `delta` entries of `init`; gives its size before.
    pub fn table_grow(&mut self, table: u32, delta: u64, init: u64) -> Option<u32> {
        let t = &mut self.tables[table as usize];
        let old = t.elems.len() as u64;
        let new = old.checked_add(delta)?;
        if new > u64::from(t.ty.limits.max.unwrap_or(u32::MAX).min(MAX_TABLE)) {
            return None;
        }
        t.elems.resize(new as usize, init);
        Some(old as u32)
    }

    // ----- Globals --------------------------------------------------------------------

    pub fn new_global(&mut self, ty: GlobalType, value: u64) -> u32 {
        self.globals.push(GlobalInst { value, hi: 0, ty });
        self.globals.len() as u32 - 1
    }
    pub fn global_type(&self, global: u32) -> GlobalType {
        self.globals[global as usize].ty
    }
    pub fn global_get(&self, global: u32) -> u64 {
        self.globals[global as usize].value
    }
    pub fn global_set(&mut self, global: u32, value: u64) {
        self.globals[global as usize].value = value;
    }

    // ----- Tags and exceptions --------------------------------------------------------

    /// An exception tag whose payload has the types of `ty`'s parameters.
    pub fn new_tag(&mut self, ty: FuncType) -> u32 {
        let type_id = self.type_id(&ty);
        self.tags.push(TagInst { ty: Rc::new(ty), type_id });
        self.tags.len() as u32 - 1
    }
    pub fn tag_type(&self, tag: u32) -> Rc<FuncType> {
        self.tags[tag as usize].ty.clone()
    }
    pub fn tag_count(&self) -> u32 {
        self.tags.len() as u32
    }
    /// An exception of `tag` with a payload of slots; gives its address
    /// (an exnref is the address plus one). Throw it by returning
    /// [`Trap::Exception`] from a host function.
    pub fn new_exn(&mut self, tag: u32, values: Vec<u64>) -> u32 {
        self.exns.push(ExnInst { tag, values });
        self.exns.len() as u32 - 1
    }
    pub fn exn_tag(&self, exn: u32) -> u32 {
        self.exns[exn as usize].tag
    }
    pub fn exn_values(&self, exn: u32) -> &[u64] {
        &self.exns[exn as usize].values
    }

    // ----- Instances ------------------------------------------------------------------

    /// What an instance exports, in the module's order.
    pub fn exports(&self, instance: u32) -> &[(String, Extern)] {
        &self.instances[instance as usize].exports
    }

    /// Instantiate a module (core specification, 4.5.4) with one import
    /// for each of `module.imports`, in order. Gives the instance's number.
    pub fn instantiate(&mut self, module: &Rc<Module>, imports: &[Extern], host: &mut dyn Host) -> Result<u32, InstantiateError> {
        let link = |s: String| Err(InstantiateError::Link(s));
        if imports.len() != module.imports.len() {
            return link(format!("the module takes {} imports, {} given", module.imports.len(), imports.len()));
        }
        let types = self.canonicalize_module_types(module);
        let mut index = InstanceIndex {
            id: self.instances.len() as u32,
            module: module.clone(),
            types,
            funcs: Vec::new(),
            tables: Vec::new(),
            memories: Vec::new(),
            globals: Vec::new(),
            tags: Vec::new(),
        };
        for (import, &given) in module.imports.iter().zip(imports) {
            let name = format!("import {}.{}", import.module, import.name);
            match (&import.desc, given) {
                (ImportDesc::Func(t), Extern::Func(f)) if (f as usize) < self.funcs.len() => {
                    if !self.is_type_subtype(self.funcs[f as usize].type_id, index.types[*t as usize]) {
                        return link(format!("{name}: the function's signature does not match"));
                    }
                    index.funcs.push(f);
                }
                (ImportDesc::Table(t), Extern::Table(a)) if (a as usize) < self.tables.len() => {
                    let have = &self.tables[a as usize];
                    let now = Limits { min: have.elems.len() as u32, ..have.ty.limits };
                    let want_elem = map_val_type(t.elem, &index.types);
                    if have.ty.elem != want_elem || !limits_fit(now, t.limits) {
                        return link(format!("{name}: the table's type does not match"));
                    }
                    index.tables.push(a);
                }
                (ImportDesc::Memory(l), Extern::Memory(a)) if (a as usize) < self.memories.len() => {
                    if !limits_fit(self.memory_type(a), *l) {
                        return link(format!("{name}: the memory's type does not match"));
                    }
                    index.memories.push(a);
                }
                (ImportDesc::Global(g), Extern::Global(a)) if (a as usize) < self.globals.len() => {
                    let have = self.globals[a as usize].ty;
                    let want = GlobalType { ty: map_val_type(g.ty, &index.types), mutable: g.mutable };
                    let fits = have.mutable == want.mutable && if want.mutable { have.ty == want.ty } else { self.is_val_subtype(have.ty, want.ty) };
                    if !fits {
                        return link(format!("{name}: the global's type does not match"));
                    }
                    index.globals.push(a);
                }
                (ImportDesc::Tag(t), Extern::Tag(a)) if (a as usize) < self.tags.len() => {
                    let want_id = index.types[*t as usize];
                    let CompositeType::Func(want_ty) = &self.canon_types[want_id as usize].comp else {
                        unreachable!("validated tag type")
                    };
                    if self.tags[a as usize].ty.as_ref() != want_ty {
                        return link(format!("{name}: the tag's type does not match"));
                    }
                    index.tags.push(a);
                }
                _ => return link(format!("{name}: a {} is needed", import_kind(&import.desc).name())),
            }
        }
        // Limits are checked before anything is made.
        for t in &module.tables[module.imported_tables as usize..] {
            if t.limits.min > MAX_TABLE {
                return link(format!("a table of {} entries is more than this implementation gives", t.limits.min));
            }
        }
        for l in &module.memories[module.imported_memories as usize..] {
            if l.min > self.page_limit() {
                return link(format!("a memory of {} pages is more than this implementation gives", l.min));
            }
        }

        // The addresses of what the module defines are known before it is
        // made, so the index is complete when the functions get it.
        let defined = module.code.len() as u32;
        index.funcs.extend(self.funcs.len() as u32..self.funcs.len() as u32 + defined);
        let own_tables = &module.tables[module.imported_tables as usize..];
        index.tables.extend(self.tables.len() as u32..(self.tables.len() + own_tables.len()) as u32);
        let own_memories = &module.memories[module.imported_memories as usize..];
        index.memories.extend(self.memories.len() as u32..(self.memories.len() + own_memories.len()) as u32);
        index.globals.extend(self.globals.len() as u32..(self.globals.len() + module.global_inits.len()) as u32);
        let own_tags = &module.tags[module.imported_tags as usize..];
        index.tags.extend(self.tags.len() as u32..(self.tags.len() + own_tags.len()) as u32);
        let index = Rc::new(index);

        for (i, code) in module.code.iter().enumerate() {
            let t = module.funcs[module.imported_funcs as usize + i] as usize;
            let type_id = index.types[t];
            let CompositeType::Func(canon_ty) = self.canon_types[type_id as usize].comp.clone() else {
                unreachable!("validated function type")
            };
            self.funcs.push(FuncInst { ty: Rc::new(canon_ty), type_id, func: Func::Wasm { code: code.clone(), inst: index.clone() } });
        }
        for &t in own_tags {
            let type_id = index.types[t as usize];
            let CompositeType::Func(canon_ty) = self.canon_types[type_id as usize].comp.clone() else {
                unreachable!("validated tag type")
            };
            self.tags.push(TagInst { ty: Rc::new(canon_ty), type_id });
        }
        for l in own_memories {
            let Some(m) = Memory::new(*l, self.page_limit()) else {
                return link("could not allocate a memory".to_string());
            };
            self.memories.push(m);
        }
        let trap = InstantiateError::Trap;
        // Globals in order: an initialiser may read the ones before it.
        for (i, init) in module.global_inits.iter().enumerate() {
            let value = self.eval(&index, init).map_err(trap)?;
            let mut gty = module.globals[module.imported_globals as usize + i];
            gty.ty = map_val_type(gty.ty, &index.types);
            self.globals.push(GlobalInst { value: value as u64, hi: (value >> 64) as u64, ty: gty });
        }
        // A table's initialiser may read the globals.
        for (i, t) in own_tables.iter().enumerate() {
            let init = match module.table_inits.get(i) {
                Some(Some(e)) => self.eval(&index, e).map_err(trap)? as u64,
                _ => 0,
            };
            let mut tty = *t;
            tty.elem = map_val_type(tty.elem, &index.types);
            self.tables.push(Table { elems: vec![init; t.limits.min as usize], ty: tty });
        }
        let exports = module
            .exports
            .iter()
            .map(|e| {
                let i = e.index as usize;
                let ext = match e.kind {
                    ExternKind::Func => Extern::Func(index.funcs[i]),
                    ExternKind::Table => Extern::Table(index.tables[i]),
                    ExternKind::Memory => Extern::Memory(index.memories[i]),
                    ExternKind::Global => Extern::Global(index.globals[i]),
                    ExternKind::Tag => Extern::Tag(index.tags[i]),
                };
                (e.name.clone(), ext)
            })
            .collect();
        let mut elems: Vec<Rc<[u64]>> = Vec::with_capacity(module.elements.len());
        for e in &module.elements {
            let mut items = Vec::with_capacity(e.items.len());
            for x in &e.items {
                items.push(self.eval(&index, x).map_err(trap)? as u64);
            }
            elems.push(items.into());
        }
        let id = index.id;
        self.instances.push(Instance { elems, data_dropped: vec![false; module.data.len()], exports });

        // Active segments, in order; one that does not fit traps.
        for (i, e) in module.elements.iter().enumerate() {
            match &e.mode {
                SegmentMode::Active { index: table, offset } => {
                    let at = self.eval(&index, offset).map_err(trap)? as u64;
                    let items = self.instances[id as usize].elems[i].clone();
                    let t = &mut self.tables[index.tables[*table as usize] as usize];
                    let Some(dst) = usize::try_from(at).ok().and_then(|at| t.elems.get_mut(at..)).and_then(|s| s.get_mut(..items.len())) else {
                        return Err(trap(Trap::TableOutOfBounds));
                    };
                    dst.copy_from_slice(&items);
                    self.instances[id as usize].elems[i] = Rc::new([]);
                }
                SegmentMode::Declarative => self.instances[id as usize].elems[i] = Rc::new([]),
                SegmentMode::Passive => {}
            }
        }
        for (i, d) in module.data.iter().enumerate() {
            if let SegmentMode::Active { index: memory, offset } = &d.mode {
                let at = self.eval(&index, offset).map_err(trap)? as u64;
                let m = &mut self.memories[index.memories[*memory as usize] as usize];
                let Some(dst) = usize::try_from(at).ok().and_then(|at| m.bytes().get_mut(at..)).and_then(|s| s.get_mut(..d.bytes.len())) else {
                    return Err(trap(Trap::MemoryOutOfBounds));
                };
                dst.copy_from_slice(&d.bytes);
                self.instances[id as usize].data_dropped[i] = true;
            }
        }
        if let Some(start) = module.start {
            self.call(index.funcs[start as usize], &[], host).map_err(trap)?;
        }
        Ok(id)
    }

    /// The value of a constant expression (a v128 in all 128 bits).
    fn eval(&mut self, index: &InstanceIndex, expr: &ConstExpr) -> Result<u128, Trap> {
        let mut stack: Vec<u128> = Vec::with_capacity(4);
        for op in &expr.0 {
            let v = match *op {
                ConstOp::Value(v) => u128::from(v),
                ConstOp::V128(v) => v,
                ConstOp::GlobalGet(g) => {
                    let g = &self.globals[index.globals[g as usize] as usize];
                    u128::from(g.value) | (u128::from(g.hi) << 64)
                }
                ConstOp::RefFunc(f) => u128::from(index.funcs[f as usize]) + 1,
                ConstOp::AnyConvertExtern | ConstOp::ExternConvertAny => stack.pop().expect("validated"),
                ConstOp::RefI31 => {
                    let x = stack.pop().expect("validated") as u64;
                    u128::from(GC_I31_TAG | (x & 0x7fff_ffff))
                }
                ConstOp::StructNew(ty) => {
                    let type_id = index.types[ty as usize];
                    let CompositeType::Struct(field_defs) = self.canon_types[type_id as usize].comp.clone() else {
                        unreachable!("validated struct type")
                    };
                    let n = field_defs.len();
                    let start = stack.len() - n;
                    let mut fields = Vec::with_capacity(n);
                    for (raw, fd) in stack.drain(start..).zip(&field_defs) {
                        if fd.storage == StorageType::Val(ValType::V128) {
                            fields.push(raw as u64);
                            fields.push((raw >> 64) as u64);
                        } else {
                            fields.push(mask_storage(fd.storage, raw as u64));
                        }
                    }
                    let addr = self.alloc_struct(type_id, fields);
                    u128::from(GC_STRUCT_TAG | u64::from(addr))
                }
                ConstOp::StructNewDefault(ty) => {
                    let type_id = index.types[ty as usize];
                    let CompositeType::Struct(field_defs) = &self.canon_types[type_id as usize].comp else {
                        unreachable!("validated struct type")
                    };
                    let slots: usize = field_defs.iter().map(|f| f.storage.unpacked().slots() as usize).sum();
                    let addr = self.alloc_struct(type_id, vec![0u64; slots]);
                    u128::from(GC_STRUCT_TAG | u64::from(addr))
                }
                ConstOp::ArrayNew(ty) => {
                    let n = stack.pop().expect("validated") as u32 as usize;
                    let init = stack.pop().expect("validated");
                    if n > 16_000_000 {
                        return Err(Trap::MemoryOutOfBounds);
                    }
                    let type_id = index.types[ty as usize];
                    let CompositeType::Array(field) = &self.canon_types[type_id as usize].comp else {
                        unreachable!("validated array type")
                    };
                    let field = *field;
                    let elems = if field.storage == StorageType::Val(ValType::V128) {
                        let (lo, hi) = (init as u64, (init >> 64) as u64);
                        let mut v = Vec::with_capacity(n * 2);
                        for _ in 0..n {
                            v.push(lo);
                            v.push(hi);
                        }
                        v
                    } else {
                        vec![mask_storage(field.storage, init as u64); n]
                    };
                    let addr = self.alloc_array(type_id, field, elems);
                    u128::from(GC_ARRAY_TAG | u64::from(addr))
                }
                ConstOp::ArrayNewDefault(ty) => {
                    let n = stack.pop().expect("validated") as u32 as usize;
                    if n > 16_000_000 {
                        return Err(Trap::MemoryOutOfBounds);
                    }
                    let type_id = index.types[ty as usize];
                    let CompositeType::Array(field) = &self.canon_types[type_id as usize].comp else {
                        unreachable!("validated array type")
                    };
                    let field = *field;
                    let stride = if field.storage == StorageType::Val(ValType::V128) { 2 } else { 1 };
                    let addr = self.alloc_array(type_id, field, vec![0u64; n * stride]);
                    u128::from(GC_ARRAY_TAG | u64::from(addr))
                }
                ConstOp::ArrayNewFixed(ty, n) => {
                    let n = n as usize;
                    let type_id = index.types[ty as usize];
                    let CompositeType::Array(field) = &self.canon_types[type_id as usize].comp else {
                        unreachable!("validated array type")
                    };
                    let field = *field;
                    let start = stack.len() - n;
                    let mut elems = Vec::with_capacity(if field.storage == StorageType::Val(ValType::V128) { n * 2 } else { n });
                    for raw in stack.drain(start..) {
                        if field.storage == StorageType::Val(ValType::V128) {
                            elems.push(raw as u64);
                            elems.push((raw >> 64) as u64);
                        } else {
                            elems.push(mask_storage(field.storage, raw as u64));
                        }
                    }
                    let addr = self.alloc_array(type_id, field, elems);
                    u128::from(GC_ARRAY_TAG | u64::from(addr))
                }
                _ => {
                    let b = stack.pop().expect("validated") as u64;
                    let a = stack.pop().expect("validated") as u64;
                    u128::from(match *op {
                        ConstOp::I32Add => u64::from((a as u32).wrapping_add(b as u32)),
                        ConstOp::I32Sub => u64::from((a as u32).wrapping_sub(b as u32)),
                        ConstOp::I32Mul => u64::from((a as u32).wrapping_mul(b as u32)),
                        ConstOp::I64Add => a.wrapping_add(b),
                        ConstOp::I64Sub => a.wrapping_sub(b),
                        _ => a.wrapping_mul(b),
                    })
                }
            };
            stack.push(v);
        }
        Ok(stack.pop().unwrap_or(0))
    }
}

fn mask_storage(storage: StorageType, v: u64) -> u64 {
    match storage {
        StorageType::I8 => v & 0xff,
        StorageType::I16 => v & 0xffff,
        StorageType::Val(ValType::I32 | ValType::F32) => v & 0xffff_ffff,
        StorageType::Val(_) => v,
    }
}

fn map_idx_in_group(idx: u32, start: usize, ids: &[u32]) -> u32 {
    if (idx as usize) >= start {
        REC_LOCAL_BIT | (idx - start as u32)
    } else {
        ids[idx as usize]
    }
}

fn map_val_in_group(t: ValType, start: usize, ids: &[u32]) -> ValType {
    match t {
        ValType::Ref { nullable, heap: HeapType::Concrete(idx) } => ValType::Ref {
            nullable,
            heap: HeapType::Concrete(map_idx_in_group(idx, start, ids)),
        },
        other => other,
    }
}

fn map_field_in_group(f: FieldType, start: usize, ids: &[u32]) -> FieldType {
    let storage = match f.storage {
        StorageType::Val(t) => StorageType::Val(map_val_in_group(t, start, ids)),
        other => other,
    };
    FieldType { storage, mutable: f.mutable }
}

fn resolve_idx(idx: u32, base: u32) -> u32 {
    if idx & REC_LOCAL_BIT != 0 {
        base + (idx & !REC_LOCAL_BIT)
    } else {
        idx
    }
}

fn resolve_val(t: ValType, base: u32) -> ValType {
    match t {
        ValType::Ref { nullable, heap: HeapType::Concrete(idx) } => ValType::Ref {
            nullable,
            heap: HeapType::Concrete(resolve_idx(idx, base)),
        },
        other => other,
    }
}

fn resolve_field(f: FieldType, base: u32) -> FieldType {
    let storage = match f.storage {
        StorageType::Val(t) => StorageType::Val(resolve_val(t, base)),
        other => other,
    };
    FieldType { storage, mutable: f.mutable }
}

fn resolve_rec_locals(ct: CanonType, base: u32) -> CanonType {
    let comp = match ct.comp {
        CompositeType::Func(f) => CompositeType::Func(FuncType {
            params: f.params.into_iter().map(|t| resolve_val(t, base)).collect(),
            results: f.results.into_iter().map(|t| resolve_val(t, base)).collect(),
        }),
        CompositeType::Array(f) => CompositeType::Array(resolve_field(f, base)),
        CompositeType::Struct(fs) => CompositeType::Struct(fs.into_iter().map(|f| resolve_field(f, base)).collect()),
    };
    let super_type = ct.super_type.map(|s| resolve_idx(s, base));
    CanonType { comp, is_final: ct.is_final, super_type }
}

fn map_val_type(t: ValType, types: &[u32]) -> ValType {
    match t {
        ValType::Ref { nullable, heap: HeapType::Concrete(idx) } => match types.get(idx as usize) {
            Some(&id) => ValType::Ref { nullable, heap: HeapType::Concrete(id) },
            None => t,
        },
        other => other,
    }
}

fn import_kind(desc: &ImportDesc) -> ExternKind {
    match desc {
        ImportDesc::Func(_) => ExternKind::Func,
        ImportDesc::Table(_) => ExternKind::Table,
        ImportDesc::Memory(_) => ExternKind::Memory,
        ImportDesc::Global(_) => ExternKind::Global,
        ImportDesc::Tag(_) => ExternKind::Tag,
    }
}

/// Do limits `have` satisfy what an import asks for (`want`)?
fn limits_fit(have: Limits, want: Limits) -> bool {
    have.idx64 == want.idx64
        && have.shared == want.shared
        && have.min >= want.min
        && match want.max {
            None => true,
            Some(max) => have.max.is_some_and(|m| m <= max),
        }
}
