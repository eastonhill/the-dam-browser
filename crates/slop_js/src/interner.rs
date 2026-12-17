//! Interned property names ("atoms") and the symbol table.

use crate::value::{Atom, JsStr, PropKey, Symbol, parse_index};
use crate::fxhash::FxHashMap;
use std::rc::Rc;

macro_rules! atoms {
    ($($id:ident = $s:expr,)*) => {
        #[allow(non_camel_case_types, dead_code, clippy::upper_case_acronyms)]
        enum Idx { $($id,)* }
        /// Pre-interned names with fixed indices.
        #[allow(dead_code)]
        pub mod atoms {
            use crate::value::Atom;
            $(pub const $id: Atom = Atom(super::Idx::$id as u32);)*
        }
        const NAMES: &[&str] = &[$($s,)*];
    };
}

atoms! {
    // Reserved words: keep contiguous, BREAK first, ENUM last.
    BREAK = "break", CASE = "case", CATCH = "catch", CLASS = "class", CONST = "const", CONTINUE = "continue",
    DEBUGGER = "debugger", DEFAULT = "default", DELETE = "delete", DO = "do", ELSE = "else", EXPORT = "export",
    EXTENDS = "extends", FALSE = "false", FINALLY = "finally", FOR = "for", FUNCTION = "function", IF = "if",
    IMPORT = "import", IN = "in", INSTANCEOF = "instanceof", NEW = "new", NULL = "null", RETURN = "return",
    SUPER = "super", SWITCH = "switch", THIS = "this", THROW = "throw", TRUE = "true", TRY = "try",
    TYPEOF = "typeof", VAR = "var", VOID = "void", WHILE = "while", WITH = "with", ENUM = "enum",
    // Strict-mode reserved: LET first, PUBLIC last.
    LET = "let", STATIC = "static", YIELD = "yield", IMPLEMENTS = "implements", INTERFACE = "interface",
    PACKAGE = "package", PRIVATE = "private", PROTECTED = "protected", PUBLIC = "public",
    AWAIT = "await", ASYNC = "async", OF = "of", GET = "get", SET = "set", AS = "as", FROM = "from",
    TARGET = "target", META = "meta", ARGUMENTS = "arguments", EVAL = "eval", UNDEFINED = "undefined",
    NAN = "NaN", INFINITY = "Infinity", EMPTY = "", USE_STRICT = "use strict",
    LENGTH = "length", PROTOTYPE = "prototype", CONSTRUCTOR = "constructor", NAME = "name", MESSAGE = "message",
    STACK = "stack", CAUSE = "cause", ERRORS = "errors", VALUE = "value", DONE = "done", NEXT = "next",
    WRITABLE = "writable", ENUMERABLE = "enumerable",
    CONFIGURABLE = "configurable", TO_STRING = "toString", VALUE_OF = "valueOf", TO_JSON = "toJSON", THEN = "then",
    CALLEE = "callee", CALLER = "caller", PROTO = "__proto__", INDEX = "index", INPUT = "input", GROUPS = "groups",
    INDICES = "indices", LAST_INDEX = "lastIndex", SOURCE = "source", FLAGS = "flags", GLOBAL = "global",
    IGNORE_CASE = "ignoreCase", MULTILINE = "multiline", DOT_ALL = "dotAll", UNICODE = "unicode", STICKY = "sticky",
    HAS_INDICES = "hasIndices", UNICODE_SETS = "unicodeSets", EXEC = "exec", RAW = "raw", JOIN = "join", STATUS = "status", REASON = "reason",
    RESOLVE = "resolve", REJECT = "reject", SIZE = "size", ADD = "add", HAS = "has", KEYS = "keys",
    APPLY = "apply", CALL = "call", CONSTRUCT = "construct", DEFINE_PROPERTY = "defineProperty",
    DELETE_PROPERTY = "deleteProperty", GET_OWN_PROPERTY_DESCRIPTOR = "getOwnPropertyDescriptor",
    GET_PROTOTYPE_OF = "getPrototypeOf", SET_PROTOTYPE_OF = "setPrototypeOf", IS_EXTENSIBLE = "isExtensible",
    OWN_KEYS = "ownKeys", PREVENT_EXTENSIONS = "preventExtensions", ANONYMOUS = "anonymous",
    FILE_NAME = "fileName", LINE_NUMBER = "lineNumber", COLUMN_NUMBER = "columnNumber",
    BYTE_LENGTH = "byteLength", BYTE_OFFSET = "byteOffset", BUFFER = "buffer",
    FULFILLED = "fulfilled", REJECTED = "rejected", STAR_DEFAULT = "*default*", USING = "using",
    // Hidden binding holding a statement list's DisposeCapability (cannot be written in source).
    DISPOSE_SLOT = "%dispose",
    // Hidden loop variable of `for (using x of y)`.
    USING_TMP = "%using",
    OBJECT = "object", BOOLEAN = "boolean", NUMBER = "number", STRING = "string", SYMBOL = "symbol", BIGINT = "bigint",
    TEST = "test", MATCH = "match", REPLACE = "replace",
    TO_LOWER_CASE = "toLowerCase", TO_UPPER_CASE = "toUpperCase",
}

