//! Modules assembled by hand, byte by byte.

use crate::*;
use std::rc::Rc;

const I32: u8 = 0x7f;
const I64: u8 = 0x7e;
const F32: u8 = 0x7d;
const F64: u8 = 0x7c;
const FUNCREF: u8 = 0x70;
const EXTERNREF: u8 = 0x6f;
const END: u8 = 0x0b;

fn leb(mut n: u64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let b = (n & 0x7f) as u8;
        n >>= 7;
        if n == 0 {
            out.push(b);
            return out;
        }
        out.push(b | 0x80);
    }
}
fn sleb(mut n: i64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let b = (n & 0x7f) as u8;
        n >>= 7;
        if (n == 0 && b & 0x40 == 0) || (n == -1 && b & 0x40 != 0) {
            out.push(b);
            return out;
        }
        out.push(b | 0x80);
    }
}
fn cat(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}
/// A vector: the count, then the items.
fn vec_of(items: &[Vec<u8>]) -> Vec<u8> {
    let mut out = leb(items.len() as u64);
    for i in items {
        out.extend(i);
    }
    out
}
fn name(s: &str) -> Vec<u8> {
    cat(&[&leb(s.len() as u64), s.as_bytes()])
}
fn func_type(params: &[u8], results: &[u8]) -> Vec<u8> {
    cat(&[&[0x60], &leb(params.len() as u64), params, &leb(results.len() as u64), results])
}
fn export(n: &str, kind: u8, index: u32) -> Vec<u8> {
    cat(&[&name(n), &[kind], &leb(index.into())])
}
fn import(module: &str, n: &str, desc: &[u8]) -> Vec<u8> {
    cat(&[&name(module), &name(n), desc])
}
/// A function body: groups of locals, then code (the final `end` is added).
fn body(locals: &[(u32, u8)], code: &[u8]) -> Vec<u8> {
    let mut b = leb(locals.len() as u64);
    for &(n, t) in locals {
        b.extend(leb(n.into()));
        b.push(t);
    }
    b.extend(code);
    b.push(END);
    cat(&[&leb(b.len() as u64), &b])
}
fn module(sections: &[(u8, Vec<u8>)]) -> Vec<u8> {
    let mut out = b"\0asm\x01\0\0\0".to_vec();
    for (id, bytes) in sections {
        out.push(*id);
        out.extend(leb(bytes.len() as u64));
        out.extend(bytes);
    }
    out
}
fn i32c(n: i32) -> Vec<u8> {
    cat(&[&[0x41], &sleb(n.into())])
}
fn i64c(n: i64) -> Vec<u8> {
    cat(&[&[0x42], &sleb(n)])
}

/// A module of functions `(type, locals, code)`, each exported as `f0`,
/// `f1`, ..., with `extra` sections put in where they belong.
fn funcs_module(types: &[Vec<u8>], funcs: &[(u32, &[(u32, u8)], Vec<u8>)], extra: &[(u8, Vec<u8>)]) -> Vec<u8> {
    let mut sections = vec![
        (1, vec_of(types)),
        (3, vec_of(&funcs.iter().map(|f| leb(f.0.into())).collect::<Vec<_>>())),
        (7, vec_of(&funcs.iter().enumerate().map(|(i, _)| export(&format!("f{i}"), 0, i as u32)).collect::<Vec<_>>())),
        (10, vec_of(&funcs.iter().map(|f| body(f.1, &f.2)).collect::<Vec<_>>())),
    ];
    // An export section of the caller's replaces the usual one.
    if extra.iter().any(|s| s.0 == 7) {
        sections.retain(|s| s.0 != 7);
    }
    sections.extend(extra.iter().cloned());
    let order = |id: u8| match id {
        12 => 10,
        10 => 11,
        11 => 12,
        n => n,
    };
    sections.sort_by_key(|s| order(s.0));
    module(&sections)
}

struct Inst {
    store: Store,
    id: u32,
}

impl Inst {
    fn new(bytes: &[u8]) -> Inst {
        let m = Rc::new(Module::new(bytes).unwrap_or_else(|e| panic!("{e}")));
        let mut store = Store::new();
        let id = store.instantiate(&m, &[], &mut NoHost).expect("instantiates");
        Inst { store, id }
    }
    fn export(&self, name: &str) -> Extern {
        self.store.exports(self.id).iter().find(|e| e.0 == name).expect("exported").1
    }
    fn call(&mut self, name: &str, args: &[u64]) -> Result<Vec<u64>, Trap> {
        let Extern::Func(f) = self.export(name) else { panic!("not a function") };
        self.store.call(f, args, &mut NoHost)
    }
}

/// Run one function of this signature and code.
fn run(params: &[u8], results: &[u8], locals: &[(u32, u8)], code: &[u8], args: &[u64]) -> Result<Vec<u64>, Trap> {
    let bytes = funcs_module(&[func_type(params, results)], &[(0, locals, code.to_vec())], &[]);
    Inst::new(&bytes).call("f0", args)
}
fn invalid(params: &[u8], results: &[u8], code: &[u8]) -> String {
    let bytes = funcs_module(&[func_type(params, results)], &[(0, &[], code.to_vec())], &[]);
    Module::new(&bytes).expect_err("must not validate").message
}
fn f32s(v: f32) -> u64 {
    u64::from(v.to_bits())
}
fn f64s(v: f64) -> u64 {
    v.to_bits()
}

// ----- Decoder ----------------------------------------------------------------------------

#[test]
fn the_header_is_checked() {
    assert!(Module::new(b"").unwrap_err().message.contains("magic"));
    assert!(Module::new(b"\0asl\x01\0\0\0").unwrap_err().message.contains("magic"));
    assert!(Module::new(b"\0asm\x02\0\0\0").unwrap_err().message.contains("version"));
    let m = Module::new(b"\0asm\x01\0\0\0").unwrap();
    assert!(m.type_defs.is_empty() && m.exports.is_empty());
}

#[test]
fn sections_are_decoded() {
    let bytes = module(&[
        (0, cat(&[&name("note"), b"hello"])),
        (1, vec_of(&[func_type(&[I32, I64], &[F32, F64]), func_type(&[], &[])])),
        (
            2,
            vec_of(&[
                import("env", "f", &[0, 1]),
                import("env", "t", &[1, FUNCREF, 1, 2, 9]),
                import("env", "m", &[2, 0, 1]),
                import("env", "g", &[3, I64, 1]),
            ]),
        ),
        (3, vec_of(&[leb(1)])),
        (4, vec_of(&[vec![EXTERNREF, 0, 3]])),
        (6, vec_of(&[cat(&[&[F64, 0, 0x44], &1.5f64.to_le_bytes(), &[END]])])),
        (7, vec_of(&[export("run", 0, 1), export("mem", 2, 0), export("glob", 3, 1), export("tab", 1, 1)])),
        (8, leb(1)),
        (10, vec_of(&[body(&[(2, I32)], &[])])),
        (0, cat(&[&name("name"), &[1, 2, 3]])),
    ]);
    let m = Module::new(&bytes).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(m.custom, [("note".to_string(), b"hello".to_vec()), ("name".to_string(), vec![1, 2, 3])]);
    assert_eq!(m.func_type_at(0), Some(&FuncType { params: vec![ValType::I32, ValType::I64], results: vec![ValType::F32, ValType::F64] }));
    assert_eq!(m.imports.len(), 4);
    assert_eq!(m.imports[1].desc, ImportDesc::Table(TableType { elem: ValType::FuncRef, limits: Limits::new(2, Some(9)) }));
    assert_eq!(m.imports[2].desc, ImportDesc::Memory(Limits::new(1, None)));
    assert_eq!(m.imports[3].desc, ImportDesc::Global(GlobalType { ty: ValType::I64, mutable: true }));
    assert_eq!((m.funcs.len(), m.tables.len(), m.memories.len(), m.globals.len()), (2, 2, 1, 2));
    assert_eq!(m.global_inits, [ConstExpr(vec![ConstOp::Value(1.5f64.to_bits())])]);
    assert_eq!(m.exports[3], Export { name: "tab".into(), kind: ExternKind::Table, index: 1 });
    assert_eq!(m.start, Some(1));
}

