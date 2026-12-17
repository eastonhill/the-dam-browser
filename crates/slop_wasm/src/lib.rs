//! `slop_wasm`: WebAssembly for SlopBrowse, written from scratch.
//!
//! [`Module::new`] decodes and validates the binary format, translating
//! function bodies to the interpreter's own instructions on the way. A
//! [`Store`] holds what exists at run time; [`Store::instantiate`] makes an
//! instance of a module from its imports and [`Store::call`] runs a
//! function. The embedder supplies imported functions and is asked whether
//! to stop long runs through [`Host`].
//!
//! Values cross the API as 64-bit slots: an `i32` or the bits of an `f32`
//! in the low half, an `i64` or the bits of an `f64`, and for references 0
//! for null, else a function's address plus one (`funcref`) or a handle of
//! the embedder's choosing (`externref`).
//!
//! ```
//! use slop_wasm::{Extern, Module, NoHost, Store};
//! use std::rc::Rc;
//!
//! // (module (func (export "add") (param i32 i32) (result i32)
//! //   local.get 0 local.get 1 i32.add))
//! let bytes = [
//!     0, 0x61, 0x73, 0x6d, 1, 0, 0, 0, // magic, version
//!     1, 7, 1, 0x60, 2, 0x7f, 0x7f, 1, 0x7f, // type
//!     3, 2, 1, 0, // function
//!     7, 7, 1, 3, b'a', b'd', b'd', 0, 0, // export
//!     10, 9, 1, 7, 0, 0x20, 0, 0x20, 1, 0x6a, 0x0b, // code
//! ];
//! let module = Rc::new(Module::new(&bytes).unwrap());
//! let mut store = Store::new();
//! let instance = store.instantiate(&module, &[], &mut NoHost).unwrap();
//! let Extern::Func(add) = store.exports(instance)[0].1 else { panic!() };
//! assert_eq!(store.call(add, &[2, 40], &mut NoHost).unwrap(), [42]);
//! ```
//!
//! Done: the 1.0 format and instructions, and of later proposals sign
//! extension, saturating float-to-int conversion, multi-value, bulk memory
//! operations, reference types, mutable globals across modules, 128-bit
//! SIMD and relaxed SIMD, exception handling (`exnref`, and the legacy
//! `try`/`catch`/`delegate`), tail calls, multi-memory, memory64 and
//! 64-bit tables, extended constant expressions, wide arithmetic, and
//! threads: shared memories (a `slop_shmem` block that stores on other
//! threads hold too, see [`Store::adopt_shared_memory`]), the atomic
//! loads, stores and read-modify-writes, `memory.atomic.wait32/64`,
//! `memory.atomic.notify` and `atomic.fence`.
//!
//! Not done: typed function references and GC, stack switching. A module
//! using one of them is refused with an error naming the proposal.
//!
//! The interpreter: each function is compiled to instructions that name
//! slots of its frame (parameters, locals, then one fixed slot for every
//! operand stack height), so nothing is pushed or popped at run time;
//! branches are resolved to instruction indices, constants and local reads
//! are folded into the instruction that uses them, and common compare and
//! branch pairs are fused. See `compile.rs` and `exec.rs`.

mod compile;
mod exec;
mod instr;
mod module;
mod store;
#[cfg(test)]
mod tests;

pub use compile::FuncCode;
pub use exec::{ExecResult, Suspended};
pub use module::{
    CompositeType, ConstExpr, ConstOp, Data, Element, Error, Export, ExternKind, FieldType, FuncType, Global, GlobalType, HeapType, Import, ImportDesc, Limits, MAX_PAGES, Module, SegmentMode,
    StorageType, TableType, TypeDef, ValType,
};
pub use store::{
    ArrayInst, Extern, GC_ARRAY_TAG, GC_I31_TAG, GC_STRUCT_TAG, GC_TAG_MASK, Host, InstantiateError, MAX_TABLE, NoHost, PAGE, SharedMemory, Store, StructInst, Trap,
};