pub const WELL_KNOWN_SYMBOLS: &[&str] = &[
    "Symbol.iterator",
    "Symbol.asyncIterator",
    "Symbol.hasInstance",
    "Symbol.toPrimitive",
    "Symbol.toStringTag",
    "Symbol.species",
    "Symbol.isConcatSpreadable",
    "Symbol.unscopables",
    "Symbol.match",
    "Symbol.matchAll",
    "Symbol.replace",
    "Symbol.search",
    "Symbol.split",
    "Symbol.dispose",
    "Symbol.asyncDispose",
];

/// Well-known symbols (fixed indices into the symbol table).
pub mod sym {
    use crate::value::Symbol;
    pub const ITERATOR: Symbol = Symbol(0);
    pub const ASYNC_ITERATOR: Symbol = Symbol(1);
    pub const HAS_INSTANCE: Symbol = Symbol(2);
    pub const TO_PRIMITIVE: Symbol = Symbol(3);
    pub const TO_STRING_TAG: Symbol = Symbol(4);
    pub const SPECIES: Symbol = Symbol(5);
    pub const IS_CONCAT_SPREADABLE: Symbol = Symbol(6);
    pub const UNSCOPABLES: Symbol = Symbol(7);
    pub const MATCH: Symbol = Symbol(8);
    pub const MATCH_ALL: Symbol = Symbol(9);
    pub const REPLACE: Symbol = Symbol(10);
    pub const SEARCH: Symbol = Symbol(11);
    pub const SPLIT: Symbol = Symbol(12);
    pub const DISPOSE: Symbol = Symbol(13);
    pub const ASYNC_DISPOSE: Symbol = Symbol(14);
}

#[derive(Clone)]
pub struct SymbolData {
    pub description: Option<JsStr>,
    /// Private names (`#x`) are symbols that never show up in reflection.
    pub private: bool,
}

pub struct Interner {
    /// Immutable shared base atom table (either `BASE_INTERNER` or `INIT_INTERNER`),
    /// cloned in O(1) per `Runtime::new()` with zero per-atom refcount churn.
    base_map: Rc<FxHashMap<JsStr, u32>>,
    base_strs: Rc<Vec<JsStr>>,
    /// Per-runtime extra atoms added after the shared base.
    map: FxHashMap<JsStr, u32>,
    extra_strs: Vec<JsStr>,
    /// True when seeded from `INIT_INTERNER` (all built-in atoms have fixed IDs).
    uses_snapshot: bool,
    pub symbols: Vec<SymbolData>,
    /// Symbol.for registry.
    pub registry: FxHashMap<JsStr, Symbol>,
    /// Approximate memory held by interned names (never freed).
    pub bytes: usize,
}