#[test]
fn malformed_modules_are_refused() {
    let bad = |sections: &[(u8, Vec<u8>)]| Module::new(&module(sections)).expect_err("malformed").message;
    // Sections out of order, and one twice.
    assert!(bad(&[(3, vec_of(&[])), (1, vec_of(&[]))]).contains("order"));
    assert!(bad(&[(1, vec_of(&[])), (1, vec_of(&[]))]).contains("order"));
    assert!(bad(&[(14, vec![])]).contains("section id"));
    // A section that says it is longer than the file.
    assert!(Module::new(b"\0asm\x01\0\0\0\x01\x05\0").unwrap_err().message.contains("out of bounds"));
    // More bytes in the section than its content.
    assert!(bad(&[(1, vec![0, 0])]).contains("size mismatch"));
    // Functions without bodies, and bodies without functions.
    assert!(bad(&[(1, vec_of(&[func_type(&[], &[])])), (3, vec_of(&[leb(0)]))]).contains("inconsistent"));
    assert!(bad(&[(10, vec_of(&[body(&[], &[])]))]).contains("inconsistent"));
    assert!(bad(&[(3, vec_of(&[leb(0)]))]).contains("unknown type"));
    // LEB128: too long, and bits that do not fit 32.
    assert!(bad(&[(1, vec![0x80, 0x80, 0x80, 0x80, 0x80, 0])]).contains("too long"));
    assert!(bad(&[(1, vec![0x80, 0x80, 0x80, 0x80, 0x10])]).contains("too large"));
    // Names are UTF-8; export names are unique; indices exist.
    assert!(bad(&[(0, vec![2, 0xff, 0xfe])]).contains("UTF-8"));
    let t = (1, vec_of(&[func_type(&[], &[])]));
    let f = (3, vec_of(&[leb(0)]));
    let c = (10, vec_of(&[body(&[], &[])]));
    assert!(bad(&[t.clone(), f.clone(), (7, vec_of(&[export("a", 0, 0), export("a", 0, 0)])), c.clone()]).contains("duplicate"));
    assert!(bad(&[t.clone(), f.clone(), (7, vec_of(&[export("a", 0, 1)])), c.clone()]).contains("unknown function"));
    assert!(bad(&[t.clone(), f.clone(), (7, vec_of(&[export("a", 2, 0)])), c.clone()]).contains("unknown memory"));
    // Limits: the minimum above the maximum, and more than 4 GiB.
    assert!(bad(&[(5, vec_of(&[vec![1, 2, 1]]))]).contains("minimum"));
    assert!(bad(&[(5, vec_of(&[cat(&[&[0], &leb(65537)])]))]).contains("at most"));
    // A start function with parameters; a global whose initialiser has another type.
    assert!(bad(&[(1, vec_of(&[func_type(&[I32], &[])])), f.clone(), (8, leb(0)), (10, vec_of(&[body(&[], &[])]))]).contains("start"));
    assert!(bad(&[(6, vec_of(&[cat(&[&[I32, 0], &i64c(1), &[END]])]))]).contains("type mismatch"));
    // Proposals that are not there are named.
    assert!(bad(&[(5, vec_of(&[vec![2, 1]]))]).contains("shared memory must have maximum"));
    // `call_ref 0` is now supported (typed function references) and fails validation on an empty stack.
    assert!(!bad(&[t.clone(), f.clone(), (10, vec_of(&[body(&[], &[0x14, 0])]))]).is_empty());
    // Data segments must be as many as the DataCount section says.
    assert!(bad(&[(5, vec_of(&[vec![0, 1]])), (12, leb(2)), (11, vec_of(&[cat(&[&[0], &i32c(0), &[END, 0]])]))]).contains("inconsistent"));
}

// ----- Validator --------------------------------------------------------------------------

#[test]
fn ill_typed_functions_are_refused() {
    // i32.add of an i32 and an i64.
    assert!(invalid(&[I32, I64], &[I32], &[0x20, 0, 0x20, 1, 0x6a]).contains("type mismatch"));
    // Nothing to add; a result that is missing; a value too many.
    assert!(invalid(&[], &[I32], &[0x6a]).contains("type mismatch"));
    assert!(invalid(&[], &[I32], &[]).contains("type mismatch"));
    assert!(invalid(&[], &[], &i32c(1)).contains("type mismatch"));
    assert!(invalid(&[], &[], &[0x20, 0]).contains("unknown local"));
    assert!(invalid(&[], &[], &[0x0c, 1]).contains("unknown label"));
    assert!(invalid(&[], &[], &[0x10, 7]).contains("unknown function"));
    assert!(invalid(&[], &[], &[0x23, 0]).contains("unknown global"));
    assert!(invalid(&[], &[I32], &cat(&[&i32c(0), &[0x28, 2, 0]])).contains("unknown memory"));
    // if (result i32) without else.
    assert!(invalid(&[], &[I32], &cat(&[&i32c(1), &[0x04, I32], &i32c(2), &[END]])).contains("without else"));
    // A block must leave exactly its results.
    assert!(invalid(&[], &[], &cat(&[&[0x02, 0x40], &i32c(1), &[END]])).contains("type mismatch"));
    // select of two types; else without if; an opcode that does not exist.
    assert!(invalid(&[], &[], &cat(&[&i32c(1), &i64c(1), &i32c(1), &[0x1b, 0x1a]])).contains("select"));
    assert!(invalid(&[], &[], &[0x05]).contains("else"));
    assert!(invalid(&[], &[], &[0x27]).contains("illegal opcode"));
    assert!(invalid(&[], &[], &[0xfd, 0, 0, 0]).contains("unknown memory"));
    assert!(invalid(&[], &[], &[0x19]).contains("catch without"));
    assert!(invalid(&[], &[], &[0xfe, 0x7f]).contains("illegal opcode"));
    // ref.func of a function nothing declares.
    let m = module(&[(1, vec_of(&[func_type(&[], &[FUNCREF])])), (3, vec_of(&[leb(0)])), (10, vec_of(&[body(&[], &[0xd2, 0])]))]);
    assert!(Module::new(&m).unwrap_err().message.contains("undeclared"));
    // Code after the function's end.
    let m = funcs_module(&[func_type(&[], &[])], &[(0, &[], vec![END, 0x01])], &[]);
    assert!(Module::new(&m).unwrap_err().message.contains("after the end"));
    // memory.init needs the DataCount section.
    let m = funcs_module(&[func_type(&[], &[])], &[(0, &[], cat(&[&i32c(0), &i32c(0), &i32c(0), &[0xfc, 8, 0, 0]]))], &[(5, vec_of(&[vec![0, 1]]))]);
    assert!(Module::new(&m).unwrap_err().message.contains("data count"));
    // Setting an immutable global.
    let m = funcs_module(&[func_type(&[], &[])], &[(0, &[], cat(&[&i32c(0), &[0x24, 0]]))], &[(6, vec_of(&[cat(&[&[I32, 0], &i32c(1), &[END]])]))]);
    assert!(Module::new(&m).unwrap_err().message.contains("immutable"));
}

#[test]
fn unreachable_code_takes_any_types() {
    // After `unreachable` and after `br`, operands are of whatever type is asked for.
    assert_eq!(run(&[], &[I32], &[], &[0x00, 0x6a], &[]), Err(Trap::Unreachable));
    assert_eq!(run(&[], &[I32], &[], &cat(&[&i32c(7), &[0x0c, 0, 0x92, 0xa8]]), &[]), Ok(vec![7]));
    // But what is known must still fit: an f32 where i32.add wants an i32.
    assert!(invalid(&[], &[I32], &cat(&[&[0x00, 0x43], &1f32.to_le_bytes(), &[0x6a]])).contains("type mismatch"));
    // br_table to labels of different types is fine when the operand is unknown.
    let code = cat(&[&[0x02, I32, 0x02, F32, 0x00, 0x0e, 1, 0, 1, END, 0x1a], &i32c(1), &[END]]);
    assert_eq!(run(&[], &[I32], &[], &code, &[]), Err(Trap::Unreachable));
}

// ----- Interpreter ------------------------------------------------------------------------

#[test]
fn arithmetic() {
    assert_eq!(run(&[I32, I32], &[I32], &[], &[0x20, 0, 0x20, 1, 0x6a], &[2, 40]), Ok(vec![42]));
    // Wrapping, and results kept to 32 bits.
    assert_eq!(run(&[I32, I32], &[I32], &[], &[0x20, 0, 0x20, 1, 0x6a], &[0xffff_ffff, 2]), Ok(vec![1]));
    assert_eq!(run(&[I32, I32], &[I32], &[], &[0x20, 0, 0x20, 1, 0x6c], &[0x10000, 0x10000]), Ok(vec![0]));
    let bin = |op: u8, t: u8, a: u64, b: u64| run(&[t, t], &[t], &[], &[0x20, 0, 0x20, 1, op], &[a, b]);
    let m1 = 0xffff_ffffu64;
    assert_eq!(bin(0x6d, I32, 7, m1 - 1), Ok(vec![m1 - 2])); // 7 / -2 = -3
    assert_eq!(bin(0x6e, I32, m1, 2), Ok(vec![0x7fff_ffff]));
    assert_eq!(bin(0x6f, I32, m1 - 6, 3), Ok(vec![m1])); // -7 % 3 = -1
    assert_eq!(bin(0x6d, I32, 1, 0), Err(Trap::DivisionByZero));
    assert_eq!(bin(0x70, I32, 1, 0), Err(Trap::DivisionByZero));
    assert_eq!(bin(0x6d, I32, 0x8000_0000, m1), Err(Trap::IntegerOverflow));
    assert_eq!(bin(0x6f, I32, 0x8000_0000, m1), Ok(vec![0]));
    assert_eq!(bin(0x74, I32, 1, 33), Ok(vec![2])); // shifts count modulo 32
    assert_eq!(bin(0x75, I32, 0x8000_0000, 31), Ok(vec![m1]));
    assert_eq!(bin(0x76, I32, 0x8000_0000, 31), Ok(vec![1]));
    assert_eq!(bin(0x77, I32, 0x8000_0001, 1), Ok(vec![3]));
    assert_eq!(bin(0x78, I32, 3, 1), Ok(vec![0x8000_0001]));
    assert_eq!(bin(0x7f, I64, (-9i64) as u64, 2), Ok(vec![(-4i64) as u64]));
    assert_eq!(bin(0x7f, I64, 1 << 63, u64::MAX), Err(Trap::IntegerOverflow));
    assert_eq!(bin(0x86, I64, 1, 65), Ok(vec![2]));
    assert_eq!(bin(0x89, I64, 1 << 63, 1), Ok(vec![1]));
    let un = |op: &[u8], t: u8, r: u8, a: u64| run(&[t], &[r], &[], &cat(&[&[0x20, 0], op]), &[a]);
    assert_eq!(un(&[0x67], I32, I32, 1), Ok(vec![31]));
    assert_eq!(un(&[0x68], I32, I32, 0), Ok(vec![32]));
    assert_eq!(un(&[0x69], I32, I32, 0xf0f0), Ok(vec![8]));
    assert_eq!(un(&[0x79], I64, I64, 1), Ok(vec![63]));
    assert_eq!(un(&[0x45], I32, I32, 0), Ok(vec![1]));
    assert_eq!(un(&[0x50], I64, I32, 5), Ok(vec![0]));
    // Sign extension.
    assert_eq!(un(&[0xc0], I32, I32, 0x80), Ok(vec![0xffff_ff80]));
    assert_eq!(un(&[0xc1], I32, I32, 0x7fff), Ok(vec![0x7fff]));
    assert_eq!(un(&[0xc4], I64, I64, 0x8000_0000), Ok(vec![0xffff_ffff_8000_0000]));
    assert_eq!(un(&[0xac], I32, I64, m1), Ok(vec![u64::MAX]));
    assert_eq!(un(&[0xad], I32, I64, m1), Ok(vec![m1]));
    assert_eq!(un(&[0xa7], I64, I32, 0x1_0000_0005), Ok(vec![5]));
    // Comparisons, signed and not.
    assert_eq!(bin(0x48, I32, m1, 1).map(|v| v[0]), Ok(1));
    assert_eq!(bin(0x49, I32, m1, 1).map(|v| v[0]), Ok(0));
}

