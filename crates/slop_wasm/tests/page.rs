//! The module of the page test (`tests/page/`), built by rustc for
//! wasm32 with SIMD, run here without a browser: the same checks as the
//! page, so the interpreter's part can be tested on its own.

use slop_wasm::{Extern, FuncType, Host, ImportDesc, Module, Store, Trap};
use std::rc::Rc;

struct PageHost {
    logged: Vec<String>,
}

impl Host for PageHost {
    fn call(&mut self, store: &mut Store, id: u32, _: &FuncType, args: &[u64], results: &mut [u64]) -> Result<(), Trap> {
        match id {
            0 => {
                let (p, n) = (args[0] as usize, args[1] as usize);
                self.logged.push(String::from_utf8(store.memory(0)[p..p + n].to_vec()).unwrap());
            }
            _ => results[0] = (f64::from_bits(args[0]) * 2.0).to_bits(),
        }
        Ok(())
    }
}

#[test]
fn rust_built_module_runs() {
    let bytes = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/page/demo.wasm")).unwrap();
    let module = Rc::new(Module::new(&bytes).unwrap());
    let mut store = Store::new();
    let mut imports = Vec::new();
    for import in &module.imports {
        let ImportDesc::Func(ty) = import.desc else { panic!("imports only functions") };
        let id = if import.name == "log" { 0 } else { 1 };
        imports.push(Extern::Func(store.new_host_func(module.func_type_at(ty).unwrap().clone(), id)));
    }
    let mut host = PageHost { logged: Vec::new() };
    let inst = store.instantiate(&module, &imports, &mut host).unwrap();
    let export = |store: &Store, name: &str| match store.exports(inst).iter().find(|(n, _)| n == name).map(|e| e.1) {
        Some(Extern::Func(f)) => f,
        _ => panic!("no export {name}"),
    };
    let mut call = |store: &mut Store, name: &str, args: &[u64]| {
        let f = export(store, name);
        store.call(f, args, &mut host)
    };

    // A string through memory.
    let name = "Wörld".as_bytes();
    let p = call(&mut store, "alloc", &[name.len() as u64]).unwrap()[0] as usize;
    store.memory_mut(0)[p..p + name.len()].copy_from_slice(name);
    call(&mut store, "greet", &[p as u64, name.len() as u64]).unwrap();
    let (op, on) = (call(&mut store, "out_ptr", &[]).unwrap()[0] as usize, call(&mut store, "out_len", &[]).unwrap()[0] as usize);
    let greeting = String::from_utf8(store.memory(0)[op..op + on].to_vec()).unwrap();
    assert_eq!(greeting, "Hello, Wörld! ünïcödé ✓");

    assert_eq!(f64::from_bits(call(&mut store, "sum_doubles", &[100]).unwrap()[0]), 10100.0);
    assert_eq!(call(&mut store, "mul64", &[123_456_789, 1_000_000_007]).unwrap()[0], 123_456_789_864_197_523);

    // SIMD greyscale against the same sum done here.
    let count = 1003;
    let px = call(&mut store, "alloc", &[count * 4]).unwrap()[0] as usize;
    let img: Vec<u8> = (0..count as usize * 4).map(|i| ((i * 37 + 11) & 255) as u8).collect();
    store.memory_mut(0)[px..px + img.len()].copy_from_slice(&img);
    let mut want = img.clone();
    for i in 0..count as usize {
        let g = ((u32::from(want[i * 4]) * 77 + u32::from(want[i * 4 + 1]) * 150 + u32::from(want[i * 4 + 2]) * 29) >> 8) as u8;
        want[i * 4..i * 4 + 3].fill(g);
    }
    call(&mut store, "grey", &[px as u64, count]).unwrap();
    assert!(store.memory(0)[px..px + want.len()] == want[..]);

    assert_eq!(call(&mut store, "count_primes", &[5_000_000]).unwrap()[0], 348_513);
    assert!(matches!(call(&mut store, "checked_div", &[1, 0]), Err(Trap::Unreachable)));
    assert_eq!(call(&mut store, "checked_div", &[84, 2]).unwrap()[0], 42);
    assert_eq!(host.logged, [greeting]);
}