thread_local! {
    /// Pre-built base interner state (built-in atoms + well-known symbols) shared in O(1)
    /// via `Rc` across fresh `Runtime::new()` instances.
    static BASE_INTERNER: (Rc<FxHashMap<JsStr, u32>>, Rc<Vec<JsStr>>, Vec<SymbolData>, usize) = {
        let mut map = FxHashMap::with_capacity_and_hasher(NAMES.len() * 2, Default::default());
        let mut strs = Vec::with_capacity(NAMES.len());
        let mut bytes = 0usize;
        for (idx, &n) in NAMES.iter().enumerate() {
            let own = JsStr::new(n);
            bytes += own.len() * 2 + 96;
            strs.push(own.clone());
            map.insert(own, idx as u32);
        }
        let mut symbols = Vec::with_capacity(WELL_KNOWN_SYMBOLS.len() + 8);
        for &s in WELL_KNOWN_SYMBOLS {
            symbols.push(SymbolData { description: Some(JsStr::new(s)), private: false });
        }
        (Rc::new(map), Rc::new(strs), symbols, bytes)
    };
    /// Post-init interner snapshot (all built-in + prelude atoms) captured once after the first
    /// `Runtime::new()`, shared in O(1) via `Rc` on every subsequent `Runtime::new()` with zero
    /// hash-table or `JsStr` cloning/dropping. `symbols` and `registry` are still freshly cloned
    /// from `BASE_INTERNER` for 100% cross-realm isolation.
    static INIT_INTERNER: std::cell::OnceCell<(Rc<FxHashMap<JsStr, u32>>, Rc<Vec<JsStr>>, usize)> =
        const { std::cell::OnceCell::new() };
}

impl Default for Interner {
    fn default() -> Self {
        Self::new()
    }
}