#[test]
fn floats() {
    let bin32 = |op: u8, a: f32, b: f32| f32::from_bits(run(&[F32, F32], &[F32], &[], &[0x20, 0, 0x20, 1, op], &[f32s(a), f32s(b)]).unwrap()[0] as u32);
    let bin64 = |op: u8, a: f64, b: f64| f64::from_bits(run(&[F64, F64], &[F64], &[], &[0x20, 0, 0x20, 1, op], &[f64s(a), f64s(b)]).unwrap()[0]);
    assert_eq!(bin32(0x92, 1.5, 2.25), 3.75);
    assert_eq!(bin64(0xa3, 1.0, 4.0), 0.25);
    // min and max know the sign of zero and give NaN for NaN.
    assert!(bin32(0x96, 0.0, -0.0).is_sign_negative());
    assert!(bin32(0x97, -0.0, 0.0).is_sign_positive());
    assert!(bin64(0xa4, 1.0, f64::NAN).is_nan());
    assert!(bin64(0xa5, f64::NAN, 1.0).is_nan());
    assert_eq!(bin64(0xa4, 2.0, -3.0), -3.0);
    assert_eq!(bin64(0xa6, 2.0, -0.0), -2.0);
    let un64 = |op: u8, a: f64| f64::from_bits(run(&[F64], &[F64], &[], &[0x20, 0, op], &[f64s(a)]).unwrap()[0]);
    // nearest rounds halves to even.
    assert_eq!((un64(0x9e, 2.5), un64(0x9e, 3.5), un64(0x9e, -0.5).to_bits()), (2.0, 4.0, (-0.0f64).to_bits()));
    assert_eq!((un64(0x9b, 1.1), un64(0x9c, -1.1), un64(0x9d, -1.9), un64(0x9f, 9.0)), (2.0, -2.0, -1.0, 3.0));
    // Conversions: trapping and saturating.
    let conv = |op: &[u8], t: u8, r: u8, a: u64| run(&[t], &[r], &[], &cat(&[&[0x20, 0], op]), &[a]);
    assert_eq!(conv(&[0xaa], F64, I32, f64s(-3.9)), Ok(vec![0xffff_fffd]));
    assert_eq!(conv(&[0xaa], F64, I32, f64s(2147483648.0)), Err(Trap::IntegerOverflow));
    assert_eq!(conv(&[0xaa], F64, I32, f64s(-2147483648.9)), Ok(vec![0x8000_0000]));
    assert_eq!(conv(&[0xaa], F64, I32, f64s(f64::NAN)), Err(Trap::InvalidConversion));
    assert_eq!(conv(&[0xab], F64, I32, f64s(-0.9)), Ok(vec![0]));
    assert_eq!(conv(&[0xab], F64, I32, f64s(-1.0)), Err(Trap::IntegerOverflow));
    assert_eq!(conv(&[0xae], F32, I64, f32s(-9223372036854775808.0)), Ok(vec![1 << 63]));
    assert_eq!(conv(&[0xb0], F64, I64, f64s(9223372036854775808.0)), Err(Trap::IntegerOverflow));
    assert_eq!(conv(&[0xfc, 2], F64, I32, f64s(1e30)), Ok(vec![0x7fff_ffff]));
    assert_eq!(conv(&[0xfc, 2], F64, I32, f64s(f64::NAN)), Ok(vec![0]));
    assert_eq!(conv(&[0xfc, 3], F64, I32, f64s(-5.0)), Ok(vec![0]));
    assert_eq!(conv(&[0xfc, 7], F64, I64, f64s(1e30)), Ok(vec![u64::MAX]));
    assert_eq!(conv(&[0xb8], I32, F64, 0xffff_ffff), Ok(vec![f64s(4294967295.0)]));
    assert_eq!(conv(&[0xb7], I32, F64, 0xffff_ffff), Ok(vec![f64s(-1.0)]));
    assert_eq!(conv(&[0xb5], I64, F32, u64::MAX), Ok(vec![f32s(18446744073709551616.0)]));
    assert_eq!(conv(&[0xbb], F32, F64, f32s(0.5)), Ok(vec![f64s(0.5)]));
    assert_eq!(conv(&[0xbc], F32, I32, f32s(1.0)), Ok(vec![0x3f80_0000]));
    assert_eq!(conv(&[0xbf], I64, F64, 0x3ff0_0000_0000_0000), Ok(vec![f64s(1.0)]));
    // Comparisons with NaN are false, except ne.
    let cmp = |op: u8, a: f64, b: f64| run(&[F64, F64], &[I32], &[], &[0x20, 0, 0x20, 1, op], &[f64s(a), f64s(b)]).unwrap()[0];
    assert_eq!((cmp(0x61, f64::NAN, f64::NAN), cmp(0x62, f64::NAN, 1.0), cmp(0x63, 1.0, 2.0), cmp(0x66, 1.0, f64::NAN)), (0, 1, 1, 0));
}

#[test]
fn control_flow() {
    // The sum 1..=n with a loop and br_if.
    let sum = cat(&[
        &[0x02, 0x40, 0x03, 0x40],
        &[0x20, 0, 0x45, 0x0d, 1], // n == 0: leave
        &[0x20, 1, 0x20, 0, 0x6a, 0x21, 1], // acc += n
        &[0x20, 0],
        &i32c(1),
        &[0x6b, 0x21, 0], // n -= 1
        &[0x0c, 0, END, END, 0x20, 1],
    ]);
    assert_eq!(run(&[I32], &[I32], &[(1, I32)], &sum, &[100]), Ok(vec![5050]));
    // if / else with a result.
    let pick = cat(&[&[0x20, 0, 0x04, I32], &i32c(10), &[0x05], &i32c(20), &[END]]);
    assert_eq!(run(&[I32], &[I32], &[], &pick, &[1]), Ok(vec![10]));
    assert_eq!(run(&[I32], &[I32], &[], &pick, &[0]), Ok(vec![20]));
    // An if without else, and one whose arm leaves by a branch.
    let maybe = cat(&[&i32c(1), &[0x21, 1, 0x20, 0, 0x04, 0x40], &i32c(2), &[0x21, 1, END, 0x20, 1]]);
    assert_eq!(run(&[I32], &[I32], &[(1, I32)], &maybe, &[0]), Ok(vec![1]));
    assert_eq!(run(&[I32], &[I32], &[(1, I32)], &maybe, &[5]), Ok(vec![2]));
    // A branch out of a block takes the top value and drops what is under it.
    let carry = cat(&[&[0x02, I32], &i32c(1), &i32c(2), &i32c(3), &[0x0c, 0, END]]);
    assert_eq!(run(&[], &[I32], &[], &carry, &[]), Ok(vec![3]));
    // br_if that carries a value: taken or not, the value stays.
    let br_if = cat(&[&[0x02, I32], &i32c(9), &i32c(8), &[0x20, 0, 0x0d, 0, 0x1a, 0x1a], &i32c(4), &[END]]);
    assert_eq!(run(&[I32], &[I32], &[], &br_if, &[1]), Ok(vec![8]));
    assert_eq!(run(&[I32], &[I32], &[], &br_if, &[0]), Ok(vec![4]));
    // br_table: 0, 1, and anything else.
    let table = cat(&[
        &[0x02, 0x40, 0x02, 0x40, 0x02, 0x40, 0x20, 0, 0x0e, 2, 0, 1, 2, END],
        &i32c(100),
        &[0x0f, END],
        &i32c(101),
        &[0x0f, END],
        &i32c(102),
    ]);
    for (arg, want) in [(0, 100), (1, 101), (2, 102), (77, 102)] {
        assert_eq!(run(&[I32], &[I32], &[], &table, &[arg]), Ok(vec![want]));
    }
    // return from inside nested blocks, with values left under the result.
    let ret = cat(&[&i32c(1), &[0x02, 0x40], &i32c(2), &i32c(3), &[0x0f, END, 0x1a], &i32c(4)]);
    assert_eq!(run(&[], &[I32], &[], &ret, &[]), Ok(vec![3]));
    // select, plain and typed.
    let select = |op: &[u8], c: u64| run(&[I32], &[I64], &[], &cat(&[&i64c(5), &i64c(6), &[0x20, 0], op]), &[c]);
    assert_eq!((select(&[0x1b], 1), select(&[0x1b], 0), select(&[0x1c, 1, I64], 0)), (Ok(vec![5]), Ok(vec![6]), Ok(vec![6])));
    // local.tee, drop, nop.
    assert_eq!(run(&[I32], &[I32], &[(1, I32)], &[0x20, 0, 0x01, 0x22, 1, 0x1a, 0x20, 1], &[9]), Ok(vec![9]));
}

#[test]
fn blocks_with_parameters_and_many_results() {
    // Type 1 is (i32 i32) -> (i32 i32): a block that swaps, a function that returns two.
    let types = [func_type(&[I32, I32], &[I32, I32]), func_type(&[I32], &[I32]), func_type(&[], &[I32, I64, F64])];
    let swap = cat(&[&[0x20, 0, 0x20, 1, 0x02, 0, 0x21, 0, 0x21, 1, 0x20, 0, 0x20, 1, END]]);
    // A loop with a parameter: counts the value down to zero through the label.
    let count = cat(&[&[0x20, 0, 0x03, 1], &i32c(1), &[0x6b, 0x22, 0, 0x20, 0, 0x0d, 0, END]]);
    let three = cat(&[&i32c(1), &i64c(2), &[0x44], &3f64.to_le_bytes()]);
    // Calls the swap and subtracts: f(a, b) = b - a (and a second result, 0).
    let user = cat(&[&[0x20, 0, 0x20, 1, 0x10, 0, 0x6b]]);
    let bytes = funcs_module(&types, &[(0, &[], swap), (1, &[], count), (2, &[], three), (0, &[], cat(&[&user, &i32c(0)]))], &[]);
    let mut i = Inst::new(&bytes);
    assert_eq!(i.call("f0", &[1, 2]), Ok(vec![2, 1]));
    assert_eq!(i.call("f1", &[5]), Ok(vec![0]));
    assert_eq!(i.call("f2", &[]), Ok(vec![1, 2, f64s(3.0)]));
    assert_eq!(i.call("f3", &[10, 3]), Ok(vec![0xffff_fff9, 0])); // 3 - 10
}

#[test]
fn calls_and_recursion() {
    // f0: factorial of an i64, recursively. f1: calls itself for ever.
    let fact = cat(&[&[0x20, 0, 0x50, 0x04, I64], &i64c(1), &[0x05, 0x20, 0, 0x20, 0], &i64c(1), &[0x7d, 0x10, 0, 0x7e, END]]);
    let bytes = funcs_module(&[func_type(&[I64], &[I64]), func_type(&[], &[])], &[(0, &[], fact), (1, &[], vec![0x10, 1])], &[]);
    let mut i = Inst::new(&bytes);
    assert_eq!(i.call("f0", &[20]), Ok(vec![2432902008176640000]));
    assert_eq!(i.call("f1", &[]), Err(Trap::StackExhausted));
    // The store is usable after a trap.
    assert_eq!(i.call("f0", &[5]), Ok(vec![120]));
}

#[test]
fn memory() {
    let types = [func_type(&[I32, I32], &[]), func_type(&[I32], &[I32]), func_type(&[], &[I32]), func_type(&[I32], &[I64])];
    let funcs: &[(u32, &[(u32, u8)], Vec<u8>)] = &[
        (0, &[], vec![0x20, 0, 0x20, 1, 0x36, 2, 0]),    // f0: i32.store
        (1, &[], vec![0x20, 0, 0x28, 2, 0]),             // f1: i32.load
        (1, &[], vec![0x20, 0, 0x2c, 0, 1]),             // f2: i32.load8_s offset 1
        (2, &[], vec![0x3f, 0]),                         // f3: memory.size
        (1, &[], vec![0x20, 0, 0x40, 0]),                // f4: memory.grow
        (0, &[], vec![0x20, 0, 0x20, 1, 0x3b, 1, 0]),    // f5: i32.store16
        (3, &[], vec![0x20, 0, 0x34, 2, 0]),             // f6: i64.load32_s
        (1, &[], vec![0x20, 0, 0x2f, 0, 0]),             // f7: i32.load16_u
        (3, &[], vec![0x20, 0, 0x29, 3, 0]),             // f8: i64.load
    ];
    // One page, at most three; "hi!" at 16 from a data segment.
    let extra = [(5, vec_of(&[vec![1, 1, 3]])), (11, vec_of(&[cat(&[&[0], &i32c(16), &[END, 3], b"hi!"])]))];
    let mut i = Inst::new(&funcs_module(&types, funcs, &extra));
    assert_eq!(i.call("f1", &[16]), Ok(vec![0x0021_6968]));
    i.call("f0", &[0, 0xdead_beef]).unwrap();
    assert_eq!(i.call("f1", &[0]), Ok(vec![0xdead_beef]));
    assert_eq!(i.call("f2", &[0]), Ok(vec![0xffff_ffbe])); // 0xbe, sign extended
    assert_eq!(i.call("f7", &[2]), Ok(vec![0xdead]));
    assert_eq!(i.call("f6", &[0]), Ok(vec![0xffff_ffff_dead_beef]));
    i.call("f5", &[4, 0x1_2345]).unwrap();
    assert_eq!(i.call("f8", &[0]), Ok(vec![0x2345_dead_beef]));
    // The last four bytes are in bounds; one further is not, nor is a wrapped address.
    assert_eq!(i.call("f1", &[65532]), Ok(vec![0]));
    assert_eq!(i.call("f1", &[65533]), Err(Trap::MemoryOutOfBounds));
    assert_eq!(i.call("f2", &[0xffff_ffff]), Err(Trap::MemoryOutOfBounds));
    assert_eq!(i.call("f0", &[65533, 1]), Err(Trap::MemoryOutOfBounds));
    // Growing: up to the maximum, then -1.
    assert_eq!(i.call("f3", &[]), Ok(vec![1]));
    assert_eq!(i.call("f4", &[2]), Ok(vec![1]));
    assert_eq!(i.call("f4", &[1]), Ok(vec![0xffff_ffff]));
    assert_eq!(i.call("f3", &[]), Ok(vec![3]));
    assert_eq!(i.call("f1", &[3 * 65536 - 4]), Ok(vec![0]));
    let Extern::Memory(m) = ({
        let bytes = funcs_module(&types, funcs, &[(5, vec_of(&[vec![0, 1]])), (7, vec_of(&[export("mem", 2, 0)]))]);
        let j = Inst::new(&bytes);
        j.export("mem")
    }) else {
        panic!()
    };
    assert_eq!(m, 0);
}