impl Interner {
    pub fn new() -> Interner {
        BASE_INTERNER.with(|(map, strs, symbols, bytes)| Interner {
            base_map: Rc::clone(map),
            base_strs: Rc::clone(strs),
            map: FxHashMap::default(),
            extra_strs: Vec::new(),
            uses_snapshot: false,
            symbols: symbols.clone(),
            registry: FxHashMap::default(),
            bytes: *bytes,
        })
    }
    /// Creates an `Interner` pre-seeded with built-in + prelude atoms once available.
    pub(crate) fn new_for_runtime() -> Interner {
        INIT_INTERNER.with(|cell| {
            if let Some((map, strs, bytes)) = cell.get() {
                let symbols = BASE_INTERNER.with(|(_, _, s, _)| s.clone());
                Interner {
                    base_map: Rc::clone(map),
                    base_strs: Rc::clone(strs),
                    map: FxHashMap::default(),
                    extra_strs: Vec::new(),
                    uses_snapshot: true,
                    symbols,
                    registry: FxHashMap::default(),
                    bytes: *bytes,
                }
            } else {
                Interner::new()
            }
        })
    }
    /// Creates an `Interner` pre-seeded from `INIT_INTERNER` using the snapshot's symbols/registry directly.
    pub(crate) fn new_from_snapshot(
        symbols: Vec<SymbolData>,
        registry: FxHashMap<JsStr, Symbol>,
    ) -> Interner {
        INIT_INTERNER.with(|cell| {
            if let Some((map, strs, bytes)) = cell.get() {
                Interner {
                    base_map: Rc::clone(map),
                    base_strs: Rc::clone(strs),
                    map: FxHashMap::default(),
                    extra_strs: Vec::new(),
                    uses_snapshot: true,
                    symbols,
                    registry,
                    bytes: *bytes,
                }
            } else {
                let mut i = Interner::new();
                i.symbols = symbols;
                i.registry = registry;
                i
            }
        })
    }
    #[inline(always)]
    pub(crate) fn uses_init_snapshot(&self) -> bool {
        self.uses_snapshot
    }
    #[inline(always)]
    pub(crate) fn is_base_key(&self, k: PropKey) -> bool {
        match k {
            PropKey::Atom(a) => (a.0 as usize) < self.base_strs.len(),
            PropKey::Index(_) => true,
            PropKey::Sym(_) => false,
        }
    }
    /// Snapshots the post-init atom table once for subsequent `Runtime::new()` calls.
    pub(crate) fn snapshot_init(&self) {
        INIT_INTERNER.with(|cell| {
            let _ = cell.get_or_init(|| {
                let mut merged_map = (*self.base_map).clone();
                merged_map.extend(self.map.iter().map(|(k, &v)| (k.clone(), v)));
                let mut merged_strs = Vec::with_capacity(self.base_strs.len() + self.extra_strs.len());
                merged_strs.extend(self.base_strs.iter().cloned());
                merged_strs.extend(self.extra_strs.iter().cloned());
                (Rc::new(merged_map), Rc::new(merged_strs), self.bytes)
            });
        });
    }
    pub fn intern(&mut self, s: &JsStr) -> Atom {
        if let Some(&i) = self.base_map.get(s) {
            return Atom(i);
        }
        if !self.map.is_empty() {
            if let Some(&i) = self.map.get(s) {
                return Atom(i);
            }
        }
        // Store a flat private copy so that rope pieces are not kept alive.
        let own = JsStr::from_slice(s.as_slice());
        self.bytes += own.len() * 2 + 96;
        let i = (self.base_strs.len() + self.extra_strs.len()) as u32;
        self.extra_strs.push(own.clone());
        self.map.insert(own, i);
        Atom(i)
    }
    /// The atom for `s` if it has been interned (never adds one).
    pub fn lookup(&self, s: &JsStr) -> Option<Atom> {
        if let Some(&i) = self.base_map.get(s) {
            return Some(Atom(i));
        }
        if !self.map.is_empty() {
            return self.map.get(s).map(|&i| Atom(i));
        }
        None
    }
    pub fn intern_str(&mut self, s: &str) -> Atom {
        if s.len() <= 64 && s.is_ascii() {
            let mut buf = [0u16; 64];
            for (d, &b) in buf.iter_mut().zip(s.as_bytes()) {
                *d = b as u16;
            }
            return self.intern_units(&buf[..s.len()]);
        }
        self.intern(&JsStr::new(s))
    }
    pub fn intern_units(&mut self, s: &[u16]) -> Atom {
        // Look up without making a string first (the lexer interns every identifier).
        if let Some(&i) = self.base_map.get(s) {
            return Atom(i);
        }
        if !self.map.is_empty() {
            if let Some(&i) = self.map.get(s) {
                return Atom(i);
            }
        }
        let own = JsStr::from_slice(s);
        self.bytes += own.len() * 2 + 96;
        let i = (self.base_strs.len() + self.extra_strs.len()) as u32;
        self.extra_strs.push(own.clone());
        self.map.insert(own, i);
        Atom(i)
    }
    #[inline(always)]
    pub fn get(&self, a: Atom) -> &JsStr {
        let i = a.0 as usize;
        let blen = self.base_strs.len();
        if i < blen {
            &self.base_strs[i]
        } else {
            &self.extra_strs[i - blen]
        }
    }
    pub fn atom_string(&self, a: Atom) -> String {
        self.get(a).to_rust_string()
    }
    /// String -> property key (array index or atom).
    pub fn key(&mut self, s: &JsStr) -> PropKey {
        match parse_index(s.as_slice()) {
            Some(i) => PropKey::Index(i),
            None => PropKey::Atom(self.intern(s)),
        }
    }
    /// UTF-16 slice -> property key without allocating a temporary `JsStr`.
    #[inline]
    pub fn key_units(&mut self, s: &[u16]) -> PropKey {
        match parse_index(s) {
            Some(i) => PropKey::Index(i),
            None => PropKey::Atom(self.intern_units(s)),
        }
    }
    pub fn key_str(&mut self, s: &str) -> PropKey {
        if s.len() <= 64 && s.is_ascii() {
            let mut buf = [0u16; 64];
            for (d, &b) in buf.iter_mut().zip(s.as_bytes()) {
                *d = b as u16;
            }
            return self.key_units(&buf[..s.len()]);
        }
        self.key(&JsStr::new(s))
    }
    pub fn new_symbol(&mut self, description: Option<JsStr>, private: bool) -> Symbol {
        self.symbols.push(SymbolData { description, private });
        Symbol(self.symbols.len() as u32 - 1)
    }
    pub fn is_private(&self, s: Symbol) -> bool {
        self.symbols.get(s.0 as usize).map(|d| d.private).unwrap_or(false)
    }
    /// Key -> string (symbols give their description; used for messages and function names).
    pub fn key_to_str(&self, k: PropKey) -> JsStr {
        match k {
            PropKey::Index(i) => JsStr::new(&i.to_string()),
            PropKey::Atom(a) => self.get(a).clone(),
            PropKey::Sym(s) => {
                let d = self.symbols.get(s.0 as usize).and_then(|d| d.description.clone()).unwrap_or_else(JsStr::empty);
                JsStr::new(&format!("[{}]", d))
            }
        }
    }
}

pub fn is_reserved(a: Atom) -> bool {
    a.0 <= atoms::ENUM.0
}
pub fn is_strict_reserved(a: Atom) -> bool {
    a.0 >= atoms::LET.0 && a.0 <= atoms::PUBLIC.0
}