#[test]
fn atomics_on_a_shared_memory_across_threads() {
    let types = [func_type(&[I32, I32], &[I32]), func_type(&[I32], &[I32]), func_type(&[I32, I32, I64], &[I32]), func_type(&[I32, I32, I32], &[I32])];
    let funcs: &[(u32, &[(u32, u8)], Vec<u8>)] = &[
        (0, &[], vec![0x20, 0, 0x20, 1, 0xfe, 0x1e, 2, 0]),            // f0: i32.atomic.rmw.add
        (1, &[], vec![0x20, 0, 0xfe, 0x10, 2, 0]),                     // f1: i32.atomic.load
        (2, &[], vec![0x20, 0, 0x20, 1, 0x20, 2, 0xfe, 1, 2, 0]),      // f2: memory.atomic.wait32
        (0, &[], vec![0x20, 0, 0x20, 1, 0xfe, 0, 2, 0]),               // f3: memory.atomic.notify
        (3, &[], vec![0x20, 0, 0x20, 1, 0x20, 2, 0xfe, 0x48, 2, 0]),   // f4: i32.atomic.rmw.cmpxchg
        (0, &[], vec![0x20, 0, 0x20, 1, 0xfe, 0x20, 0, 0]),            // f5: i32.atomic.rmw8.add_u
    ];
    // A shared memory of one page, at most two, exported as "mem".
    let mut exports: Vec<Vec<u8>> = (0..funcs.len()).map(|i| export(&format!("f{i}"), 0, i as u32)).collect();
    exports.push(export("mem", 2, 0));
    let extra = [(5, vec_of(&[vec![3, 1, 2]])), (7, vec_of(&exports))];
    let bytes = funcs_module(&types, funcs, &extra);
    let module = Rc::new(Module::new(&bytes).unwrap());
    let mut a = Store::new();
    let ia = a.instantiate(&module, &[], &mut NoHost).unwrap();
    let Some(&(_, Extern::Memory(ma))) = a.exports(ia).iter().find(|e| e.0 == "mem") else { panic!() };
    let block = a.memory_shared(ma).expect("a shared memory");
    // Misaligned and out-of-bounds atomics trap; a wait that is not equal returns 1, a timed-out one 2.
    let call = |s: &mut Store, i: u32, name: &str, args: &[u64]| {
        let Some(&(_, Extern::Func(f))) = s.exports(i).iter().find(|e| e.0 == name) else { panic!() };
        s.call(f, args, &mut NoHost)
    };
    assert_eq!(call(&mut a, ia, "f0", &[2, 1]), Err(Trap::UnalignedAtomic));
    assert_eq!(call(&mut a, ia, "f0", &[65536, 1]), Err(Trap::MemoryOutOfBounds));
    assert_eq!(call(&mut a, ia, "f2", &[0, 5, 0]), Ok(vec![1]));
    assert_eq!(call(&mut a, ia, "f2", &[0, 0, 1_000_000]), Ok(vec![2]));
    assert_eq!(call(&mut a, ia, "f4", &[0, 0, 7]), Ok(vec![0]));
    assert_eq!(call(&mut a, ia, "f4", &[0, 0, 9]), Ok(vec![7]));
    assert_eq!(call(&mut a, ia, "f5", &[4, 0x1ff]), Ok(vec![0]));
    assert_eq!(call(&mut a, ia, "f1", &[4]), Ok(vec![0xff]));
    assert_eq!(call(&mut a, ia, "f1", &[0]), Ok(vec![7]));
    // Other threads import the same block into stores of their own and add.
    let threads: Vec<_> = (0..3)
        .map(|_| {
            let (block, bytes) = (block.clone(), bytes.clone());
            std::thread::spawn(move || {
                let mut s = Store::new();
                let m = s.adopt_shared_memory(block, crate::Limits { min: 1, max: Some(2), idx64: false, shared: true });
                // The module imports nothing: call through a module that does.
                let _ = (m, bytes);
                let importer = module_importing_shared_memory();
                let importer = Rc::new(Module::new(&importer).unwrap());
                let i = s.instantiate(&importer, &[Extern::Memory(m)], &mut NoHost).unwrap();
                let Some(&(_, Extern::Func(add))) = s.exports(i).iter().find(|e| e.0 == "add") else { panic!() };
                for _ in 0..1000 {
                    s.call(add, &[8, 1], &mut NoHost).unwrap();
                }
                let Some(&(_, Extern::Func(notify))) = s.exports(i).iter().find(|e| e.0 == "notify") else { panic!() };
                s.call(notify, &[16, 1], &mut NoHost).unwrap();
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(call(&mut a, ia, "f1", &[8]), Ok(vec![3000]));
    // Growing on one side shows on the other.
    assert_eq!(a.memory_grow(ma, 1), Some(1));
    assert_eq!(block.len(), 2 * PAGE);
    assert_eq!(a.memory_grow(ma, 1), None);
}

/// (memory (import "m" "mem") 1 2 shared) with `add` (i32.atomic.rmw.add)
/// and `notify` exported.
fn module_importing_shared_memory() -> Vec<u8> {
    let types = vec_of(&[func_type(&[I32, I32], &[I32])]);
    let imports = vec_of(&[import("m", "mem", &[2, 3, 1, 2])]);
    let funcs = vec_of(&[leb(0), leb(0)]);
    let exports = vec_of(&[export("add", 0, 0), export("notify", 0, 1)]);
    let code = vec_of(&[body(&[], &[0x20, 0, 0x20, 1, 0xfe, 0x1e, 2, 0]), body(&[], &[0x20, 0, 0x20, 1, 0xfe, 0, 2, 0])]);
    module(&[(1, types), (2, imports), (3, funcs), (7, exports), (10, code)])
}

#[test]
fn bulk_memory() {
    let t3 = func_type(&[I32, I32, I32], &[]);
    let funcs: &[(u32, &[(u32, u8)], Vec<u8>)] = &[
        (0, &[], vec![0x20, 0, 0x20, 1, 0x20, 2, 0xfc, 10, 0, 0]), // f0: memory.copy
        (0, &[], vec![0x20, 0, 0x20, 1, 0x20, 2, 0xfc, 11, 0]),    // f1: memory.fill
        (0, &[], vec![0x20, 0, 0x20, 1, 0x20, 2, 0xfc, 8, 0, 0]),  // f2: memory.init of segment 0
        (1, &[], vec![0xfc, 9, 0]),                                // f3: data.drop
        (2, &[], vec![0x20, 0, 0x2d, 0, 0]),                       // f4: load8_u
    ];
    let extra = [(5, vec_of(&[vec![0, 1]])), (12, leb(1)), (11, vec_of(&[cat(&[&[1, 5], b"abcde"])]))];
    let mut i = Inst::new(&funcs_module(&[t3, func_type(&[], &[]), func_type(&[I32], &[I32])], funcs, &extra));
    let text = |i: &Inst, at: usize, n: usize| String::from_utf8_lossy(&i.store.memory(0)[at..at + n]).to_string();
    i.call("f2", &[10, 1, 3]).unwrap();
    assert_eq!(text(&i, 10, 3), "bcd");
    assert_eq!(i.call("f2", &[10, 3, 3]), Err(Trap::MemoryOutOfBounds));
    // Overlapping copies, both ways.
    i.call("f2", &[0, 0, 5]).unwrap();
    i.call("f0", &[1, 0, 4]).unwrap();
    assert_eq!(text(&i, 0, 5), "aabcd");
    i.call("f0", &[0, 1, 4]).unwrap();
    assert_eq!(text(&i, 0, 5), "abcdd");
    i.call("f1", &[1, 0x7a, 3]).unwrap();
    assert_eq!(text(&i, 0, 5), "azzzd");
    assert_eq!(i.call("f1", &[65535, 0, 2]), Err(Trap::MemoryOutOfBounds));
    assert_eq!(i.call("f0", &[65535, 0, 2]), Err(Trap::MemoryOutOfBounds));
    // At the very end, nothing may still be copied.
    assert_eq!(i.call("f0", &[65536, 0, 0]), Ok(vec![]));
    assert_eq!(i.call("f0", &[65537, 0, 0]), Err(Trap::MemoryOutOfBounds));
    // A dropped segment is empty.
    i.call("f3", &[]).unwrap();
    assert_eq!(i.call("f2", &[0, 0, 1]), Err(Trap::MemoryOutOfBounds));
    assert_eq!(i.call("f2", &[0, 0, 0]), Ok(vec![]));
    assert_eq!(i.call("f4", &[1]), Ok(vec![0x7a]));
}

#[test]
fn globals() {
    // Global 0: mutable i32 = 5. Global 1: immutable f64 = 2.5.
    let globals = vec_of(&[cat(&[&[I32, 1], &i32c(5), &[END]]), cat(&[&[F64, 0, 0x44], &2.5f64.to_le_bytes(), &[END]])]);
    let funcs: &[(u32, &[(u32, u8)], Vec<u8>)] = &[
        (0, &[], cat(&[&[0x23, 0], &i32c(1), &[0x6a, 0x24, 0, 0x23, 0]])), // f0: ++g0
        (1, &[], vec![0x23, 1]),
    ];
    let mut i = Inst::new(&funcs_module(&[func_type(&[], &[I32]), func_type(&[], &[F64])], funcs, &[(6, globals), (7, vec_of(&[export("f0", 0, 0), export("f1", 0, 1), export("g", 3, 0)]))]));
    assert_eq!(i.call("f0", &[]), Ok(vec![6]));
    assert_eq!(i.call("f0", &[]), Ok(vec![7]));
    assert_eq!(i.call("f1", &[]), Ok(vec![f64s(2.5)]));
    let Extern::Global(g) = i.export("g") else { panic!() };
    assert_eq!((i.store.global_get(g), i.store.global_type(g)), (7, GlobalType { ty: ValType::I32, mutable: true }));
    i.store.global_set(g, 40);
    assert_eq!(i.call("f0", &[]), Ok(vec![41]));
}

#[test]
fn tables_and_indirect_calls() {
    // Functions 0 and 1 are () -> i32; 2 is (i32) -> i32. Table 0 holds [f0, f1, f2, null].
    let types = [func_type(&[], &[I32]), func_type(&[I32], &[I32]), func_type(&[I32, I32], &[]), func_type(&[I32], &[FUNCREF]), func_type(&[I32, FUNCREF], &[I32])];
    let funcs: &[(u32, &[(u32, u8)], Vec<u8>)] = &[
        (0, &[], i32c(11)),
        (0, &[], i32c(22)),
        (1, &[], vec![0x20, 0]),
        (1, &[], vec![0x20, 0, 0x11, 0, 0]),                          // f3: call table[i] as () -> i32
        (2, &[], vec![0x20, 0, 0x20, 1, 0x25, 0, 0x26, 0]),            // f4: table[a] = table[b]
        (0, &[], vec![0xfc, 16, 0]),                                  // f5: table.size
        (3, &[], vec![0x20, 0, 0x25, 0]),                             // f6: table.get
        (4, &[], vec![0x20, 1, 0x20, 0, 0xfc, 15, 0]),                // f7: table.grow(n, ref)
        (1, &[], vec![0x20, 0, 0x25, 0, 0xd1]),                       // f8: is table[i] null?
        (0, &[], vec![0xd2, 1, 0xd1]),                                // f9: ref.func 1 is not null
        (2, &[], vec![0x20, 0, 0xd2, 0, 0x20, 1, 0xfc, 17, 0]),       // f10: table.fill(at, f0, n)
        (2, &[], cat(&[&[0x20, 0], &i32c(0), &[0x20, 1, 0xfc, 12, 1, 0]])), // f11: table.init from segment 1
        (2, &[], cat(&[&[0x20, 0, 0x20, 1], &i32c(2), &[0xfc, 14, 0, 0]])), // f12: table.copy two entries
        (0, &[], cat(&[&[0xfc, 13, 1], &i32c(0)])),                   // f13: elem.drop 1
    ];
    let extra = [
        (4, vec_of(&[vec![FUNCREF, 1, 4, 8]])),
        // Segment 0: active at 0 with f0 f1 f2. Segment 1: passive, [f1, f0].
        (9, vec_of(&[cat(&[&[0], &i32c(0), &[END, 3, 0, 1, 2]]), vec![1, 0, 2, 1, 0]])),
    ];
    let mut i = Inst::new(&funcs_module(&types, funcs, &extra));
    assert_eq!(i.call("f3", &[0]), Ok(vec![11]));
    assert_eq!(i.call("f3", &[1]), Ok(vec![22]));
    assert_eq!(i.call("f3", &[2]), Err(Trap::IndirectCallTypeMismatch));
    assert_eq!(i.call("f3", &[3]), Err(Trap::UninitializedElement));
    assert_eq!(i.call("f3", &[4]), Err(Trap::UndefinedElement));
    i.call("f4", &[3, 1]).unwrap();
    assert_eq!(i.call("f3", &[3]), Ok(vec![22]));
    assert_eq!(i.call("f4", &[4, 0]), Err(Trap::TableOutOfBounds));
    assert_eq!(i.call("f5", &[]), Ok(vec![4]));
    // A funcref's slot is the function's address plus one.
    assert_eq!(i.call("f6", &[1]), Ok(vec![2]));
    assert_eq!((i.call("f8", &[0]), i.call("f9", &[])), (Ok(vec![0]), Ok(vec![0])));
    // Grow by three entries holding f0, up to the maximum of eight; then no further.
    assert_eq!(i.call("f7", &[3, 1]), Ok(vec![4]));
    assert_eq!(i.call("f3", &[6]), Ok(vec![11]));
    assert_eq!(i.call("f7", &[2, 0]), Ok(vec![0xffff_ffff]));
    assert_eq!(i.call("f7", &[1, 0]), Ok(vec![7]));
    assert_eq!(i.call("f8", &[7]), Ok(vec![1]));
    i.call("f10", &[6, 2]).unwrap();
    assert_eq!(i.call("f3", &[7]), Ok(vec![11]));
    assert_eq!(i.call("f10", &[7, 2]), Err(Trap::TableOutOfBounds));
    i.call("f11", &[0, 2]).unwrap();
    assert_eq!((i.call("f3", &[0]), i.call("f3", &[1])), (Ok(vec![22]), Ok(vec![11])));
    i.call("f12", &[1, 0]).unwrap(); // [f1, f0, ..] -> [f1, f1, f0, ..]
    assert_eq!((i.call("f3", &[1]), i.call("f3", &[2])), (Ok(vec![22]), Ok(vec![11])));
    i.call("f13", &[]).unwrap();
    assert_eq!(i.call("f11", &[0, 1]), Err(Trap::TableOutOfBounds));
}

/// A host that adds its arguments, and for id 1 calls back into the store.
struct Adder {
    calls: Vec<(u32, Vec<u64>)>,
    callback: Option<u32>,
    stop_after: u32,
}

impl Host for Adder {
    fn call(&mut self, store: &mut Store, id: u32, ty: &FuncType, args: &[u64], results: &mut [u64]) -> Result<(), Trap> {
        self.calls.push((id, args.to_vec()));
        assert_eq!(args.len(), ty.params.len());
        match id {
            0 => results[0] = args.iter().sum(),
            1 => results[0] = store.call(self.callback.expect("set"), &[args[0]], self)?[0],
            _ => return Err(Trap::Host),
        }
        Ok(())
    }
    fn interrupted(&mut self) -> bool {
        self.stop_after = self.stop_after.saturating_sub(1);
        self.stop_after == 0
    }
}

#[test]
fn imports_and_the_host() {
    // Imports: env.add (i32 i32) -> i32, env.back (i32) -> i32, env.fail () -> ().
    let types = [func_type(&[I32, I32], &[I32]), func_type(&[I32], &[I32]), func_type(&[], &[])];
    let bytes = module(&[
        (1, vec_of(&types)),
        (2, vec_of(&[import("env", "add", &[0, 0]), import("env", "back", &[0, 1]), import("env", "fail", &[0, 2])])),
        (3, vec_of(&[leb(1), leb(1), leb(2), leb(2)])),
        (7, vec_of(&[export("viaAdd", 0, 3), export("double", 0, 4), export("fail", 0, 5), export("spin", 0, 6), export("viaBack", 0, 1)])),
        (
            10,
            vec_of(&[
                body(&[], &cat(&[&[0x20, 0], &i32c(100), &[0x10, 0]])), // 3: add(x, 100)
                body(&[], &[0x20, 0, 0x20, 0, 0x6a]),                  // 4: x + x
                body(&[], &[0x10, 2]),                                 // 5: fail()
                body(&[], &[0x03, 0x40, 0x0c, 0, END]),                // 6: loop for ever
            ]),
        ),
    ]);
    let m = Rc::new(Module::new(&bytes).unwrap_or_else(|e| panic!("{e}")));
    let mut store = Store::new();
    let mut host = Adder { calls: Vec::new(), callback: None, stop_after: u32::MAX };
    // Linking: too few imports, the wrong kind, the wrong signature.
    assert!(matches!(store.instantiate(&m, &[], &mut host), Err(InstantiateError::Link(_))));
    let add = store.new_host_func(FuncType { params: vec![ValType::I32; 2], results: vec![ValType::I32] }, 0);
    let back = store.new_host_func(FuncType { params: vec![ValType::I32], results: vec![ValType::I32] }, 1);
    let fail = store.new_host_func(FuncType::default(), 2);
    let g = store.new_global(GlobalType { ty: ValType::I32, mutable: false }, 0);
    let wrong_kind = store.instantiate(&m, &[Extern::Func(add), Extern::Global(g), Extern::Func(fail)], &mut host);
    assert!(matches!(wrong_kind, Err(InstantiateError::Link(s)) if s.contains("env.back") && s.contains("function")));
    let wrong_type = store.instantiate(&m, &[Extern::Func(add), Extern::Func(add), Extern::Func(fail)], &mut host);
    assert!(matches!(wrong_type, Err(InstantiateError::Link(s)) if s.contains("signature")));
    let id = store.instantiate(&m, &[Extern::Func(add), Extern::Func(back), Extern::Func(fail)], &mut host).unwrap();
    let get = |store: &Store, name: &str| match store.exports(id).iter().find(|e| e.0 == name).unwrap().1 {
        Extern::Func(f) => f,
        _ => panic!(),
    };
    assert_eq!(store.call(get(&store, "viaAdd"), &[5], &mut host), Ok(vec![105]));
    assert_eq!(host.calls, [(0, vec![5, 100])]);
    // An import that is exported again is the host function itself.
    assert_eq!(get(&store, "viaBack"), back);
    assert_eq!(store.host_func_id(back), Some(1));
    // The host calls back into the instance while it is being called.
    host.callback = Some(get(&store, "double"));
    assert_eq!(store.call(back, &[21], &mut host), Ok(vec![42]));
    assert_eq!(store.call(get(&store, "fail"), &[], &mut host), Err(Trap::Host));
    // A loop that never ends stops when the host says so.
    host.stop_after = 3;
    assert_eq!(store.call(get(&store, "spin"), &[], &mut host), Err(Trap::Interrupted));
}

#[test]
fn instances_share_what_they_import() {
    // Module A exports a memory, a mutable global, a table and a function.
    let a = module(&[
        (1, vec_of(&[func_type(&[], &[I32])])),
        (3, vec_of(&[leb(0)])),
        (4, vec_of(&[vec![FUNCREF, 0, 2]])),
        (5, vec_of(&[vec![0, 1]])),
        (6, vec_of(&[cat(&[&[I32, 1], &i32c(7), &[END]])])),
        (7, vec_of(&[export("mem", 2, 0), export("g", 3, 0), export("t", 1, 0), export("get", 0, 0)])),
        (10, vec_of(&[body(&[], &cat(&[&i32c(0), &[0x28, 2, 0, 0x23, 0, 0x6a]]))])), // mem[0] + g
    ]);
    // Module B imports them all, writes to them in its start function, and puts A's function in the table.
    let b = module(&[
        (1, vec_of(&[func_type(&[], &[I32]), func_type(&[], &[])])),
        (2, vec_of(&[import("a", "mem", &[2, 0, 1]), import("a", "g", &[3, I32, 1]), import("a", "t", &[1, FUNCREF, 0, 1]), import("a", "get", &[0, 0])])),
        (3, vec_of(&[leb(1), leb(0)])),
        (7, vec_of(&[export("viaTable", 0, 2)])),
        (8, leb(1)),
        (9, vec_of(&[cat(&[&[0], &i32c(1), &[END, 1, 0]])])),
        (
            10,
            vec_of(&[
                body(&[], &cat(&[&i32c(0), &i32c(30), &[0x36, 2, 0], &i32c(12), &[0x24, 0]])), // mem[0] = 30; g = 12
                body(&[], &cat(&[&i32c(1), &[0x11, 0, 0]])),                                    // call table[1]
            ]),
        ),
    ]);
    let mut store = Store::new();
    let a = store.instantiate(&Rc::new(Module::new(&a).unwrap()), &[], &mut NoHost).unwrap();
    let exports: Vec<Extern> = store.exports(a).iter().map(|e| e.1).collect();
    let b_module = Rc::new(Module::new(&b).unwrap_or_else(|e| panic!("{e}")));
    let b = store.instantiate(&b_module, &exports, &mut NoHost).unwrap();
    let Extern::Func(get) = exports[3] else { panic!() };
    assert_eq!(store.call(get, &[], &mut NoHost), Ok(vec![42]));
    let Extern::Func(via) = store.exports(b)[0].1 else { panic!() };
    assert_eq!(store.call(via, &[], &mut NoHost), Ok(vec![42]));
    // A table that is too small for what the import asks.
    let small = store.new_table(TableType { elem: ValType::FuncRef, limits: Limits::new(0, None) }, 0).unwrap();
    let r = store.instantiate(&b_module, &[exports[0], exports[1], Extern::Table(small), exports[3]], &mut NoHost);
    assert!(matches!(r, Err(InstantiateError::Link(s)) if s.contains("a.t")));
    // An immutable global where a mutable one is imported.
    let fixed = store.new_global(GlobalType { ty: ValType::I32, mutable: false }, 1);
    let r = store.instantiate(&b_module, &[exports[0], Extern::Global(fixed), exports[2], exports[3]], &mut NoHost);
    assert!(matches!(r, Err(InstantiateError::Link(s)) if s.contains("a.g")));
}

#[test]
fn segments_that_do_not_fit_trap() {
    let data = module(&[(5, vec_of(&[vec![0, 1]])), (11, vec_of(&[cat(&[&[0], &i32c(65535), &[END, 2, 1, 2]])]))]);
    let mut store = Store::new();
    assert_eq!(store.instantiate(&Rc::new(Module::new(&data).unwrap()), &[], &mut NoHost), Err(InstantiateError::Trap(Trap::MemoryOutOfBounds)));
    let elem = module(&[(1, vec_of(&[func_type(&[], &[])])), (3, vec_of(&[leb(0)])), (4, vec_of(&[vec![FUNCREF, 0, 1]])), (9, vec_of(&[cat(&[&[0], &i32c(1), &[END, 1, 0]])])), (10, vec_of(&[body(&[], &[])]))]);
    assert_eq!(store.instantiate(&Rc::new(Module::new(&elem).unwrap()), &[], &mut NoHost), Err(InstantiateError::Trap(Trap::TableOutOfBounds)));
    // A start function that traps.
    let start = module(&[(1, vec_of(&[func_type(&[], &[])])), (3, vec_of(&[leb(0)])), (8, leb(0)), (10, vec_of(&[body(&[], &[0x00])]))]);
    assert_eq!(store.instantiate(&Rc::new(Module::new(&start).unwrap()), &[], &mut NoHost), Err(InstantiateError::Trap(Trap::Unreachable)));
}

#[test]
fn externrefs_pass_through() {
    // f0 gives back its externref; f1 stores it in a table and reads it again.
    let types = [func_type(&[EXTERNREF], &[EXTERNREF]), func_type(&[EXTERNREF], &[I32])];
    let funcs: &[(u32, &[(u32, u8)], Vec<u8>)] = &[
        (0, &[], vec![0x20, 0]),
        (0, &[], cat(&[&i32c(0), &[0x20, 0, 0x26, 0], &i32c(0), &[0x25, 0]])),
        (1, &[], vec![0x20, 0, 0xd1]),
        (0, &[], vec![0xd0, EXTERNREF]),
    ];
    let mut i = Inst::new(&funcs_module(&types, funcs, &[(4, vec_of(&[vec![EXTERNREF, 0, 1]]))]));
    assert_eq!(i.call("f0", &[77]), Ok(vec![77]));
    assert_eq!(i.call("f1", &[1234]), Ok(vec![1234]));
    assert_eq!((i.call("f2", &[0]), i.call("f2", &[5]), i.call("f3", &[9])), (Ok(vec![1]), Ok(vec![0]), Ok(vec![0])));
}

#[test]
fn gc_arrays_i16() {
    // Type 0: (array (mut i16)) = 0x5e 0x77 0x01
    // Type 1: (i32) -> (anyref)
    // Type 2: (ref null 0, i32, i32) -> ()
    // Type 3: (ref null 0, i32) -> (i32)
    // Type 4: (arrayref) -> (i32)
    let arr_ty = vec![0x5e, 0x77, 0x01];
    let t1 = cat(&[&[0x60, 1, I32, 1, 0x6e]]);
    let t2 = cat(&[&[0x60, 3, 0x63, 0, I32, I32, 0]]);
    let t3 = cat(&[&[0x60, 2, 0x63, 0, I32, 1, I32]]);
    let t4 = cat(&[&[0x60, 1, 0x6a, 1, I32]]);
    let m = module(&[
        (1, vec_of(&[arr_ty, t1, t2, t3, t4])),
        (3, vec_of(&[leb(1), leb(2), leb(3), leb(4)])),
        (7, vec_of(&[export("make", 0, 0), export("set", 0, 1), export("get", 0, 2), export("len", 0, 3)])),
        (
            10,
            vec_of(&[
                body(&[], &[0x20, 0, 0xfb, 0x07, 0]),             // array.new_default 0
                body(&[], &[0x20, 0, 0x20, 1, 0x20, 2, 0xfb, 0x0e, 0]), // array.set 0
                body(&[], &[0x20, 0, 0x20, 1, 0xfb, 0x0d, 0]),    // array.get_u 0
                body(&[], &[0x20, 0, 0xfb, 0x0f]),                // array.len
            ]),
        ),
    ]);
    let mut inst = Inst::new(&m);
    let arr = inst.call("make", &[4]).unwrap()[0];
    assert_eq!(inst.call("len", &[arr]), Ok(vec![4]));
    assert_eq!(inst.call("set", &[arr, 2, 0x1234]), Ok(vec![]));
    assert_eq!(inst.call("get", &[arr, 2]), Ok(vec![0x1234]));
    assert_eq!(inst.call("get", &[arr, 0]), Ok(vec![0]));
    assert_eq!(inst.call("get", &[arr, 9]), Err(Trap::ArrayOutOfBounds));
    assert_eq!(inst.call("len", &[0]), Err(Trap::NullReference));
}

#[test]
fn suspend_and_resume_in_loop_and_catch() {
    struct SuspendHost {
        suspend_count: u32,
    }
    impl Host for SuspendHost {
        fn call(&mut self, _store: &mut Store, _id: u32, _ty: &FuncType, _args: &[u64], _results: &mut [u64]) -> Result<(), Trap> {
            self.suspend_count += 1;
            Err(Trap::Suspend)
        }
    }
    // Import f0: () -> (i32)
    // Export f1: () -> (i32) = f0() + f0() + 10
    let m = module(&[
        (1, vec_of(&[func_type(&[], &[I32])])),
        (2, vec_of(&[import("m", "next", &[0, 0])])),
        (3, vec_of(&[leb(0)])),
        (7, vec_of(&[export("run", 0, 1)])),
        (10, vec_of(&[body(&[], &cat(&[&[0x10, 0, 0x10, 0, 0x6a], &i32c(10), &[0x6a]]))])),
    ]);
    let mut store = Store::new();
    let host_f = store.new_host_func(FuncType { params: vec![], results: vec![ValType::I32] }, 0);
    let mut host = SuspendHost { suspend_count: 0 };
    let inst = store.instantiate(&Rc::new(Module::new(&m).unwrap()), &[Extern::Func(host_f)], &mut host).unwrap();
    let Extern::Func(run) = store.exports(inst)[0].1 else { panic!() };
    let crate::ExecResult::Suspended(s1) = store.call_resumable(run, &[], &mut host).unwrap() else { panic!("expected suspend 1") };
    let crate::ExecResult::Suspended(s2) = store.resume(s1, Ok(vec![7]), &mut host).unwrap() else { panic!("expected suspend 2") };
    let crate::ExecResult::Done(res) = store.resume(s2, Ok(vec![25]), &mut host).unwrap() else { panic!("expected done") };
    assert_eq!(res, vec![42]);
    assert_eq!(host.suspend_count, 2);
}

fn body_raw(locals: &[u8], code: &[u8]) -> Vec<u8> {
    let mut b = locals.to_vec();
    b.extend(code);
    b.push(END);
    cat(&[&leb(b.len() as u64), &b])
}

#[test]
fn gc_structs_and_packed_fields() {
    // Type 0: (struct (field (mut i32)) (field (mut i8)) (field i16))
    let st_ty = vec![0x5f, 3, I32, 1, 0x78, 1, 0x77, 0];
    let t1 = vec![0x60, 3, I32, I32, I32, 1, 0x64, 0];
    let t2 = vec![0x60, 0, 1, 0x64, 0];
    let t3 = vec![0x60, 1, 0x63, 0, 1, I32];
    let t4 = vec![0x60, 2, 0x63, 0, I32, 0];
    let m = module(&[
        (1, vec_of(&[st_ty.clone(), t1, t2, t3, t4.clone()])),
        (3, vec_of(&[leb(1), leb(2), leb(3), leb(3), leb(3), leb(3), leb(4)])),
        (
            7,
            vec_of(&[
                export("make", 0, 0),
                export("make_def", 0, 1),
                export("get0", 0, 2),
                export("get1s", 0, 3),
                export("get1u", 0, 4),
                export("get2s", 0, 5),
                export("set1", 0, 6),
            ]),
        ),
        (
            10,
            vec_of(&[
                body(&[], &[0x20, 0, 0x20, 1, 0x20, 2, 0xfb, 0x00, 0]),
                body(&[], &[0xfb, 0x01, 0]),
                body(&[], &[0x20, 0, 0xfb, 0x02, 0, 0]),
                body(&[], &[0x20, 0, 0xfb, 0x03, 0, 1]),
                body(&[], &[0x20, 0, 0xfb, 0x04, 0, 1]),
                body(&[], &[0x20, 0, 0xfb, 0x03, 0, 2]),
                body(&[], &[0x20, 0, 0x20, 1, 0xfb, 0x05, 0, 1]),
            ]),
        ),
    ]);
    let mut inst = Inst::new(&m);
    let s = inst.call("make", &[100, 0xff, 0x8000]).unwrap()[0];
    assert_eq!(inst.call("get0", &[s]), Ok(vec![100]));
    assert_eq!(inst.call("get1s", &[s]), Ok(vec![(-1i32) as u32 as u64]));
    assert_eq!(inst.call("get1u", &[s]), Ok(vec![255]));
    assert_eq!(inst.call("get2s", &[s]), Ok(vec![(-32768i32) as u32 as u64]));
    assert_eq!(inst.call("set1", &[s, 0x7f]), Ok(vec![]));
    assert_eq!(inst.call("get1s", &[s]), Ok(vec![127]));
    let def = inst.call("make_def", &[]).unwrap()[0];
    assert_eq!(inst.call("get0", &[def]), Ok(vec![0]));
    assert_eq!(inst.call("get1u", &[def]), Ok(vec![0]));
    assert_eq!(inst.call("get0", &[0]), Err(Trap::NullReference));

    // Mutating immutable field 2 must fail validation.
    let bad = module(&[
        (1, vec_of(&[st_ty, t4])),
        (3, vec_of(&[leb(1)])),
        (10, vec_of(&[body(&[], &[0x20, 0, 0x20, 1, 0xfb, 0x05, 0, 2])])),
    ]);
    assert!(Module::new(&bad).is_err());
}

#[test]
fn gc_i31_and_extern_convert() {
    let t0 = func_type(&[I32], &[I32]);
    let t1 = func_type(&[I32, I32], &[I32]);
    let m = module(&[
        (1, vec_of(&[t0, t1])),
        (3, vec_of(&[leb(0), leb(0), leb(0), leb(1), leb(0)])),
        (
            7,
            vec_of(&[
                export("s", 0, 0),
                export("u", 0, 1),
                export("roundtrip", 0, 2),
                export("eq", 0, 3),
                export("null_trap", 0, 4),
            ]),
        ),
        (
            10,
            vec_of(&[
                body(&[], &[0x20, 0, 0xfb, 0x1c, 0xfb, 0x1d]),
                body(&[], &[0x20, 0, 0xfb, 0x1c, 0xfb, 0x1e]),
                body(&[], &[0x20, 0, 0xfb, 0x1c, 0xfb, 0x1b, 0xfb, 0x1a, 0xfb, 0x16, 0x6c, 0xfb, 0x1d]),
                body(&[], &[0x20, 0, 0xfb, 0x1c, 0x20, 1, 0xfb, 0x1c, 0xd3]),
                body(&[], &[0xd0, 0x6c, 0xfb, 0x1e]),
            ]),
        ),
    ]);
    let mut inst = Inst::new(&m);
    assert_eq!(inst.call("s", &[42]), Ok(vec![42]));
    assert_eq!(inst.call("s", &[0x7fff_ffff]), Ok(vec![(-1i32) as u32 as u64]));
    assert_eq!(inst.call("u", &[0x7fff_ffff]), Ok(vec![0x7fff_ffff]));
    assert_eq!(inst.call("s", &[0x4000_0000]), Ok(vec![(-1_073_741_824i32) as u32 as u64]));
    assert_eq!(inst.call("roundtrip", &[(-123i32) as u32 as u64]), Ok(vec![(-123i32) as u32 as u64]));
    assert_eq!(inst.call("eq", &[7, 7]), Ok(vec![1]));
    assert_eq!(inst.call("eq", &[7, 8]), Ok(vec![0]));
    assert_eq!(inst.call("null_trap", &[0]), Err(Trap::NullReference));
}

#[test]
fn gc_array_bulk_and_segment_ops() {
    // Type 0: (array (mut i8))
    // Type 1: () -> (i32)
    let arr_ty = vec![0x5e, 0x78, 1];
    let fn_ty = func_type(&[], &[I32]);
    // Local 0: (ref null 0), Local 1: (ref null 0)
    let locals = [1, 2, 0x63, 0];
    let code = cat(&[
        // local 0 = array.new_data 0 0 (offset=1, len=3) -> [20, 30, 40]
        &i32c(1),
        &i32c(3),
        &[0xfb, 0x09, 0, 0, 0x21, 0],
        // local 1 = array.new_default 0 (len=4) -> [0, 0, 0, 0]
        &i32c(4),
        &[0xfb, 0x07, 0, 0x21, 1],
        // array.fill 0: local 1, d=0, val=5, n=4 -> [5, 5, 5, 5]
        &[0x20, 1],
        &i32c(0),
        &i32c(5),
        &i32c(4),
        &[0xfb, 0x10, 0],
        // array.copy 0 0: dst=local 1, d=1, src=local 0, s=0, n=3 -> [5, 20, 30, 40]
        &[0x20, 1],
        &i32c(1),
        &[0x20, 0],
        &i32c(0),
        &i32c(3),
        &[0xfb, 0x11, 0, 0],
        // array.init_data 0 0: local 1, d=0, s=0, n=1 -> [10, 20, 30, 40]
        &[0x20, 1],
        &i32c(0),
        &i32c(0),
        &i32c(1),
        &[0xfb, 0x12, 0, 0],
        // sum elements 0..4 = 10 + 20 + 30 + 40 = 100
        &[0x20, 1],
        &i32c(0),
        &[0xfb, 0x0d, 0, 0x20, 1],
        &i32c(1),
        &[0xfb, 0x0d, 0, 0x6a, 0x20, 1],
        &i32c(2),
        &[0xfb, 0x0d, 0, 0x6a, 0x20, 1],
        &i32c(3),
        &[0xfb, 0x0d, 0, 0x6a],
    ]);
    let m = module(&[
        (1, vec_of(&[arr_ty, fn_ty])),
        (3, vec_of(&[leb(1)])),
        (7, vec_of(&[export("run", 0, 0)])),
        (12, leb(1)),
        (10, vec_of(&[body_raw(&locals, &code)])),
        (11, vec_of(&[vec![1, 4, 10, 20, 30, 40]])),
    ]);
    let mut inst = Inst::new(&m);
    assert_eq!(inst.call("run", &[]), Ok(vec![100]));
}

#[test]
fn gc_subtyping_casts_and_rec_groups() {
    // Rec group: type 0 = (sub (struct (field i32))), type 1 = (sub 0 (struct (field i32) (field i32)))
    let rec_grp = vec![0x4e, 2, 0x50, 0, 0x5f, 1, I32, 0, 0x50, 1, 0, 0x5f, 2, I32, 0, I32, 0];
    let fn_ty = func_type(&[], &[I32]);
    // f0: allocate type 1 (10, 20), upcast to anyref, test against 0/1/struct/array, cast to 0 and get field 0.
    let f0 = cat(&[
        &i32c(10),
        &i32c(20),
        &[0xfb, 0x00, 1, 0x21, 0], // local 0 (anyref) = struct.new 1
        &[0x20, 0, 0xfb, 0x14, 0], // ref.test 0 -> 1
        &[0x20, 0, 0xfb, 0x14, 1, 0x6a], // + ref.test 1 -> 2
        &[0x20, 0, 0xfb, 0x14, 0x6b, 0x6a], // + ref.test struct -> 3
        &[0x20, 0, 0xfb, 0x14, 0x6a, 0x6a], // + ref.test array (0) -> 3
        &[0x20, 0, 0xfb, 0x16, 0, 0xfb, 0x02, 0, 0, 0x6a], // + (ref.cast 0).field0 (10) -> 13
    ]);
    // f1: allocate type 0 (7), cast to type 1 -> Trap::CastFailure
    let f1 = cat(&[&i32c(7), &[0xfb, 0x00, 0, 0xfb, 0x16, 1, 0xfb, 0x02, 1, 1]]);
    // f2: br_on_cast from anyref to (ref 1)
    let f2 = cat(&[
        &[0x02, 0x64, 1], // block (result (ref 1))
        &i32c(3),
        &i32c(99),
        &[0xfb, 0x00, 1],
        &[0xfb, 0x18, 0x01, 0, 0x6e, 1], // br_on_cast flags=1 (anyref -> (ref 1)) label 0
        &[0x00],                         // unreachable
        &[0x0b],                         // end
        &[0xfb, 0x02, 1, 1],             // struct.get 1 1 -> 99
    ]);
    let m = module(&[
        (1, vec_of(&[rec_grp, fn_ty])),
        (3, vec_of(&[leb(2), leb(2), leb(2)])),
        (7, vec_of(&[export("ok", 0, 0), export("fail", 0, 1), export("br_cast", 0, 2)])),
        (10, vec_of(&[body(&[(1, 0x6e)], &f0), body(&[], &f1), body(&[], &f2)])),
    ]);
    let mut inst = Inst::new(&m);
    assert_eq!(inst.call("ok", &[]), Ok(vec![13]));
    assert_eq!(inst.call("fail", &[]), Err(Trap::CastFailure));
    assert_eq!(inst.call("br_cast", &[]), Ok(vec![99]));
}

#[test]
fn typed_func_refs_and_branches() {
    let t0 = func_type(&[I32], &[I32]);
    let t1 = vec![0x60, 2, 0x63, 0, I32, 1, I32];
    let t2 = func_type(&[I32], &[I32]);
    // f0 (ty 0): x + 1
    let f0 = cat(&[&[0x20, 0], &i32c(1), &[0x6a]]);
    // f1 (ty 1): call_ref 0
    let f1 = vec![0x20, 1, 0x20, 0, 0x14, 0];
    // f2 (ty 1): return_call_ref 0
    let f2 = vec![0x20, 1, 0x20, 0, 0x15, 0];
    // f3 (ty 1): br_on_non_null -> calls ref if non-null else returns -1
    let f3 = cat(&[
        &[0x20, 1, 0x02, 0x64, 0, 0x20, 0, 0xd6, 0],
        &i32c(-1),
        &[0x0f, 0x0b, 0x14, 0],
    ]);
    // f4 (ty 1): br_on_null -> returns -2 if null else calls ref(-2)
    let f4 = cat(&[&[0x02, I32], &i32c(-2), &[0x20, 0, 0xd5, 0, 0x14, 0, 0x0b]]);
    // f5 (ty 2): ref.func 0 -> call_ref
    let f5 = vec![0x20, 0, 0xd2, 0, 0xd4, 0x14, 0];
    let m = module(&[
        (1, vec_of(&[t0, t1, t2])),
        (3, vec_of(&[leb(0), leb(1), leb(1), leb(1), leb(1), leb(2)])),
        (
            7,
            vec_of(&[
                export("inc", 0, 0),
                export("call_it", 0, 1),
                export("tail_it", 0, 2),
                export("br_nn", 0, 3),
                export("br_n", 0, 4),
                export("direct", 0, 5),
            ]),
        ),
        (10, vec_of(&[body(&[], &f0), body(&[], &f1), body(&[], &f2), body(&[], &f3), body(&[], &f4), body(&[], &f5)])),
    ]);
    let mut inst = Inst::new(&m);
    let fref = 1u64; // func 0 address + 1
    assert_eq!(inst.call("call_it", &[fref, 41]), Ok(vec![42]));
    assert_eq!(inst.call("call_it", &[0, 41]), Err(Trap::NullReference));
    assert_eq!(inst.call("tail_it", &[fref, 9]), Ok(vec![10]));
    assert_eq!(inst.call("br_nn", &[fref, 5]), Ok(vec![6]));
    assert_eq!(inst.call("br_nn", &[0, 5]), Ok(vec![(-1i32) as u32 as u64]));
    assert_eq!(inst.call("br_n", &[0, 0]), Ok(vec![(-2i32) as u32 as u64]));
    assert_eq!(inst.call("br_n", &[fref, 0]), Ok(vec![(-1i32) as u32 as u64]));
    assert_eq!(inst.call("direct", &[100]), Ok(vec![101]));
}

#[test]
fn try_table_non_null_exnref() {
    // Type 0: (i32) -> ()  (tag type)
    // Type 1: () -> (i32)
    // Type 2: () -> (i32, (ref exn))
    let t0 = func_type(&[I32], &[]);
    let t1 = func_type(&[], &[I32]);
    let t2 = vec![0x60, 0, 2, I32, 0x64, 0x69];
    let f0 = cat(&[
        &[0x02, 2],                 // block (type 2)
        &[0x1f, 0x40, 1, 1, 0, 0],  // try_table () [catch_ref 0 -> 0]
        &i32c(99),
        &[0x08, 0],                 // throw 0
        &[0x0b, 0x00, 0x0b],        // end try_table, unreachable, end block
        &[0x1a],                    // drop (ref exn), leaving 99
    ]);
    let m = module(&[
        (1, vec_of(&[t0, t1, t2])),
        (3, vec_of(&[leb(1)])),
        (13, vec_of(&[vec![0, 0]])), // tag 0 of type 0
        (7, vec_of(&[export("run", 0, 0)])),
        (10, vec_of(&[body(&[], &f0)])),
    ]);
    let mut inst = Inst::new(&m);
    assert_eq!(inst.call("run", &[]), Ok(vec![99]));
}
