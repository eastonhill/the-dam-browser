//! AST -> bytecode. Scopes are resolved statically to (environment hops, slot);
//! only globals, `with` bodies and unresolvable names are looked up by name.

use crate::ast::*;
use crate::bytecode::{EvalLevel, EvalScope, FuncProto, Op, Source, TemplateSite, UNMAPPED};
use crate::heap::Shape;
use crate::interner::{Interner, atoms};
use crate::lexer::SyntaxError;
use crate::value::{Atom, JsStr, Value, parse_index};
use std::collections::HashMap;
use std::rc::Rc;

/// Nesting limit while compiling (statements and expressions count apart):
/// a few times the parser's, so that what parses also compiles.
fn max_depth() -> u32 {
    crate::parser::max_nesting().saturating_mul(3).max(600)
}

type CResult<T> = Result<T, SyntaxError>;

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum Bind {
    Var,
    Let,
    Const,
    /// Name of a function expression: assignments are ignored (sloppy) or throw (strict).
    FuncName,
    /// Simple `catch (e)` parameter: lexical except Annex B.3.5 allows `var e` in direct eval.
    SimpleCatch,
}

struct Scope {
    vars: Vec<(Atom, u16, Bind)>,
    /// Name -> index in `vars`, built once a scope has many names (the
    /// function scope of a bundle wrapped in an IIFE can have thousands, and
    /// every reference is resolved against it).
    index: Option<crate::fxhash::FxHashMap<Atom, u32>>,
    has_env: bool,
    is_with: bool,
    /// True when sloppy direct `eval` may add dynamic bindings to this scope's `Env::eval_vars`.
    has_eval_vars: bool,
    /// Index of the PushEnv to patch with the final slot count.
    push_op: Option<usize>,
    /// Slots of this scope's environment (its variables that are not registers).
    env_slots: u16,
    /// Variables declared here that no closure can capture become registers.
    regs: bool,
    /// The first register of this scope, and how many it has.
    reg_base: u16,
    reg_count: u16,
    /// Index of the ClearRegs to patch with the register count.
    clear_op: Option<usize>,
}

/// Scopes with more names than this get a hash index.
const SCOPE_INDEX_MIN: usize = 12;

impl Scope {
    fn new(is_with: bool, push_op: Option<usize>) -> Scope {
        Scope { vars: Vec::new(), index: None, has_env: true, is_with, has_eval_vars: false, push_op, env_slots: 0, regs: false, reg_base: 0, reg_count: 0, clear_op: None }
    }
    /// Index in `vars` of `name`.
    #[inline]
    fn find(&self, name: Atom) -> Option<usize> {
        match &self.index {
            Some(ix) => ix.get(&name).map(|&i| i as usize),
            None => self.vars.iter().position(|v| v.0 == name),
        }
    }
    fn push(&mut self, v: (Atom, u16, Bind)) {
        self.vars.push(v);
        let i = self.vars.len() - 1;
        match &mut self.index {
            Some(ix) => {
                ix.insert(v.0, i as u32);
            }
            None if self.vars.len() > SCOPE_INDEX_MIN => {
                let mut ix = crate::fxhash::FxHashMap::default();
                for (j, w) in self.vars.iter().enumerate() {
                    ix.entry(w.0).or_insert(j as u32);
                }
                self.index = Some(ix);
            }
            None => {}
        }
    }
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum Target {
    Break(usize),
    Continue(usize),
    Return,
}

enum Ctl {
    Loop { labels: Vec<Atom>, breaks: Vec<usize>, continues: Vec<usize>, is_switch: bool },
    Label { label: Atom, breaks: Vec<usize> },
    Scope,
    Handler,
    Finally { entry_jumps: Vec<usize>, pending: Vec<(u32, Target)> },
    Iter { is_async: bool },
    Temp(u32),
}

enum Res {
    Local { hops: u16, slot: u16, bind: Bind },
    /// Immutable value captured directly from an enclosing `for (let ...)` register.
    Captured(Atom),
    /// A module's imported binding: index into its import entries.
    Import(u32),
    Global,
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum Mode {
    Assign,
    Init(VarKind),
}

struct FnState {
    ops: Vec<Op>,
    /// No instruction before this index may be fused with a later one: some
    /// jump target (or other recorded position) lies at or before it.
    barrier: usize,
    /// Extra operands of fused instructions (see `Op::GetLocalCheckedProp`).
    aux: Vec<u32>,
    consts: Vec<Value>,
    str_consts: HashMap<JsStr, u32>,
    funcs: Vec<Rc<FuncProto>>,
    obj_shapes: Vec<Rc<Shape>>,
    templates: Vec<TemplateSite>,
    regexes: Vec<(JsStr, JsStr)>,
    lines: Vec<(u32, u32)>,
    debug_locals: Vec<(Atom, u16)>,
    scopes: Vec<Scope>,
    ctl: Vec<Ctl>,
    kind: FuncKind,
    is_async: bool,
    is_gen: bool,
    strict: bool,
    has_closures: bool,
    /// The names a closure may capture this function's variables under
    /// (`Func::closure_names`); `None` where registers are not used at all
    /// (scripts, modules, class field code).
    captured: Option<Rc<crate::fxhash::FxHashSet<Atom>>>,
    /// Registers in use by the open scopes, and the most there have been.
    reg_top: u16,
    nregs: u16,
    /// Script code: expression statements set the completion value.
    completion: bool,
    /// Top-level declarations go to the global object / global lexical scope.
    is_script: bool,
    labels: Vec<Atom>,
    chains: Vec<Vec<usize>>,
    global_vars: Vec<Atom>,
    global_lex: Vec<(Atom, bool)>,
    /// Parameter slots aliased by a mapped arguments object (see `FuncProto::arg_map`).
    arg_map: Vec<u16>,
    /// Module scope only: imported names, with their import entry index.
    imports: Vec<(Atom, u32)>,
    /// Block-level function declarations that also assign the var binding (Annex B.3.3).
    annex_b: Vec<*const Func>,
    /// Index in `scopes` of this function's variable environment (0, or 1 with separate param scope).
    var_scope: usize,
    /// For direct eval code: index in caller's `EvalScope::levels` of the caller's var environment.
    direct_eval_var_env: Option<u16>,
    /// True when this function is a class field initializer or static block.
    is_field_init: bool,
    /// True while compiling parameter expressions of a function with non-simple parameters.
    in_param_expr: bool,
    /// True for non-strict direct eval code (shares caller's var environment).
    is_sloppy_eval: bool,
    global_fns: Vec<Atom>,
    global_annex_b: Vec<Atom>,
    /// Eval code: its global declarations are deletable.
    eval_code: bool,
    /// The scopes seen by each direct eval call (`Op::CallEval`).
    eval_scopes: Vec<Rc<EvalScope>>,
    call_names: Vec<(u32, Rc<str>)>,
    /// The name of the enclosing function that V8 puts before inferred
    /// names: a named function whose name starts with a capital letter.
    infer_prefix: Option<Rc<str>>,
    /// Active immutable register variable (`(name, reg_slot)`) eligible for capture-by-value
    /// by direct child closures in a `for (let x = ...)` loop without `Env`/`CopyEnv`.
    by_val_cap: Option<(Atom, u16)>,
    /// Inherited from immediate parent's `by_val_cap` while compiling a direct child closure.
    parent_cap: Option<(Atom, u16)>,
    /// Set to `true` when this child closure actually emitted `Op::GetCaptured`.
    used_parent_cap: bool,
    /// Set on the parent right after compiling a child function if it used `parent_cap`.
    last_fn_cap: Option<u16>,
}

pub struct Compiler<'a> {
    interner: &'a mut Interner,
    source: Rc<Source>,
    fns: Vec<FnState>,
    depth: u32,
    /// Id of the module being compiled (operand of the module opcodes).
    module: u32,
    /// Inferred names of anonymous function literals (see `infer_names`).
    inferred: HashMap<*const Func, Rc<str>>,
}

#[derive(Copy, Clone, PartialEq, Eq)]
pub enum ScriptKind {
    /// Top-level let/const/class become global lexical bindings.
    Script,
    /// Indirect eval: lexical declarations are local to the evaluation.
    Eval,
}

pub fn compile_script(prog: &Program, source: Rc<Source>, interner: &mut Interner, kind: ScriptKind) -> CResult<Rc<FuncProto>> {
    let mut c = Compiler { interner, source, fns: Vec::new(), depth: 0, module: 0, inferred: HashMap::new() };
    c.push_fn(FuncKind::Normal, false, false, prog.strict, true);
    c.f().completion = true;
    c.f().is_script = true;
    // Declarations.
    let mut vars = Vec::new();
    collect_vars(&prog.body, &mut vars, true, false);
    let mut fnames = Vec::new();
    for s in &prog.body {
        if let Some(f) = as_func_decl(s) {
            if let Some(n) = f.name {
                if !fnames.contains(&n) {
                    fnames.push(n);
                }
            }
        }
    }
    let lex = lexical_decls(&prog.body, true);
    let mut seen: Vec<Atom> = Vec::new();
    for (n, _) in &lex {
        if seen.contains(n) || vars.contains(n) || fnames.contains(n) {
            return Err(SyntaxError { msg: format!("Identifier '{}' has already been declared", c.interner.atom_string(*n)), pos: 0 });
        }
        seen.push(*n);
    }
    let annex: Vec<(*const Func, Atom)> = if prog.strict { Vec::new() } else { annex_b_fns(&prog.body, &seen) };
    if kind == ScriptKind::Eval {
        c.f().eval_code = true;
        for (n, b) in &lex {
            c.declare(*n, *b, 0)?;
        }
    } else {
        for (n, b) in &lex {
            c.f().global_lex.push((*n, *b == Bind::Const));
        }
    }
    c.f().annex_b = annex.iter().map(|(p, _)| *p).collect();
    if kind == ScriptKind::Eval && prog.strict {
        // Strict eval code: var and function declarations stay local.
        for v in vars.iter().chain(fnames.iter()) {
            c.declare(*v, Bind::Var, 0)?;
        }
    } else {
        for v in &vars {
            if !c.f().global_vars.contains(v) && !fnames.contains(v) {
                c.f().global_vars.push(*v);
            }
        }
        c.f().global_fns = fnames.clone();
        for (_, n) in &annex {
            if !vars.contains(n) && !fnames.contains(n) && !c.f().global_annex_b.contains(n) {
                c.f().global_annex_b.push(*n);
            }
        }
    }
    c.emit(Op::DeclGlobals);
    c.hoist_functions(&prog.body)?;
    c.stmts(&prog.body)?;
    c.emit(Op::ReturnRet);
    Ok(Rc::new(c.pop_fn(atoms::EMPTY, 0, 0, 0)))
}

/// Compiles a lone function (the Function constructor); the result is the function's own proto.
pub fn compile_function(func: &Rc<Func>, source: Rc<Source>, interner: &mut Interner) -> CResult<Rc<FuncProto>> {
    let mut c = Compiler { interner, source, fns: Vec::new(), depth: 0, module: 0, inferred: HashMap::new() };
    c.push_fn(FuncKind::Normal, false, false, false, true);
    c.f().is_script = true;
    let idx = c.function(func, None)?;
    let p = c.pop_fn(atoms::EMPTY, 0, 0, 0);
    Ok(p.funcs[idx as usize].clone())
}

/// A compiled module. Its top-level bindings live in one environment of
/// `nslots` slots that the runtime creates before linking, so that other
/// modules can bind to them; `init` and `body` are functions closing over it.
pub struct ModuleCode {
    /// Instantiates the hoisted function declarations (run at link time, so
    /// that modules in a cycle can call them before this module has run).
    pub init: Rc<FuncProto>,
    /// The module's statements; async if it uses top-level `await`.
    pub body: Rc<FuncProto>,
    pub nslots: u32,
    /// Module-scope bindings: (name, slot, lexical: in the TDZ until initialised).
    pub bindings: Vec<(Atom, u16, bool)>,
}

/// Compiles a program parsed with `parse_module`. `module` is the runtime's
/// id for it, baked into the import and `import.meta` opcodes.
pub fn compile_module(prog: &Program, source: Rc<Source>, interner: &mut Interner, module: u32) -> CResult<ModuleCode> {
    let mut c = Compiler { interner, source, fns: Vec::new(), depth: 0, module, inferred: HashMap::new() };
    let info = prog.module.as_deref();
    // The module scope: never run itself, only a scope for the two functions.
    c.push_fn(FuncKind::Normal, false, false, true, true);
    c.declare_module_scope(prog)?;
    // Instantiation: `this` (for arrows) and hoisted functions.
    c.push_fn(FuncKind::Normal, false, false, true, true);
    c.emit(Op::Undef);
    c.init_var(atoms::THIS, VarKind::Let);
    c.hoist_functions(&prog.body)?;
    for s in &prog.body {
        if let Stmt::ExportDefaultFunc(f) = s {
            let idx = c.function(f, Some(atoms::DEFAULT))?;
            c.emit(Op::Closure(idx));
            c.init_var(atoms::STAR_DEFAULT, VarKind::Let);
        }
    }
    c.emit(Op::Undef);
    c.emit(Op::Return);
    let init = Rc::new(c.pop_fn(atoms::EMPTY, 0, 0, 0));
    // Evaluation.
    let is_async = info.is_some_and(|m| m.has_await);
    c.push_fn(FuncKind::Normal, is_async, false, true, true);
    if is_async {
        c.emit(Op::GenStart);
    }
    c.stmts_disposing(&prog.body)?;
    c.emit(Op::Undef);
    c.emit(Op::Return);
    let body = Rc::new(c.pop_fn(atoms::EMPTY, 0, 0, 0));
    let scope = &c.fns[0].scopes[0];
    let bindings = scope.vars.iter().map(|(a, slot, b)| (*a, *slot, matches!(b, Bind::Let | Bind::Const))).collect::<Vec<_>>();
    Ok(ModuleCode { init, body, nslots: bindings.len() as u32, bindings })
}

impl<'a> Compiler<'a> {
    /// Declares a module's top-level bindings: imports, vars, functions,
    /// lexical declarations and `*default*`, with the early errors for clashes
    /// and for exports of undeclared names.
    fn declare_module_scope(&mut self, prog: &Program) -> CResult<()> {
        let dup = |c: &Compiler, n: Atom, pos: u32| -> CResult<()> { Err(SyntaxError { msg: format!("Identifier '{}' has already been declared", c.interner.atom_string(n)), pos }) };
        if let Some(info) = prog.module.as_deref() {
            for (i, e) in info.imports.iter().enumerate() {
                if self.f().imports.iter().any(|(a, _)| *a == e.local) {
                    return dup(self, e.local, e.pos);
                }
                self.f().imports.push((e.local, i as u32));
            }
        }
        let mut vars = Vec::new();
        collect_vars(&prog.body, &mut vars, true, false);
        // Top-level functions of a module are lexical declarations: unique,
        // and not also `var`s.
        let mut funcs: Vec<Atom> = Vec::new();
        for s in &prog.body {
            if let Some(n) = as_func_decl(s).and_then(|f| f.name) {
                if funcs.contains(&n) || vars.contains(&n) {
                    return dup(self, n, 0);
                }
                funcs.push(n);
            }
        }
        vars.extend(funcs);
        let mut lex = lexical_decls(&prog.body, true);
        for s in &prog.body {
            match s {
                Stmt::ExportDefault(..) => lex.push((atoms::STAR_DEFAULT, Bind::Let)),
                Stmt::ExportDefaultFunc(_) => vars.push(atoms::STAR_DEFAULT),
                _ => {}
            }
        }
        for v in &vars {
            if self.f().imports.iter().any(|(a, _)| a == v) || lex.iter().any(|(n, _)| n == v) {
                return dup(self, *v, 0);
            }
            self.declare(*v, Bind::Var, 0)?;
        }
        for (n, b) in &lex {
            if self.f().imports.iter().any(|(a, _)| a == n) {
                return dup(self, *n, 0);
            }
            self.declare(*n, *b, 0)?;
        }
        self.declare(atoms::THIS, Bind::Let, 0)?;
        if let Some(info) = prog.module.as_deref() {
            for (_, local, pos) in &info.exports {
                let known = self.f().imports.iter().any(|(a, _)| a == local) || (*local != atoms::THIS && self.f().scopes[0].find(*local).is_some());
                if !known {
                    let msg = format!("Export '{}' is not defined in module", self.interner.atom_string(*local));
                    return Err(SyntaxError { msg, pos: *pos });
                }
            }
        }
        Ok(())
    }
}

fn as_func_decl(s: &Stmt) -> Option<&Rc<Func>> {
    match s {
        Stmt::Func(f) => Some(f),
        Stmt::Labeled(_, b) => as_func_decl(b),
        _ => None,
    }
}

fn pattern_names(p: &Pattern, out: &mut Vec<Atom>) {
    match p {
        Pattern::Ident(a, _) => out.push(*a),
        Pattern::Expr(_) => {}
        Pattern::Array { elems, rest } => {
            for e in elems.iter().flatten() {
                pattern_names(&e.target, out);
            }
            if let Some(r) = rest {
                pattern_names(r, out);
            }
        }
        Pattern::Object { props, rest } => {
            for p in props {
                pattern_names(&p.target, out);
            }
            if let Some(r) = rest {
                pattern_names(r, out);
            }
        }
    }
}

/// `var` names declared in a statement list (not descending into functions).
/// With `annex_b`, function declarations nested in blocks also count (B.3.3).
fn collect_vars(stmts: &[Stmt], out: &mut Vec<Atom>, top: bool, annex_b: bool) {
    for s in stmts {
        collect_vars_stmt(s, out, top, annex_b);
    }
}

fn collect_vars_stmt(s: &Stmt, out: &mut Vec<Atom>, top: bool, annex_b: bool) {
    let add = |n: Atom, out: &mut Vec<Atom>| {
        if !out.contains(&n) {
            out.push(n);
        }
    };
    match s {
        Stmt::VarDecl(VarKind::Var, decls, _) => {
            let mut names = Vec::new();
            for (p, _) in decls {
                pattern_names(p, &mut names);
            }
            for n in names {
                add(n, out);
            }
        }
        Stmt::Func(f) => {
            if !top && annex_b {
                if let Some(n) = f.name {
                    add(n, out);
                }
            }
        }
        Stmt::If(_, a, b) => {
            collect_vars_stmt(a, out, false, annex_b);
            if let Some(b) = b {
                collect_vars_stmt(b, out, false, annex_b);
            }
        }
        Stmt::Block(b) => collect_vars(b, out, false, annex_b),
        Stmt::For { init, body, .. } => {
            if let Some(ForInit::Decl(VarKind::Var, decls)) = init {
                let mut names = Vec::new();
                for (p, _) in decls {
                    pattern_names(p, &mut names);
                }
                for n in names {
                    add(n, out);
                }
            }
            collect_vars_stmt(body, out, false, annex_b);
        }
        Stmt::ForIn { left, body, .. } | Stmt::ForOf { left, body, .. } => {
            if let ForLeft::Decl(VarKind::Var, p) = left {
                let mut names = Vec::new();
                pattern_names(p, &mut names);
                for n in names {
                    add(n, out);
                }
            }
            collect_vars_stmt(body, out, false, annex_b);
        }
        Stmt::While(_, b) | Stmt::DoWhile(b, _) | Stmt::With(_, b) => collect_vars_stmt(b, out, false, annex_b),
        Stmt::Labeled(_, b) => collect_vars_stmt(b, out, top, annex_b),
        Stmt::Try { block, handler, finalizer, .. } => {
            collect_vars(block, out, false, annex_b);
            if let Some(h) = handler {
                collect_vars(h, out, false, annex_b);
            }
            if let Some(f) = finalizer {
                collect_vars(f, out, false, annex_b);
            }
        }
        Stmt::Switch(_, cases) => {
            for c in cases {
                collect_vars(&c.body, out, false, annex_b);
            }
        }
        _ => {}
    }
}

/// Annex B.3.3: the plain function declarations nested in blocks (and switch
/// cases) of a function, script or eval body that also get a `var` binding in
/// the enclosing var scope. A declaration qualifies when replacing it with
/// `var F` would cause no early error: no enclosing block, loop head, switch
/// or destructured catch parameter declares `F` lexically, and `F` is not in
/// `outer` (the body's top-level lexical names and parameter names).
fn annex_b_fns(stmts: &[Stmt], outer: &[Atom]) -> Vec<(*const Func, Atom)> {
    fn names_of(lex: &[(Atom, Bind)]) -> Vec<Atom> {
        lex.iter().map(|(n, _)| *n).collect()
    }
    fn candidate(f: &Rc<Func>, encl: &[Atom], out: &mut Vec<(*const Func, Atom)>) {
        if let Some(n) = f.name {
            if !f.is_async && !f.is_generator && !encl.contains(&n) {
                out.push((Rc::as_ptr(f), n));
            }
        }
    }
    fn list(stmts: &[Stmt], encl: &mut Vec<Atom>, out: &mut Vec<(*const Func, Atom)>) {
        for s in stmts {
            if let Some(f) = as_func_decl(s) {
                candidate(f, encl, out);
            }
        }
        let n = encl.len();
        encl.extend(names_of(&lexical_decls(stmts, false)));
        for s in stmts {
            stmt(s, encl, out);
        }
        encl.truncate(n);
    }
    fn sub(s: &Stmt, encl: &mut Vec<Atom>, out: &mut Vec<(*const Func, Atom)>) {
        if let Stmt::Func(f) = s {
            candidate(f, encl, out);
        } else {
            stmt(s, encl, out);
        }
    }
    fn decl_names(decls: &[(Pattern, Option<Expr>)], out: &mut Vec<Atom>) {
        for (p, _) in decls {
            pattern_names(p, out);
        }
    }
    fn stmt(s: &Stmt, encl: &mut Vec<Atom>, out: &mut Vec<(*const Func, Atom)>) {
        let n = encl.len();
        match s {
            Stmt::Block(b) => list(b, encl, out),
            Stmt::If(_, a, b) => {
                sub(a, encl, out);
                if let Some(b) = b {
                    sub(b, encl, out);
                }
            }
            Stmt::For { init, body, .. } => {
                if let Some(ForInit::Decl(VarKind::Let | VarKind::Const, decls)) = init {
                    decl_names(decls, encl);
                }
                stmt(body, encl, out);
            }
            Stmt::ForIn { left, body, .. } | Stmt::ForOf { left, body, .. } => {
                if let ForLeft::Decl(VarKind::Let | VarKind::Const, p) = left {
                    pattern_names(p, encl);
                }
                stmt(body, encl, out);
            }
            Stmt::While(_, b) | Stmt::DoWhile(b, _) | Stmt::With(_, b) | Stmt::Labeled(_, b) => stmt(b, encl, out),
            Stmt::Try { block, param, handler, finalizer } => {
                list(block, encl, out);
                if let Some(h) = handler {
                    // A simple catch parameter does not block the var binding (B.3.4).
                    if let Some(p @ (Pattern::Array { .. } | Pattern::Object { .. })) = param {
                        pattern_names(p, encl);
                    }
                    list(h, encl, out);
                    encl.truncate(n);
                }
                if let Some(f) = finalizer {
                    list(f, encl, out);
                }
            }
            Stmt::Switch(_, cases) => {
                let mut all = Vec::new();
                for c in cases {
                    for s in &c.body {
                        if let Some(f) = as_func_decl(s) {
                            candidate(f, encl, out);
                        }
                    }
                    all.extend(names_of(&lexical_decls(&c.body, false)));
                }
                encl.extend(all);
                for c in cases {
                    for s in &c.body {
                        stmt(s, encl, out);
                    }
                }
            }
            _ => {}
        }
        encl.truncate(n);
    }
    let mut out = Vec::new();
    let mut encl = outer.to_vec();
    for s in stmts {
        stmt(s, &mut encl, &mut out);
    }
    out
}

/// let/const/class (and, in blocks, function) declarations directly in a statement list.
fn lexical_decls(stmts: &[Stmt], function_top: bool) -> Vec<(Atom, Bind)> {
    let mut out = Vec::new();
    for s in stmts {
        match s {
            Stmt::VarDecl(k @ (VarKind::Let | VarKind::Const), decls, _) => {
                let mut names = Vec::new();
                for (p, _) in decls {
                    pattern_names(p, &mut names);
                }
                for n in names {
                    out.push((n, if *k == VarKind::Const { Bind::Const } else { Bind::Let }));
                }
            }
            Stmt::Class(c) => {
                if let Some(n) = c.name {
                    out.push((n, Bind::Let));
                }
            }
            Stmt::Using(_, decls, _) => {
                for (p, _) in decls {
                    if let Pattern::Ident(n, _) = p {
                        out.push((*n, Bind::Const));
                    }
                }
                if !out.iter().any(|(n, _)| *n == atoms::DISPOSE_SLOT) {
                    out.push((atoms::DISPOSE_SLOT, Bind::Let));
                }
            }
            _ => {
                if !function_top {
                    if let Some(f) = as_func_decl(s) {
                        if let Some(n) = f.name {
                            // Only plain function declarations get Annex B.3.3.4 sloppy
                            // duplicate tolerance; async/generator functions are always lexical.
                            let bind = if f.is_async || f.is_generator { Bind::Let } else { Bind::Var };
                            out.push((n, bind));
                        }
                    }
                }
            }
        }
    }
    out
}

fn is_anon_fn(e: &Expr) -> bool {
    match e {
        Expr::Function(f) => f.name.is_none(),
        Expr::Class(c) => c.name.is_none(),
        Expr::Paren(i) => is_anon_fn(i),
        _ => false,
    }
}

/// Instruction fusion (a peephole pass run as instructions are emitted).
impl FnState {
    /// The last `n` instructions, if they may all be replaced (no jump target inside).
    fn tail(&self, n: usize) -> Option<&[Op]> {
        let len = self.ops.len();
        if len < n || len - n < self.barrier {
            return None;
        }
        Some(&self.ops[len - n..])
    }
    /// Replaces the last `n` instructions with `op`; returns its index.
    fn replace_tail(&mut self, n: usize, op: Op) -> usize {
        let start = self.ops.len() - n;
        self.ops.truncate(start);
        self.ops.push(op);
        // Source positions recorded inside the fused run now belong to its start.
        for l in self.lines.iter_mut().rev() {
            if l.0 as usize <= start {
                break;
            }
            l.0 = start as u32;
        }
        start
    }
    /// The register an instruction reads, if that is all it does.
    fn reg_read(op: &Op) -> Option<u16> {
        match *op {
            Op::GetLocal { slot, .. } | Op::GetLocalChecked { slot, .. } if slot & crate::bytecode::REG_FLAG != 0 => Some(slot & !crate::bytecode::REG_FLAG),
            _ => None,
        }
    }
    /// With `last` (a comparison-and-jump, or an arithmetic instruction not
    /// yet emitted) about to end the code: if its right operand is a
    /// register, an integer or a number constant, puts a register fast path
    /// in front of the operands: `Op::CmpRR`, `Op::ArithRR`, ... if the left
    /// operand is a register too, `Op::CmpTR`, `Op::ArithTR`, ... (left
    /// operand on the stack) if not. `last_emitted` says whether `last` is
    /// already the final instruction. True if a fast path was inserted
    /// (every later index moved up by one).
    fn insert_fast_path(&mut self, last: Op, last_emitted: bool) -> bool {
        enum Right {
            Reg(u16),
            Int(i32),
            Const(u32),
        }
        let cmp = matches!(last, Op::JumpIfNotCmp { .. });
        let right = |s: &FnState, op: &Op| match (Self::reg_read(op), *op) {
            (Some(b), _) => Some(Right::Reg(b)),
            (None, Op::Int(imm)) => Some(Right::Int(imm)),
            (None, Op::Const(k)) if matches!(s.consts.get(k as usize), Some(Value::Number(_))) => Some(Right::Const(k)),
            _ => None,
        };
        let e = last_emitted as usize;
        // Both operands are single instructions and the left one a register?
        let two = self.tail(2 + e).and_then(|t| Some((Self::reg_read(&t[0])?, right(self, &t[1])?)));
        let (n, fast) = match two {
            Some((a, Right::Reg(b))) => (2, if cmp { Op::CmpRR { a, b } } else { Op::ArithRR { a, b } }),
            Some((a, Right::Int(imm))) => (2, if cmp { Op::CmpRI { a, imm } } else { Op::ArithRI { a, imm } }),
            Some((a, Right::Const(k))) => (2, if cmp { Op::CmpRK { a, k } } else { Op::ArithRK { a, k } }),
            None => match self.tail(1 + e).and_then(|t| right(self, &t[0])) {
                Some(Right::Reg(b)) => (1, if cmp { Op::CmpTR { b } } else { Op::ArithTR { b } }),
                Some(Right::Int(imm)) => (1, if cmp { Op::CmpTI { imm } } else { Op::ArithTI { imm } }),
                Some(Right::Const(k)) => (1, if cmp { Op::CmpTK { k } } else { Op::ArithTK { k } }),
                None => return false,
            },
        };
        let at = self.ops.len() - n - e;
        self.ops.insert(at, fast);
        for l in self.lines.iter_mut().rev() {
            if l.0 as usize <= at {
                break;
            }
            l.0 += 1;
        }
        true
    }
    /// Tries to merge `op` with the instructions just before it. `Some(index)`:
    /// it was merged and the fused instruction sits at `index`.
    fn fuse(&mut self, op: Op) -> Option<usize> {
        if crate::bytecode::fast_arith(&op, 1.0, 1.0).is_some() && self.insert_fast_path(op, false) {
            self.ops.push(op);
            return Some(self.ops.len() - 1);
        }
        let (n, fused) = match op {
            Op::Pop => match self.tail(5).unwrap_or(&[]) {
                // Statement `x++` / `x--`.
                &[Op::GetLocal { hops, slot }, Op::ToNumeric, Op::Dup, inc @ (Op::Inc | Op::Dec), Op::SetLocal { hops: h2, slot: s2 }]
                    if hops == h2 && slot == s2 =>
                {
                    (5, Self::inc_local(inc, hops, slot, u32::MAX))
                }
                &[Op::GetLocalChecked { hops, slot, name }, Op::ToNumeric, Op::Dup, inc @ (Op::Inc | Op::Dec), Op::SetLocalChecked { hops: h2, slot: s2, .. }]
                    if hops == h2 && slot == s2 =>
                {
                    (5, Self::inc_local(inc, hops, slot, name))
                }
                _ => match self.tail(2).unwrap_or(&[]) {
                    // Assignment as a statement: drop the copy of the value.
                    &[Op::Dup, set @ (Op::SetLocal { .. } | Op::SetLocalChecked { .. })] => {
                        self.replace_tail(2, set);
                        return Some(self.fuse_inc_prefix().unwrap_or(self.ops.len() - 1));
                    }
                    _ => match self.tail(1)? {
                        &[Op::SetProp(name)] => (1, Op::SetPropPop(name)),
                        [Op::SetElem] => (1, Op::SetElemPop),
                        _ => return None,
                    },
                },
            },
            Op::GetProp(name) => match self.tail(1)? {
                &[Op::GetLocal { hops, slot }] => (1, Op::GetLocalProp { hops, slot, name }),
                &[Op::GetLocalChecked { hops, slot, name: var }] => {
                    let aux = self.aux.len() as u32;
                    self.aux.push(var);
                    self.aux.push(name);
                    (1, Op::GetLocalCheckedProp { hops, slot, aux })
                }
                _ => return None,
            },
            Op::Swap => match self.tail(2)? {
                &[Op::Dup, Op::GetProp(name)] => (2, Op::GetMethod(name)),
                _ => return None,
            },
            Op::JumpIfFalse(target) => {
                let cmp = match self.tail(1)? {
                    [Op::Lt] => 0,
                    [Op::Gt] => 1,
                    [Op::Le] => 2,
                    [Op::Ge] => 3,
                    [Op::StrictEq] => 4,
                    [Op::StrictNe] => 5,
                    _ => return None,
                };
                let jump = Op::JumpIfNotCmp { cmp, target };
                let at = self.replace_tail(1, jump);
                return Some(at + self.insert_fast_path(jump, true) as usize);
            }
            _ => return None,
        };
        Some(self.replace_tail(n, fused))
    }
    fn inc_local(inc: Op, hops: u16, slot: u16, name: u32) -> Op {
        if matches!(inc, Op::Inc) { Op::IncLocal { hops, slot, name } } else { Op::DecLocal { hops, slot, name } }
    }
    /// Statement `++x` / `--x`, once its `Dup; Set; Pop` tail has been merged.
    fn fuse_inc_prefix(&mut self) -> Option<usize> {
        let fused = match self.tail(3)? {
            &[Op::GetLocal { hops, slot }, inc @ (Op::Inc | Op::Dec), Op::SetLocal { hops: h2, slot: s2 }] if hops == h2 && slot == s2 => {
                Self::inc_local(inc, hops, slot, u32::MAX)
            }
            &[Op::GetLocalChecked { hops, slot, name }, inc @ (Op::Inc | Op::Dec), Op::SetLocalChecked { hops: h2, slot: s2, .. }]
                if hops == h2 && slot == s2 =>
            {
                Self::inc_local(inc, hops, slot, name)
            }
            _ => return None,
        };
        Some(self.replace_tail(3, fused))
    }
}

impl<'a> Compiler<'a> {
    fn f(&mut self) -> &mut FnState {
        let n = self.fns.len() - 1;
        &mut self.fns[n]
    }
    fn push_fn(&mut self, kind: FuncKind, is_async: bool, is_gen: bool, strict: bool, has_closures: bool) {
        self.fns.push(FnState {
            ops: Vec::new(),
            barrier: 0,
            aux: Vec::new(),
            consts: Vec::new(),
            str_consts: HashMap::new(),
            funcs: Vec::new(),
            obj_shapes: Vec::new(),
            templates: Vec::new(),
            regexes: Vec::new(),
            lines: Vec::new(),
            debug_locals: Vec::new(),
            scopes: vec![Scope::new(false, None)],
            ctl: Vec::new(),
            kind,
            is_async,
            is_gen,
            strict,
            has_closures,
            captured: None,
            reg_top: 0,
            nregs: 0,
            completion: false,
            is_script: false,
            labels: Vec::new(),
            chains: Vec::new(),
            global_vars: Vec::new(),
            global_lex: Vec::new(),
            arg_map: Vec::new(),
            imports: Vec::new(),
            annex_b: Vec::new(),
            var_scope: 0,
            direct_eval_var_env: None,
            is_field_init: false,
            in_param_expr: false,
            is_sloppy_eval: false,
            global_fns: Vec::new(),
            global_annex_b: Vec::new(),
            eval_code: false,
            eval_scopes: Vec::new(),
            call_names: Vec::new(),
            infer_prefix: None,
            by_val_cap: None,
            parent_cap: None,
            used_parent_cap: false,
            last_fn_cap: None,
        });
    }
    fn pop_fn(&mut self, name: Atom, length: u32, start: u32, end: u32) -> FuncProto {
        let n = self.fns.len() - 1;
        let mut s = self.fns.remove(n);
        let mut ics = crate::bytecode::attach_ics(&mut s.ops, &mut s.aux);
        let (mut param_slots, entry_pc, needs_args) = crate::bytecode::param_prologue(&s.ops);
        crate::bytecode::to_registers(&mut s.ops);
        // Trim spare Vec capacity on every compiled function: large bundles
        // compile tens of thousands of functions and never mutate them again.
        s.ops.shrink_to_fit();
        ics.shrink_to_fit();
        param_slots.shrink_to_fit();
        s.aux.shrink_to_fit();
        s.consts.shrink_to_fit();
        s.funcs.shrink_to_fit();
        s.obj_shapes.shrink_to_fit();
        s.templates.shrink_to_fit();
        s.regexes.shrink_to_fit();
        s.lines.shrink_to_fit();
        s.call_names.shrink_to_fit();
        // Code run by a direct eval can make closures over these environments.
        let no_env = s.scopes.first().is_some_and(|sc| !sc.has_env);
        let allocates_env = !no_env || s.ops.iter().any(|op| matches!(op, Op::PushEnv(_) | Op::PushWith | Op::CopyEnv));
        let env_local = allocates_env && s.eval_scopes.is_empty() && s.funcs.is_empty() && !needs_args && !s.is_async && !s.is_gen && !s.is_script && matches!(s.kind, FuncKind::Normal | FuncKind::Arrow | FuncKind::Method | FuncKind::Getter | FuncKind::Setter | FuncKind::ClassCtor);
        let upval_fast = crate::bytecode::detect_upval_fast(&s.ops, no_env, s.nregs as u32, &param_slots, needs_args, entry_pc, s.kind, s.is_async, s.is_gen);
        let fast_reg_call = crate::bytecode::detect_fast_reg_call(no_env, s.nregs as u32, &param_slots, needs_args, s.kind, s.is_async, s.is_gen, upval_fast);
        // SLOP_DUMP_BYTECODE: print each function's instructions as it is compiled.
        static DUMP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *DUMP.get_or_init(|| std::env::var_os("SLOP_DUMP_BYTECODE").is_some()) {
            eprintln!("== fn @{start}..{end} nregs={} nslots={} no_env={no_env} entry={entry_pc} fast_reg_call={fast_reg_call} needs_args={needs_args}", s.nregs, s.scopes.first().map(|sc| sc.env_slots).unwrap_or(0));
            for (i, op) in s.ops.iter().enumerate() {
                eprintln!("  {i:4} {op:?}");
            }
        }
        let mut local_names: Vec<(Atom, u16)> = s
            .scopes
            .first()
            .map(|sc| sc.vars.iter().map(|&(a, slot, _)| (a, slot)).collect())
            .unwrap_or_default();
        for &(a, slot) in &s.debug_locals {
            if !local_names.iter().any(|&(existing, _)| existing == a) {
                local_names.push((a, slot));
            }
        }
        local_names.shrink_to_fit();
        FuncProto {
            param_slots,
            entry_pc,
            needs_args,
            env_local,
            ops: s.ops,
            ics,
            aux: s.aux,
            consts: s.consts,
            funcs: s.funcs,
            obj_shapes: s.obj_shapes,
            templates: s.templates,
            regexes: s.regexes,
            name,
            nslots: s.scopes.first().map(|sc| sc.env_slots as u32).unwrap_or(0),
            nregs: s.nregs as u32,
            no_env,
            length,
            kind: s.kind,
            strict: s.strict,
            is_async: s.is_async,
            is_generator: s.is_gen,
            source: self.source.clone(),
            src_start: start,
            src_end: end,
            lines: s.lines,
            local_names,
            global_vars: s.global_vars,
            global_lex: s.global_lex,
            arg_map: s.arg_map,
            global_fns: s.global_fns,
            global_annex_b: s.global_annex_b,
            eval_code: s.eval_code,
            eval_scopes: s.eval_scopes,
            call_names: s.call_names,
            inferred_name: None,
            hotness: std::cell::Cell::new(0),
            upval_fast,
            fast_reg_call,
            #[cfg(target_arch = "x86_64")]
            jit: std::cell::RefCell::new(crate::jit::JitState::Uncompiled),
        }
    }
    fn err<T>(&self, msg: &str, pos: u32) -> CResult<T> {
        Err(SyntaxError { msg: msg.to_string(), pos })
    }
    fn emit(&mut self, op: Op) -> usize {
        let f = self.f();
        if let Some(at) = f.fuse(op) {
            return at;
        }
        f.ops.push(op);
        f.ops.len() - 1
    }
    /// The current position, as a jump target: later instructions are not fused
    /// with earlier ones across it.
    fn here(&mut self) -> u32 {
        let f = self.f();
        f.barrier = f.ops.len();
        f.ops.len() as u32
    }
    fn patch(&mut self, at: usize) {
        let t = self.here();
        self.f().ops[at].set_target(t);
    }
    fn patch_to(&mut self, at: usize, t: u32) {
        self.f().ops[at].set_target(t);
    }
    fn mark(&mut self, pos: u32) {
        let pc = self.f().ops.len() as u32;
        let f = self.f();
        if let Some(last) = f.lines.last_mut() {
            if last.0 == pc {
                last.1 = pos;
                return;
            }
            if last.1 == pos {
                return;
            }
        }
        f.lines.push((pc, pos));
    }
    fn str_const(&mut self, s: &JsStr) -> u32 {
        let f = self.f();
        if let Some(&i) = f.str_consts.get(s) {
            return i;
        }
        f.consts.push(Value::String(s.clone()));
        let i = f.consts.len() as u32 - 1;
        f.str_consts.insert(s.clone(), i);
        i
    }
    fn emit_str(&mut self, s: &JsStr) {
        let i = self.str_const(s);
        self.emit(Op::Const(i));
    }
    fn emit_atom_str(&mut self, a: Atom) {
        let s = self.interner.get(a).clone();
        self.emit_str(&s);
    }
    fn emit_num(&mut self, n: f64) {
        if n.fract() == 0.0 && n.abs() < 2e9 && !(n == 0.0 && n.is_sign_negative()) {
            self.emit(Op::Int(n as i32));
        } else {
            let f = self.f();
            f.consts.push(Value::Number(n));
            let i = f.consts.len() as u32 - 1;
            self.emit(Op::Const(i));
        }
    }
    /// Is this static name a plain (non-index) property key?
    fn plain_key(&self, a: Atom) -> bool {
        parse_index(self.interner.get(a).as_slice()).is_none()
    }
    /// Pushes a static key as a value (number for index-like names).
    fn emit_key(&mut self, a: Atom) {
        match parse_index(self.interner.get(a).as_slice()) {
            Some(i) if i < 0x7fff_ffff => {
                self.emit(Op::Int(i as i32));
            }
            _ => self.emit_atom_str(a),
        }
    }

    // ---- scopes ----

    fn declare(&mut self, name: Atom, bind: Bind, pos: u32) -> CResult<u16> {
        let f = self.f();
        let n = f.scopes.len() - 1;
        let sc = &mut f.scopes[n];
        if let Some(i) = sc.find(name) {
            let (_, slot, b) = &mut sc.vars[i];
            let varish = |b: Bind| matches!(b, Bind::Var | Bind::FuncName);
            if varish(*b) && varish(bind) {
                if bind == Bind::Var {
                    *b = Bind::Var;
                }
                return Ok(*slot);
            }
            let msg = format!("Identifier '{}' has already been declared", self.interner.atom_string(name));
            return Err(SyntaxError { msg, pos });
        }
        // A variable no closure can capture lives in a register of the frame.
        let special = name == atoms::THIS || name == atoms::NEW || name == atoms::SUPER || name == atoms::ARGUMENTS;
        let free = sc.regs && !special && f.captured.as_ref().is_some_and(|c| !c.contains(&name));
        let slot = if free && f.reg_top < 0x7ff0 {
            let slot = crate::bytecode::REG_FLAG | f.reg_top;
            f.reg_top += 1;
            f.nregs = f.nregs.max(f.reg_top);
            sc.reg_count = f.reg_top - sc.reg_base;
            slot
        } else {
            if !sc.has_env || sc.env_slots >= 0x7ff0 {
                let msg = if sc.has_env { "Too many variables in one scope" } else { "internal error: a captured variable in a scope without an environment" };
                return Err(SyntaxError { msg: msg.into(), pos });
            }
            sc.env_slots += 1;
            sc.env_slots - 1
        };
        sc.push((name, slot, bind));
        Ok(slot)
    }

    fn push_scope(&mut self) {
        let at = self.emit(Op::PushEnv(0));
        self.f().scopes.push(Scope::new(false, Some(at)));
        self.f().ctl.push(Ctl::Scope);
    }
    /// A scope for `names` (all that will be declared in it, but for
    /// compiler temporaries): those no closure can capture are registers,
    /// and if that is all of them the scope has no environment.
    fn push_scope_for(&mut self, names: &[Atom]) {
        let f = self.f();
        let Some(captured) = f.captured.clone() else { return self.push_scope() };
        let needs_env = names.iter().any(|n| captured.contains(n) || *n == atoms::THIS || *n == atoms::NEW || *n == atoms::SUPER || *n == atoms::ARGUMENTS);
        let push_op = needs_env.then(|| self.emit(Op::PushEnv(0)));
        let reg_base = self.f().reg_top;
        let clear_op = self.emit(Op::ClearRegs { start: reg_base, count: 0 });
        let f = self.f();
        f.scopes.push(Scope { has_env: needs_env, regs: true, reg_base, clear_op: Some(clear_op), ..Scope::new(false, push_op) });
        if needs_env {
            f.ctl.push(Ctl::Scope);
        }
    }
    /// A register-only block scope for an immutable single-variable `for (let x = ...)`
    /// captured by value (`Op::ClosureCap`), allocating zero `Env`s.
    fn push_reg_scope(&mut self) {
        let reg_base = self.f().reg_top;
        let clear_op = self.emit(Op::ClearRegs { start: reg_base, count: 0 });
        let f = self.f();
        f.scopes.push(Scope { has_env: false, regs: true, reg_base, clear_op: Some(clear_op), ..Scope::new(false, None) });
    }
    /// Declares `name` directly in a frame register (used with `push_reg_scope`).
    fn declare_reg(&mut self, name: Atom, bind: Bind, pos: u32) -> CResult<u16> {
        let f = self.f();
        if f.reg_top >= 0x7ff0 {
            return Err(SyntaxError { msg: "Too many variables in one scope".into(), pos });
        }
        let reg = f.reg_top;
        let slot = crate::bytecode::REG_FLAG | reg;
        f.reg_top += 1;
        f.nregs = f.nregs.max(f.reg_top);
        let n = f.scopes.len() - 1;
        let sc = &mut f.scopes[n];
        sc.reg_count = f.reg_top - sc.reg_base;
        sc.push((name, slot, bind));
        Ok(reg)
    }
    fn pop_scope(&mut self) {
        let f = self.f();
        let mut has_env = true;
        if let Some(sc) = f.scopes.pop() {
            for &(a, slot, _) in &sc.vars {
                f.debug_locals.push((a, slot));
            }
            if let Some(at) = sc.push_op {
                f.ops[at] = Op::PushEnv(sc.env_slots as u32);
            }
            if let Some(at) = sc.clear_op {
                f.ops[at] = if sc.reg_count == 0 { Op::Nop } else { Op::ClearRegs { start: sc.reg_base, count: sc.reg_count } };
                f.reg_top = sc.reg_base;
            }
            has_env = sc.has_env;
        }
        if has_env {
            f.ctl.pop();
            self.emit(Op::PopEnv);
        }
    }

    fn resolve(&self, name: Atom) -> (Res, Vec<u16>) {
        let mut hops: u16 = 0;
        let mut withs = Vec::new();
        let child_cap = self.fns.last().and_then(|f| f.parent_cap);
        for (fn_depth, fs) in self.fns.iter().rev().enumerate() {
            for sc in fs.scopes.iter().rev() {
                if sc.is_with {
                    withs.push(hops);
                    hops += 1;
                    continue;
                }
                if let Some(i) = sc.find(name) {
                    let (_, slot, b) = sc.vars[i];
                    if fn_depth == 1 && withs.is_empty() && slot & crate::bytecode::REG_FLAG != 0 {
                        if child_cap == Some((name, slot & !crate::bytecode::REG_FLAG)) {
                            return (Res::Captured(name), withs);
                        }
                    }
                    return (Res::Local { hops, slot, bind: b }, withs);
                }
                if sc.has_env {
                    if sc.has_eval_vars {
                        withs.push(hops);
                    }
                    hops += 1;
                }
            }
            if let Some(&(_, i)) = fs.imports.iter().find(|(a, _)| *a == name) {
                return (Res::Import(i), withs);
            }
        }
        (Res::Global, withs)
    }

    /// The environments a direct eval here can see, as `resolve` walks
    /// them; `None` only at the top level of a non-strict script with no
    /// enclosing block or `with` scope, where eval code sees just what an
    /// indirect eval does.
    fn eval_scope(&self) -> Option<EvalScope> {
        if self.fns.len() == 1
            && self.fns[0].is_script
            && !self.fns[0].strict
            && self.fns[0].scopes.len() == 1
            && !self.fns[0].scopes[0].is_with
        {
            return None;
        }
        let mut levels = Vec::new();
        let mut var_env_level = None;
        let top_sloppy_eval = self.fns.last().is_some_and(|f| f.is_sloppy_eval);
        for (rev_i, fs) in self.fns.iter().rev().enumerate() {
            if rev_i == 1 && top_sloppy_eval {
                if let Some(vl) = self.fns.last().and_then(|f| f.direct_eval_var_env) {
                    var_env_level = Some(levels.len() as u16 + vl);
                }
            }
            for (sc_i, sc) in fs.scopes.iter().enumerate().rev() {
                if sc.is_with {
                    levels.push(EvalLevel::With);
                } else if sc.has_env {
                    if rev_i == 0 && !top_sloppy_eval && sc_i == fs.var_scope && !fs.is_script {
                        var_env_level = Some(levels.len() as u16);
                    }
                    let vars = sc.vars.iter().filter(|v| v.1 & crate::bytecode::REG_FLAG == 0).map(|v| (v.0, v.1, bind_code(v.2))).collect();
                    levels.push(EvalLevel::Env(vars, sc.has_eval_vars));
                }
            }
        }
        let nearest_non_arrow = self.fns.iter().rev().find(|f| f.kind != FuncKind::Arrow);
        let in_function = nearest_non_arrow.is_some_and(|f| !f.is_script);
        let allow_super_prop = nearest_non_arrow.is_some_and(|f| {
            !f.is_script && matches!(f.kind, FuncKind::Method | FuncKind::Getter | FuncKind::Setter | FuncKind::ClassCtor | FuncKind::DerivedCtor)
        });
        let allow_super_call = nearest_non_arrow.is_some_and(|f| !f.is_script && f.kind == FuncKind::DerivedCtor);
        let in_field_init = nearest_non_arrow.is_some_and(|f| f.is_field_init);
        let in_param_expr = self.fns.last().is_some_and(|f| f.in_param_expr);
        Some(EvalScope {
            levels,
            strict: self.fns.last().is_some_and(|f| f.strict),
            in_function,
            allow_super_prop,
            allow_super_call,
            in_field_init,
            in_param_expr,
            var_env_level,
        })
    }

    /// A callee as V8's CallPrinter shows it in "... is not a function":
    /// names and property chains as written, anything else
    /// "(intermediate value)".
    fn callee_text(&self, e: &Expr) -> String {
        // Anything else V8 describes by its value ("null is not a
        // function", "3 is not a function"), which the runtime does.
        if !matches!(e, Expr::Ident(..) | Expr::This | Expr::Member { .. } | Expr::PrivMember { .. } | Expr::Index { .. } | Expr::SuperMember(_) | Expr::Call { .. }) {
            return String::new();
        }
        let mut out = String::new();
        self.print_callee(e, &mut out, 0);
        out
    }
    fn print_callee(&self, e: &Expr, out: &mut String, depth: u32) {
        if depth > 16 {
            out.push_str("(intermediate value)");
            return;
        }
        match e {
            Expr::Ident(a, _) => out.push_str(&self.interner.atom_string(*a)),
            Expr::This => out.push_str("this"),
            Expr::Member { obj, prop, .. } => {
                self.print_callee(obj, out, depth + 1);
                out.push('.');
                out.push_str(&self.interner.atom_string(*prop));
            }
            Expr::PrivMember { obj, name, .. } => {
                self.print_callee(obj, out, depth + 1);
                out.push_str(".#");
                out.push_str(&self.interner.atom_string(*name));
            }
            Expr::Index { obj, index, .. } => {
                self.print_callee(obj, out, depth + 1);
                out.push('[');
                match &**index {
                    Expr::Num(n) => out.push_str(&crate::numconv::num_to_string(*n)),
                    Expr::Str(s) => {
                        out.push('"');
                        out.push_str(&s.to_rust_string());
                        out.push('"');
                    }
                    other => self.print_callee(other, out, depth + 1),
                }
                out.push(']');
            }
            Expr::SuperMember(p) => {
                out.push_str("super.");
                out.push_str(&self.interner.atom_string(*p));
            }
            Expr::Call { callee, .. } => {
                self.print_callee(callee, out, depth + 1);
                out.push_str("(...)");
            }
            _ => out.push_str("(intermediate value)"),
        }
    }

    fn load_res(&mut self, name: Atom, res: &Res) {
        match *res {
            Res::Local { hops, slot, bind } => {
                if matches!(bind, Bind::Var | Bind::FuncName) {
                    self.emit(Op::GetLocal { hops, slot });
                } else {
                    self.emit(Op::GetLocalChecked { hops, slot, name: name.0 });
                }
            }
            Res::Captured(n) => {
                self.f().used_parent_cap = true;
                self.emit(Op::GetCaptured(n.0));
            }
            Res::Import(index) => {
                self.emit(Op::GetImport { module: self.module, index });
            }
            Res::Global => {
                if name == atoms::UNDEFINED {
                    self.emit(Op::Undef);
                } else {
                    self.emit(Op::GetGlobal(name.0));
                }
            }
        }
    }

    fn store_res(&mut self, name: Atom, res: &Res) {
        match *res {
            Res::Local { hops, slot, bind } => match bind {
                Bind::Var => {
                    self.emit(Op::SetLocal { hops, slot });
                }
                Bind::Let | Bind::SimpleCatch => {
                    self.emit(Op::SetLocalChecked { hops, slot, name: name.0 });
                }
                Bind::Const => {
                    // Still a TDZ error first if uninitialised.
                    self.emit(Op::GetLocalChecked { hops, slot, name: name.0 });
                    self.emit(Op::ThrowConst(name.0));
                }
                Bind::FuncName => {
                    if self.f().strict {
                        self.emit(Op::ThrowConst(name.0));
                    } else {
                        self.emit(Op::Pop);
                    }
                }
            },
            // Imports and by-value captures are read-only views.
            Res::Import(_) | Res::Captured(_) => {
                self.emit(Op::ThrowConst(name.0));
            }
            Res::Global => {
                self.emit(Op::SetGlobal(name.0));
            }
        }
    }

    /// [-> base] resolve `name` across enclosing `with`/`eval_vars` scopes,
    /// pushing `Object(o)` / `Number(hops)` on hit or `Undefined` sentinel on miss.
    fn emit_with_resolve(&mut self, name: Atom, withs: &[u16]) {
        let mut patches = Vec::with_capacity(withs.len());
        for &h in withs {
            patches.push(self.emit(Op::WithResolve { hops: h, name: name.0, target: 0 }));
        }
        self.emit(Op::Undef);
        for p in patches {
            self.patch(p);
        }
    }

    /// [base -> base, val] read `name` from a resolved `with` reference or outer `res`.
    fn emit_with_get_ref(&mut self, name: Atom, res: &Res) {
        let got = self.emit(Op::WithGetRef { name: name.0, target: 0 });
        self.load_res(name, res);
        self.patch(got);
    }

    /// [base, val -> val] write `val` to a resolved `with` reference or outer `res`.
    fn emit_with_put_ref(&mut self, name: Atom, res: &Res) {
        let done = self.emit(Op::WithPutRef { name: name.0, target: 0 });
        self.emit(Op::Dup);
        self.store_res(name, res);
        self.patch(done);
    }

    fn load_var(&mut self, name: Atom) {
        let (res, withs) = self.resolve(name);
        let mut patches = Vec::new();
        for h in withs {
            patches.push(self.emit(Op::WithGet { hops: h, name: name.0, target: 0 }));
        }
        self.load_res(name, &res);
        for p in patches {
            self.patch(p);
        }
    }

    /// [v ->] assignment to a variable.
    fn store_var(&mut self, name: Atom) {
        let (res, withs) = self.resolve(name);
        let mut patches = Vec::new();
        for h in withs {
            patches.push(self.emit(Op::WithSet { hops: h, name: name.0, target: 0 }));
        }
        self.store_res(name, &res);
        for p in patches {
            self.patch(p);
        }
    }

    /// [v ->] initialisation of a declared binding.
    fn init_var(&mut self, name: Atom, kind: VarKind) {
        if kind == VarKind::Var {
            self.store_var(name);
            return;
        }
        match self.resolve(name).0 {
            Res::Local { hops, slot, .. } => {
                self.emit(Op::SetLocal { hops, slot });
            }
            Res::Import(_) | Res::Captured(_) => {
                self.emit(Op::ThrowConst(name.0));
            }
            Res::Global => {
                self.emit(Op::InitGlobalLex(name.0));
            }
        }
    }

    fn priv_atom(&mut self, name: Atom) -> Atom {
        let s = format!("#{}", self.interner.atom_string(name));
        self.interner.intern_str(&s)
    }
    fn load_private(&mut self, name: Atom) -> CResult<()> {
        let a = self.priv_atom(name);
        match self.resolve(a).0 {
            Res::Local { hops, slot, .. } => {
                self.emit(Op::GetLocal { hops, slot });
                Ok(())
            }
            Res::Import(_) | Res::Global | Res::Captured(_) => {
                let msg = format!("Private field '{}' must be declared in an enclosing class", self.interner.atom_string(a));
                self.err(&msg, 0)
            }
        }
    }

    fn load_this(&mut self) {
        let own_slot = self.fns.last().and_then(|f| f.scopes.first()).and_then(|s| s.find(atoms::THIS).map(|i| s.vars[i].1));
        let is_arrow = self.f().kind == FuncKind::Arrow;
        if own_slot.is_some() || is_arrow {
            if let (Res::Local { hops, slot, .. }, _) = self.resolve(atoms::THIS) {
                self.emit(Op::GetLocalChecked { hops, slot, name: atoms::THIS.0 });
                return;
            }
        }
        self.emit(Op::LoadThis);
    }
    fn load_new_target(&mut self) {
        if self.f().kind == FuncKind::Arrow {
            if let (Res::Local { hops, slot, .. }, _) = self.resolve(atoms::NEW) {
                self.emit(Op::GetLocal { hops, slot });
            } else {
                self.emit(Op::Undef);
            }
        } else {
            self.emit(Op::LoadNewTarget);
        }
    }
    /// The function whose home object `super` refers to.
    fn load_home_fn(&mut self, pos: u32) -> CResult<()> {
        if self.f().kind == FuncKind::Arrow {
            if let (Res::Local { hops, slot, .. }, _) = self.resolve(atoms::SUPER) {
                self.emit(Op::GetLocal { hops, slot });
                return Ok(());
            }
            return self.err("'super' keyword unexpected here", pos);
        }
        if self.f().is_script {
            return self.err("'super' keyword unexpected here", pos);
        }
        self.emit(Op::LoadCallee);
        Ok(())
    }

    // ---- control ----

    fn jump_to(&mut self, target: Target) -> CResult<()> {
        let is_return = target == Target::Return;
        let stop = match target {
            Target::Break(i) | Target::Continue(i) => i,
            Target::Return => usize::MAX,
        };
        let mut i = self.f().ctl.len();
        while i > 0 {
            i -= 1;
            if i == stop {
                break;
            }
            enum Act {
                None,
                PopEnv,
                PopHandler,
                Iter(bool),
                Temp(u32),
                Finally,
            }
            let act = match &self.f().ctl[i] {
                Ctl::Scope => Act::PopEnv,
                Ctl::Handler => Act::PopHandler,
                Ctl::Iter { is_async } => Act::Iter(*is_async),
                Ctl::Temp(n) => Act::Temp(*n),
                Ctl::Finally { .. } => Act::Finally,
                _ => Act::None,
            };
            match act {
                Act::None => {}
                Act::PopEnv => {
                    self.emit(Op::PopEnv);
                }
                Act::PopHandler => {
                    self.emit(Op::PopHandler);
                }
                Act::Temp(n) => {
                    for _ in 0..n {
                        self.emit(Op::Pop);
                    }
                }
                Act::Iter(is_async) => {
                    self.emit(Op::PopHandler);
                    if is_async {
                        self.emit(Op::AsyncIterClose);
                        self.emit(Op::Await);
                        self.emit(Op::Pop);
                    } else {
                        self.emit(Op::IterClose);
                    }
                }
                Act::Finally => {
                    self.emit(Op::PopHandler);
                    let mut k = 0;
                    if let Ctl::Finally { pending, .. } = &mut self.f().ctl[i] {
                        match pending.iter().find(|p| p.1 == target) {
                            Some(p) => k = p.0,
                            None => {
                                k = if is_return { 2 } else { 3 + pending.len() as u32 };
                                pending.push((k, target));
                            }
                        }
                    }
                    self.emit(Op::Undef);
                    self.emit(Op::Int(k as i32));
                    let j = self.emit(Op::Jump(0));
                    if let Ctl::Finally { entry_jumps, .. } = &mut self.f().ctl[i] {
                        entry_jumps.push(j);
                    }
                    return Ok(());
                }
            }
        }
        match target {
            Target::Return => {
                // A derived constructor's result is checked once every finally block
                // and handler has been unwound (and all inner block envs popped, so `this` is at hops = 0).
                let mut done = false;
                if self.f().kind == FuncKind::DerivedCtor {
                    if let (Res::Local { slot, .. }, _) = self.resolve(atoms::THIS) {
                        self.emit(Op::GetRet);
                        self.emit(Op::CheckCtorRet { hops: 0, slot });
                        self.emit(Op::Return);
                        done = true;
                    }
                }
                if !done {
                    self.emit(Op::ReturnRet);
                }
            }
            Target::Break(i) => {
                let j = self.emit(Op::Jump(0));
                match &mut self.f().ctl[i] {
                    Ctl::Loop { breaks, .. } | Ctl::Label { breaks, .. } => breaks.push(j),
                    _ => {}
                }
            }
            Target::Continue(i) => {
                let j = self.emit(Op::Jump(0));
                if let Ctl::Loop { continues, .. } = &mut self.f().ctl[i] {
                    continues.push(j)
                }
            }
        }
        Ok(())
    }

    /// [v ->] return from the function, running finally blocks and closing iterators.
    fn emit_return(&mut self) -> CResult<()> {
        let is_derived = self.f().kind == FuncKind::DerivedCtor;
        let simple = !self.f().ctl.iter().any(|c| matches!(c, Ctl::Finally { .. } | Ctl::Iter { .. }) || (is_derived && matches!(c, Ctl::Handler)));
        if simple {
            if self.f().kind == FuncKind::DerivedCtor {
                if let (Res::Local { hops, slot, .. }, _) = self.resolve(atoms::THIS) {
                    self.emit(Op::CheckCtorRet { hops, slot });
                }
            }
            self.emit(Op::Return);
            return Ok(());
        }
        self.emit(Op::SetRet);
        self.jump_to(Target::Return)
    }

    fn push_loop(&mut self, is_switch: bool) -> usize {
        let labels = std::mem::take(&mut self.f().labels);
        self.f().ctl.push(Ctl::Loop { labels, breaks: Vec::new(), continues: Vec::new(), is_switch });
        self.f().ctl.len() - 1
    }
    /// Pops the loop entry; patches breaks to here and continues to `cont`.
    fn pop_loop(&mut self, cont: u32) {
        if let Some(Ctl::Loop { breaks, continues, .. }) = self.f().ctl.pop() {
            for b in breaks {
                self.patch(b);
            }
            for c in continues {
                self.patch_to(c, cont);
            }
        }
    }

    // ---- statements ----

    fn hoist_functions(&mut self, stmts: &[Stmt]) -> CResult<()> {
        for s in stmts {
            if let Some(f) = as_func_decl(s) {
                let name = match f.name {
                    Some(n) => n,
                    None => continue,
                };
                let idx = self.function(f, None)?;
                self.emit(Op::Closure(idx));
                match self.resolve(name).0 {
                    Res::Local { hops, slot, .. } => {
                        self.emit(Op::SetLocal { hops, slot });
                    }
                    Res::Import(_) | Res::Global | Res::Captured(_) => {
                        self.emit(Op::DefGlobalFunc(name.0));
                    }
                }
            }
        }
        Ok(())
    }

    fn stmts(&mut self, stmts: &[Stmt]) -> CResult<()> {
        for s in stmts {
            self.stmt(s)?;
        }
        Ok(())
    }

    /// A statement list with its own lexical scope (if it declares anything).
    /// Early errors for a block's declarations (§14.2.1): duplicate lexical
    /// names, and lexical names clashing with `var`s declared inside the block.
    fn check_block_decls(&mut self, stmts: &[Stmt], lex: &[(Atom, Bind)]) -> CResult<()> {
        let strict = self.f().strict;
        for (i, (n, b)) in lex.iter().enumerate() {
            for (m, c) in &lex[..i] {
                // Duplicate plain function declarations are tolerated in sloppy code (B.3.3.4).
                if m == n && (strict || *b != Bind::Var || *c != Bind::Var) {
                    let msg = format!("Identifier '{}' has already been declared", self.interner.atom_string(*n));
                    return self.err(&msg, 0);
                }
            }
        }
        let mut vars = Vec::new();
        collect_vars(stmts, &mut vars, false, false);
        for v in vars {
            if lex.iter().any(|(n, _)| *n == v) {
                let msg = format!("Identifier '{}' has already been declared", self.interner.atom_string(v));
                return self.err(&msg, 0);
            }
        }
        Ok(())
    }

    fn block(&mut self, stmts: &[Stmt]) -> CResult<()> {
        let lex = lexical_decls(stmts, false);
        if lex.is_empty() {
            return self.stmts(stmts);
        }
        self.check_block_decls(stmts, &lex)?;
        let names: Vec<Atom> = lex.iter().map(|(n, _)| *n).collect();
        self.push_scope_for(&names);
        for (n, b) in &lex {
            self.declare(*n, *b, 0)?;
        }
        self.hoist_functions(stmts)?;
        self.stmts_disposing(stmts)?;
        self.pop_scope();
        Ok(())
    }

    /// Statement in a nested position (`if` branch, loop body).
    fn sub_stmt(&mut self, s: &Stmt) -> CResult<()> {
        if let Stmt::Func(f) = s {
            let tmp = vec![Stmt::Func(f.clone())];
            return self.block(&tmp);
        }
        self.stmt(s)
    }

    fn stmt(&mut self, s: &Stmt) -> CResult<()> {
        self.depth += 1;
        if self.depth > max_depth() {
            self.depth -= 1;
            return self.err("Too much nesting", 0);
        }
        let r = self.stmt_inner(s);
        self.depth -= 1;
        r
    }

    fn var_decls(&mut self, kind: VarKind, decls: &[(Pattern, Option<Expr>)]) -> CResult<()> {
        for (pat, init) in decls {
            match init {
                Some(e) => {
                    self.infer_names(pat, e);
                    if kind == VarKind::Var {
                        if let Pattern::Ident(n, _) = pat {
                            let (res, withs) = self.resolve(*n);
                            if !withs.is_empty() {
                                self.emit_with_resolve(*n, &withs);
                                self.expr_named(e, *n)?;
                                self.emit_with_put_ref(*n, &res);
                                self.emit(Op::Pop);
                                continue;
                            }
                        }
                    }
                    match pat {
                        Pattern::Ident(n, _) => self.expr_named(e, *n)?,
                        _ => self.expr(e)?,
                    }
                    self.bind(pat, Mode::Init(kind))?;
                }
                None => {
                    if kind != VarKind::Var {
                        self.emit(Op::Undef);
                        self.bind(pat, Mode::Init(kind))?;
                    }
                }
            }
        }
        Ok(())
    }

    fn clear_ret(&mut self) {
        if self.f().completion {
            self.emit(Op::Undef);
            self.emit(Op::SetRet);
        }
    }

    fn stmt_inner(&mut self, s: &Stmt) -> CResult<()> {
        if !matches!(s, Stmt::Labeled(..) | Stmt::For { .. } | Stmt::ForIn { .. } | Stmt::ForOf { .. } | Stmt::While(..) | Stmt::DoWhile(..)) {
            self.f().labels.clear();
        }
        match s {
            Stmt::Empty => {}
            Stmt::Debugger(pos) => {
                self.mark(*pos);
                self.emit(Op::Debugger);
            }
            Stmt::Expr(e, pos) => {
                self.mark(*pos);
                self.expr(e)?;
                if self.f().completion {
                    self.emit(Op::SetRet);
                } else {
                    self.emit(Op::Pop);
                }
            }
            Stmt::VarDecl(kind, decls, pos) => {
                self.mark(*pos);
                self.var_decls(*kind, decls)?;
            }
            Stmt::Using(is_await, decls, pos) => {
                self.mark(*pos);
                for (pat, init) in decls {
                    if let (Pattern::Ident(n, _), Some(e)) = (pat, init) {
                        self.expr_named(e, *n)?;
                        self.init_var(*n, VarKind::Const);
                        self.load_var(*n);
                        self.load_var(atoms::DISPOSE_SLOT);
                        self.emit(Op::AddDisposable(*is_await));
                    }
                }
            }
            Stmt::Func(f) => {
                // Hoisted at scope entry. Annex B.3.3: in sloppy code a block-level
                // function is also assigned to the enclosing var binding here.
                if self.f().annex_b.contains(&Rc::as_ptr(f)) {
                    if let Some(name) = f.name {
                        self.annex_b_copy(name);
                    }
                }
            }
            Stmt::Class(c) => {
                self.class(c, None)?;
                if let Some(n) = c.name {
                    self.init_var(n, VarKind::Let);
                } else {
                    self.emit(Op::Pop);
                }
            }
            Stmt::Return(arg, pos) => {
                self.mark(*pos);
                match arg {
                    Some(e) => self.expr(e)?,
                    None => {
                        self.emit(Op::Undef);
                    }
                }
                if self.f().is_async && self.f().is_gen && arg.is_some() {
                    self.emit(Op::Await);
                }
                self.emit_return()?;
            }
            Stmt::If(test, a, b) => {
                self.clear_ret();
                self.expr(test)?;
                let j = self.emit(Op::JumpIfFalse(0));
                self.sub_stmt(a)?;
                match b {
                    Some(b) => {
                        let j2 = self.emit(Op::Jump(0));
                        self.patch(j);
                        self.sub_stmt(b)?;
                        self.patch(j2);
                    }
                    None => self.patch(j),
                }
            }
            Stmt::Block(b) => self.block(b)?,
            Stmt::While(test, body) => {
                self.clear_ret();
                let l = self.push_loop(false);
                let _ = l;
                let top = self.here();
                self.expr(test)?;
                let j = self.emit(Op::JumpIfFalse(0));
                self.sub_stmt(body)?;
                let cont = self.here();
                self.emit(Op::Loop(top));
                self.patch(j);
                self.pop_loop(cont);
            }
            Stmt::DoWhile(body, test) => {
                self.clear_ret();
                self.push_loop(false);
                let top = self.here();
                self.sub_stmt(body)?;
                let cont = self.here();
                self.expr(test)?;
                let j = self.emit(Op::JumpIfFalse(0));
                self.emit(Op::Loop(top));
                self.patch(j);
                self.pop_loop(cont);
            }
            Stmt::For { init, test, update, body } => {
                let labels = std::mem::take(&mut self.f().labels);
                let mut scoped = false;
                let mut per_iter = false;
                let mut set_by_val_cap = false;
                match init {
                    Some(ForInit::Decl(kind, decls)) => {
                        if *kind != VarKind::Var {
                            scoped = true;
                            let mut names = Vec::new();
                            for (p, _) in decls {
                                pattern_names(p, &mut names);
                            }
                            self.check_for_head_var_clash(&names, body)?;
                            let use_by_val = *kind == VarKind::Let
                                && decls.len() == 1
                                && names.len() == 1
                                && self.f().has_closures
                                && self.f().by_val_cap.is_none()
                                && self.f().reg_top < 0x7ff0
                                && self.f().captured.as_ref().is_some_and(|c| c.contains(&names[0]))
                                && !matches!(names[0], atoms::THIS | atoms::NEW | atoms::SUPER | atoms::ARGUMENTS)
                                && can_capture_by_val(names[0], decls[0].1.as_ref(), test.as_ref(), update.as_ref(), body);
                            if use_by_val {
                                self.push_reg_scope();
                                let reg = self.declare_reg(names[0], Bind::Let, 0)?;
                                self.f().by_val_cap = Some((names[0], reg));
                                set_by_val_cap = true;
                            } else {
                                self.push_scope_for(&names);
                                // Each iteration gets its own copy of the bindings,
                                // if they are in an environment a closure can hold.
                                per_iter = *kind == VarKind::Let && self.f().has_closures && self.f().scopes.last().is_some_and(|s| s.has_env);
                                for n in names {
                                    self.declare(n, if *kind == VarKind::Const { Bind::Const } else { Bind::Let }, 0)?;
                                }
                            }
                        }
                        self.var_decls(*kind, decls)?;
                    }
                    Some(ForInit::Expr(e)) => {
                        self.expr(e)?;
                        self.emit(Op::Pop);
                    }
                    None => {}
                }
                self.f().labels = labels;
                self.clear_ret();
                self.push_loop(false);
                if per_iter {
                    self.emit(Op::CopyEnv);
                }
                let top = self.here();
                let j = match test {
                    Some(t) => {
                        self.expr(t)?;
                        Some(self.emit(Op::JumpIfFalse(0)))
                    }
                    None => None,
                };
                self.sub_stmt(body)?;
                let cont = self.here();
                if per_iter {
                    self.emit(Op::CopyEnv);
                }
                if let Some(u) = update {
                    self.expr(u)?;
                    self.emit(Op::Pop);
                }
                self.emit(Op::Loop(top));
                if let Some(j) = j {
                    self.patch(j);
                }
                self.pop_loop(cont);
                if set_by_val_cap {
                    self.f().by_val_cap = None;
                }
                if scoped {
                    self.pop_scope();
                }
            }
            Stmt::ForIn { left, init, right, body } => {
                let labels = std::mem::take(&mut self.f().labels);
                if let (ForLeft::Decl(VarKind::Var, Pattern::Ident(name, pos)), Some(init)) = (left, init) {
                    self.mark(*pos);
                    self.expr_named(init, *name)?;
                    self.store_var(*name);
                }
                self.eval_for_in_of_rhs(left, right, body)?;
                self.emit(Op::ForInStart);
                self.f().ctl.push(Ctl::Temp(1));
                self.f().labels = labels;
                self.clear_ret();
                self.push_loop(false);
                let top = self.here();
                let done = self.emit(Op::ForInNext(0));
                self.for_body(left, body)?;
                let cont = self.here();
                self.emit(Op::Loop(top));
                self.patch(done);
                self.pop_loop(cont);
                self.f().ctl.pop();
                self.emit(Op::Pop);
            }
            Stmt::ForOf { left, right, body, is_await } => {
                let labels = std::mem::take(&mut self.f().labels);
                self.eval_for_in_of_rhs(left, right, body)?;
                self.emit(if *is_await { Op::GetAsyncIter } else { Op::GetIter });
                self.emit(Op::PushIterClose);
                self.f().ctl.push(Ctl::Iter { is_async: *is_await });
                self.f().labels = labels;
                self.clear_ret();
                self.push_loop(false);
                let top = self.here();
                let done = if *is_await {
                    self.emit(Op::AsyncIterNext);
                    self.emit(Op::Await);
                    self.emit(Op::AsyncIterValue(0))
                } else {
                    self.emit(Op::IterNext(0))
                };
                self.for_body(left, body)?;
                let cont = self.here();
                self.emit(Op::Loop(top));
                // Breaks land here: close the iterator.
                let brk = self.here();
                if let Some(Ctl::Loop { breaks, continues, .. }) = self.f().ctl.pop() {
                    for c in continues {
                        self.patch_to(c, cont);
                    }
                    let had_breaks = !breaks.is_empty();
                    for b in breaks {
                        self.patch_to(b, brk);
                    }
                    self.f().ctl.pop();
                    let mut end_jump = None;
                    if had_breaks {
                        self.emit(Op::PopHandler);
                        if *is_await {
                            self.emit(Op::AsyncIterClose);
                            self.emit(Op::Await);
                            self.emit(Op::Pop);
                        } else {
                            self.emit(Op::IterClose);
                        }
                        end_jump = Some(self.emit(Op::Jump(0)));
                    }
                    self.patch(done);
                    self.emit(Op::PopHandler);
                    self.emit(Op::Pop);
                    if let Some(j) = end_jump {
                        self.patch(j);
                    }
                }
            }
            Stmt::Break(label, pos) => {
                let mut found = None;
                let ctl = &self.f().ctl;
                for i in (0..ctl.len()).rev() {
                    match (&ctl[i], label) {
                        (Ctl::Loop { .. }, None) => {
                            found = Some(i);
                            break;
                        }
                        (Ctl::Loop { labels, .. }, Some(l)) if labels.contains(l) => {
                            found = Some(i);
                            break;
                        }
                        (Ctl::Label { label: l2, .. }, Some(l)) if l2 == l => {
                            found = Some(i);
                            break;
                        }
                        _ => {}
                    }
                }
                match found {
                    Some(i) => self.jump_to(Target::Break(i))?,
                    None => return self.err(if label.is_some() { "Undefined label" } else { "Illegal break statement" }, *pos),
                }
            }
            Stmt::Continue(label, pos) => {
                let mut found = None;
                let ctl = &self.f().ctl;
                for i in (0..ctl.len()).rev() {
                    if let Ctl::Loop { labels, is_switch: false, .. } = &ctl[i] {
                        match label {
                            None => {
                                found = Some(i);
                                break;
                            }
                            Some(l) if labels.contains(l) => {
                                found = Some(i);
                                break;
                            }
                            _ => {}
                        }
                    }
                }
                match found {
                    Some(i) => self.jump_to(Target::Continue(i))?,
                    None => return self.err(if label.is_some() { "Undefined label" } else { "Illegal continue statement: no surrounding iteration statement" }, *pos),
                }
            }
            Stmt::Throw(e, pos) => {
                self.expr(e)?;
                self.mark(*pos);
                self.emit(Op::Throw);
            }
            Stmt::Try { block, param, handler, finalizer } => self.try_stmt(block, param, handler, finalizer)?,
            Stmt::Switch(disc, cases) => {
                self.clear_ret();
                self.expr(disc)?;
                let mut all: Vec<(Atom, Bind)> = Vec::new();
                for c in cases {
                    all.extend(lexical_decls(&c.body, false));
                }
                if cases.iter().any(|c| c.body.iter().any(|s| matches!(s, Stmt::Using(..)))) {
                    return self.err("using declarations directly in a switch case are not supported; wrap them in a block", 0);
                }
                let scoped = !all.is_empty();
                if scoped {
                    for c in cases {
                        // Vars anywhere in the case block clash with its lexical names.
                        let mut vars = Vec::new();
                        collect_vars(&c.body, &mut vars, false, false);
                        if vars.iter().any(|v| all.iter().any(|(n, _)| n == v)) {
                            return self.err("Identifier has already been declared", 0);
                        }
                    }
                    let strict = self.f().strict;
                    for (i, (n, b)) in all.iter().enumerate() {
                        if all[..i].iter().any(|(m, c)| m == n && (strict || *b != Bind::Var || *c != Bind::Var)) {
                            return self.err("Identifier has already been declared", 0);
                        }
                    }
                    self.push_scope();
                    for (n, b) in &all {
                        self.declare(*n, *b, 0)?;
                    }
                    for c in cases {
                        self.hoist_functions(&c.body)?;
                    }
                }
                self.f().ctl.push(Ctl::Temp(1));
                let mut jumps = Vec::new();
                for c in cases {
                    if let Some(t) = &c.test {
                        self.expr(t)?;
                        jumps.push(Some(self.emit(Op::Case(0))));
                    } else {
                        jumps.push(None);
                    }
                }
                self.f().ctl.pop();
                self.emit(Op::Pop);
                let default_jump = self.emit(Op::Jump(0));
                self.push_loop(true);
                let mut default_target = None;
                for (c, j) in cases.iter().zip(jumps) {
                    match j {
                        Some(j) => self.patch(j),
                        None => default_target = Some(self.here()),
                    }
                    self.stmts(&c.body)?;
                }
                match default_target {
                    Some(t) => self.patch_to(default_jump, t),
                    None => self.patch(default_jump),
                }
                self.pop_loop(0);
                if scoped {
                    self.pop_scope();
                }
            }
            Stmt::Labeled(label, body) => {
                let is_loop = {
                    let mut b: &Stmt = body;
                    while let Stmt::Labeled(_, inner) = b {
                        b = inner;
                    }
                    matches!(b, Stmt::For { .. } | Stmt::ForIn { .. } | Stmt::ForOf { .. } | Stmt::While(..) | Stmt::DoWhile(..))
                };
                if self.f().labels.contains(label) || self.f().ctl.iter().any(|c| matches!(c, Ctl::Label{label: l, ..} if l == label) || matches!(c, Ctl::Loop{labels, ..} if labels.contains(label))) {
                    return self.err("Label has already been declared", 0);
                }
                if is_loop {
                    self.f().labels.push(*label);
                    self.stmt(body)?;
                } else {
                    self.f().labels.clear();
                    self.f().ctl.push(Ctl::Label { label: *label, breaks: Vec::new() });
                    self.sub_stmt(body)?;
                    if let Some(Ctl::Label { breaks, .. }) = self.f().ctl.pop() {
                        for b in breaks {
                            self.patch(b);
                        }
                    }
                }
            }
            Stmt::With(obj, body) => {
                self.expr(obj)?;
                self.emit(Op::PushWith);
                self.clear_ret();
                self.f().scopes.push(Scope::new(true, None));
                self.f().ctl.push(Ctl::Scope);
                self.sub_stmt(body)?;
                self.f().scopes.pop();
                self.f().ctl.pop();
                self.emit(Op::PopEnv);
            }
            Stmt::ExportDefault(e, pos) => {
                self.mark(*pos);
                self.expr_named(e, atoms::DEFAULT)?;
                self.init_var(atoms::STAR_DEFAULT, VarKind::Let);
            }
            // Hoisted when the module is linked.
            Stmt::ExportDefaultFunc(_) => {}
        }
        Ok(())
    }

    fn annex_b_copy(&mut self, name: Atom) {
        // Source: the innermost (block) binding.
        let (src, _) = self.resolve(name);
        let (sh, ss) = match src {
            Res::Local { hops, slot, .. } => (hops, slot),
            Res::Import(_) | Res::Global | Res::Captured(_) => return,
        };
        // Destination: the var binding of the function (or the global one).
        let f = match self.fns.last() {
            Some(f) => f,
            None => return,
        };
        let hops = f.scopes.iter().skip(1).filter(|s| s.has_env).count() as u16;
        let found = f.scopes[0].find(name).map(|i| f.scopes[0].vars[i].1);
        let is_script = f.is_script;
        let is_global_eval = f.eval_code && f.direct_eval_var_env.is_none();
        let eval_hops = f.scopes.iter().filter(|s| s.has_env).count() as u16;
        let direct_eval_var_env = f.direct_eval_var_env;
        let caller_target = if found.is_none() {
            direct_eval_var_env.and_then(|vl| {
                let caller = self.fns.first()?;
                let sc_idx = caller.scopes.len().checked_sub(1 + vl as usize)?;
                let slot = caller.scopes[sc_idx].find(name).map(|i| caller.scopes[sc_idx].vars[i].1)?;
                Some((eval_hops + vl, slot))
            })
        } else {
            None
        };
        self.emit(Op::GetLocal { hops: sh, slot: ss });
        match found {
            Some(slot) => {
                self.emit(Op::SetLocal { hops, slot });
            }
            None => {
                if let Some((chops, cslot)) = caller_target {
                    self.emit(Op::SetLocal { hops: chops, slot: cslot });
                } else if let Some(vl) = direct_eval_var_env {
                    self.emit(Op::InitEvalVar { hops: eval_hops + vl, name: name.0 });
                } else if is_script || is_global_eval {
                    self.emit(Op::AnnexBGlobal(name.0));
                } else {
                    self.emit(Op::Pop);
                }
            }
        }
    }

    /// Early error (§14.7.4.1 / §14.7.5.1): a `var` declared in the loop body
    /// may not collide with a lexical (`let`/`const`/`using`) binding in the loop head.
    fn check_for_head_var_clash(&mut self, head_names: &[Atom], body: &Stmt) -> CResult<()> {
        if head_names.is_empty() {
            return Ok(());
        }
        let mut body_vars = Vec::new();
        collect_vars(std::slice::from_ref(body), &mut body_vars, false, false);
        for v in body_vars {
            if head_names.contains(&v) {
                let msg = format!("Identifier '{}' has already been declared", self.interner.atom_string(v));
                return self.err(&msg, 0);
            }
        }
        Ok(())
    }

    /// Evaluates the RHS of `for-in` / `for-of` with lexical head bindings in TDZ
    /// (§14.7.5.6 `ForIn/OfHeadEvaluation`), and validates head-vs-body `var` clashes.
    fn eval_for_in_of_rhs(&mut self, left: &ForLeft, right: &Expr, body: &Stmt) -> CResult<()> {
        let mut tdz_names = Vec::new();
        if let ForLeft::Decl(kind, pat) = left {
            if *kind != VarKind::Var {
                if matches!(pat, Pattern::Ident(a, _) if *a == atoms::USING_TMP) {
                    if let Stmt::Block(stmts) = body {
                        if let Some(Stmt::Using(_, decls, _)) = stmts.first() {
                            for (p, _) in decls {
                                pattern_names(p, &mut tdz_names);
                            }
                        }
                    }
                } else {
                    pattern_names(pat, &mut tdz_names);
                }
            }
        }
        if tdz_names.is_empty() {
            return self.expr(right);
        }
        self.check_for_head_var_clash(&tdz_names, body)?;
        self.push_scope_for(&tdz_names);
        for &n in &tdz_names {
            self.declare(n, Bind::Let, 0)?;
        }
        self.expr(right)?;
        self.pop_scope();
        Ok(())
    }

    /// Body of for-in/of: [.. v] on entry; binds v, runs the body.
    fn for_body(&mut self, left: &ForLeft, body: &Stmt) -> CResult<()> {
        match left {
            ForLeft::Decl(kind, pat) if *kind != VarKind::Var => {
                let mut names = Vec::new();
                pattern_names(pat, &mut names);
                self.push_scope_for(&names);
                for n in names {
                    self.declare(n, if *kind == VarKind::Const { Bind::Const } else { Bind::Let }, 0)?;
                }
                self.bind(pat, Mode::Init(*kind))?;
                self.sub_stmt(body)?;
                self.pop_scope();
            }
            ForLeft::Decl(kind, pat) => {
                self.bind(pat, Mode::Init(*kind))?;
                self.sub_stmt(body)?;
            }
            ForLeft::Pat(pat) => {
                self.bind(pat, Mode::Assign)?;
                self.sub_stmt(body)?;
            }
        }
        Ok(())
    }

    /// A statement list whose scope (already entered, with `%dispose`
    /// declared) holds `using` declarations: runs it inside a hidden
    /// try/catch/finally that disposes the resources on every exit
    /// (DisposeResources, §9.4.5 of the proposal). Plain lists compile as usual.
    fn stmts_disposing(&mut self, stmts: &[Stmt]) -> CResult<()> {
        if !stmts.iter().any(|s| matches!(s, Stmt::Using(..))) {
            return self.stmts(stmts);
        }
        let is_async = stmts.iter().any(|s| matches!(s, Stmt::Using(true, ..)));
        self.emit(Op::NewDisposeCapability);
        self.init_var(atoms::DISPOSE_SLOT, VarKind::Let);
        let fin_at = self.emit(Op::PushFinally(0));
        self.f().ctl.push(Ctl::Finally { entry_jumps: Vec::new(), pending: Vec::new() });
        let c = self.emit(Op::PushCatch(0));
        self.f().ctl.push(Ctl::Handler);
        self.stmts(stmts)?;
        self.f().ctl.pop();
        self.emit(Op::PopHandler);
        let over = self.emit(Op::Jump(0));
        self.patch(c);
        // [exception]: remembered, rethrown after disposal.
        self.load_var(atoms::DISPOSE_SLOT);
        self.emit(Op::DisposeSetError);
        self.patch(over);
        let (entry_jumps, pending) = match self.f().ctl.pop() {
            Some(Ctl::Finally { entry_jumps, pending }) => (entry_jumps, pending),
            _ => (Vec::new(), Vec::new()),
        };
        self.emit(Op::PopHandler);
        self.emit(Op::Undef);
        self.emit(Op::Int(0));
        self.patch(fin_at);
        for j in entry_jumps {
            self.patch(j);
        }
        self.f().ctl.push(Ctl::Temp(2));
        if is_async {
            // loop: try { [v more] = step(); if (!more) break; await v } catch (e) { record(e) }
            let top = self.here();
            let catch_at = self.emit(Op::PushCatch(0));
            self.load_var(atoms::DISPOSE_SLOT);
            self.emit(Op::DisposeStep);
            let done = self.emit(Op::JumpIfFalse(0));
            self.emit(Op::Await);
            self.emit(Op::Pop);
            self.emit(Op::PopHandler);
            self.emit(Op::Loop(top));
            self.patch(catch_at);
            self.load_var(atoms::DISPOSE_SLOT);
            self.emit(Op::DisposeSetError);
            self.emit(Op::Loop(top));
            self.patch(done);
            self.emit(Op::Pop);
            self.emit(Op::PopHandler);
            self.load_var(atoms::DISPOSE_SLOT);
            self.emit(Op::DisposeFinish);
        } else {
            self.load_var(atoms::DISPOSE_SLOT);
            self.emit(Op::DisposeAll);
        }
        self.f().ctl.pop();
        for (k, target) in pending {
            let j = self.emit(Op::IfKind { k, target: 0 });
            self.jump_to(target)?;
            self.patch(j);
        }
        self.emit(Op::EndFinally);
        Ok(())
    }

    fn try_stmt(&mut self, block: &[Stmt], param: &Option<Pattern>, handler: &Option<Vec<Stmt>>, finalizer: &Option<Vec<Stmt>>) -> CResult<()> {
        let fin = if finalizer.is_some() {
            let at = self.emit(Op::PushFinally(0));
            self.f().ctl.push(Ctl::Finally { entry_jumps: Vec::new(), pending: Vec::new() });
            Some(at)
        } else {
            None
        };
        self.clear_ret();
        if let Some(h) = handler {
            let c = self.emit(Op::PushCatch(0));
            self.f().ctl.push(Ctl::Handler);
            self.block(block)?;
            self.f().ctl.pop();
            self.emit(Op::PopHandler);
            let over = self.emit(Op::Jump(0));
            self.patch(c);
            // [exception]
            self.clear_ret();
            match param {
                Some(p) => {
                    self.push_scope();
                    let is_simple = matches!(p, Pattern::Ident(..));
                    let mut names = Vec::new();
                    pattern_names(p, &mut names);
                    for &n in &names {
                        self.declare(n, if is_simple { Bind::SimpleCatch } else { Bind::Let }, 0)?;
                    }
                    // §14.15.1: CatchParameter BoundNames may not clash with
                    // LexicallyDeclaredNames of the catch Block (let/const/class/using/function).
                    for (ln, _) in lexical_decls(h, false) {
                        if names.contains(&ln) {
                            let s = self.interner.atom_string(ln);
                            return self.err(&format!("Identifier '{}' has already been declared", s), 0);
                        }
                    }
                    self.bind(p, Mode::Init(VarKind::Let))?;
                    self.block(h)?;
                    self.pop_scope();
                }
                None => {
                    self.emit(Op::Pop);
                    self.block(h)?;
                }
            }
            self.patch(over);
        } else {
            self.block(block)?;
        }
        if let (Some(fin_at), Some(fbody)) = (fin, finalizer) {
            let (entry_jumps, pending) = match self.f().ctl.pop() {
                Some(Ctl::Finally { entry_jumps, pending }) => (entry_jumps, pending),
                _ => (Vec::new(), Vec::new()),
            };
            self.emit(Op::PopHandler);
            self.emit(Op::Undef);
            self.emit(Op::Int(0));
            self.patch(fin_at);
            for j in entry_jumps {
                self.patch(j);
            }
            self.f().ctl.push(Ctl::Temp(2));
            let completion = self.f().completion;
            if completion {
                // §14.15.3: if finally completes normally, keep the try/catch
                // completion value; if it exits abruptly (break/continue), keep
                // finally's own completion value (UpdateEmpty(F, undefined)).
                self.emit(Op::GetRet);
                self.f().ctl.push(Ctl::Temp(1));
                self.clear_ret();
                self.block(fbody)?;
                self.f().ctl.pop();
                self.emit(Op::SetRet);
            } else {
                self.block(fbody)?;
            }
            self.f().ctl.pop();
            for (k, target) in pending {
                let j = self.emit(Op::IfKind { k, target: 0 });
                self.jump_to(target)?;
                self.patch(j);
            }
            self.emit(Op::EndFinally);
        }
        Ok(())
    }

    // ---- patterns ----

    /// [v ->] binds or assigns the value on top of the stack.
    fn bind(&mut self, pat: &Pattern, mode: Mode) -> CResult<()> {
        self.depth += 1;
        if self.depth > max_depth() {
            self.depth -= 1;
            return self.err("Too much nesting", 0);
        }
        let r = self.bind_inner(pat, mode);
        self.depth -= 1;
        r
    }

    fn default_and_bind(&mut self, target: &Pattern, default: &Option<Expr>, mode: Mode) -> CResult<()> {
        if let Some(d) = default {
            let j = self.emit(Op::JumpIfNotUndef(0));
            match target {
                Pattern::Ident(n, _) => self.expr_named(d, *n)?,
                _ => self.expr(d)?,
            }
            self.patch(j);
        }
        self.bind(target, mode)
    }

    /// Evaluates one element (or rest element) of `Pattern::Array`.
    /// Stack on entry and exit: `[..., iter_record]`.
    /// Per ECMA-262 §13.15.5.5, when the target is a non-destructuring
    /// assignment target (member/index/private/super/call), the target
    /// reference must be evaluated before stepping/draining the iterator so
    /// abrupt completions close the iterator without advancing it.
    fn array_elem_bind(&mut self, target: &Pattern, default: &Option<Expr>, is_rest: bool, mode: Mode) -> CResult<()> {
        if let Pattern::Expr(e) = target {
            let mut expr = e;
            while let Expr::Paren(inner) = expr {
                expr = inner;
            }
            match expr {
                Expr::Ident(a, p) => {
                    let ident = Pattern::Ident(*a, *p);
                    self.emit(if is_rest { Op::IterRest } else { Op::IterValue });
                    return if is_rest {
                        self.bind(&ident, mode)
                    } else {
                        self.default_and_bind(&ident, default, mode)
                    };
                }
                Expr::Member { obj, prop, .. } => {
                    self.expr(obj)?;
                    self.f().ctl.push(Ctl::Temp(1));
                    self.emit(Op::DupAt(1));
                    self.emit(if is_rest { Op::IterRest } else { Op::IterValue });
                    self.emit(Op::Swap);
                    self.emit(Op::Pop);
                    if let Some(d) = default {
                        let j = self.emit(Op::JumpIfNotUndef(0));
                        self.expr(d)?;
                        self.patch(j);
                    }
                    self.f().ctl.pop();
                    self.emit(Op::SetProp(prop.0));
                    self.emit(Op::Pop);
                    return Ok(());
                }
                Expr::Index { obj, index, .. } => {
                    self.expr(obj)?;
                    self.f().ctl.push(Ctl::Temp(1));
                    self.expr(index)?;
                    self.f().ctl.pop();
                    self.f().ctl.push(Ctl::Temp(2));
                    self.emit(Op::DupAt(2));
                    self.emit(if is_rest { Op::IterRest } else { Op::IterValue });
                    self.emit(Op::Swap);
                    self.emit(Op::Pop);
                    if let Some(d) = default {
                        let j = self.emit(Op::JumpIfNotUndef(0));
                        self.expr(d)?;
                        self.patch(j);
                    }
                    self.f().ctl.pop();
                    self.emit(Op::SetElem);
                    self.emit(Op::Pop);
                    return Ok(());
                }
                Expr::PrivMember { obj, name, .. } => {
                    self.expr(obj)?;
                    self.load_private(*name)?;
                    self.f().ctl.push(Ctl::Temp(2));
                    self.emit(Op::DupAt(2));
                    self.emit(if is_rest { Op::IterRest } else { Op::IterValue });
                    self.emit(Op::Swap);
                    self.emit(Op::Pop);
                    if let Some(d) = default {
                        let j = self.emit(Op::JumpIfNotUndef(0));
                        self.expr(d)?;
                        self.patch(j);
                    }
                    self.f().ctl.pop();
                    self.emit(Op::SetPrivate);
                    self.emit(Op::Pop);
                    return Ok(());
                }
                Expr::SuperMember(_) | Expr::SuperIndex(_) => {
                    self.load_home_fn(0)?;
                    self.load_this();
                    self.f().ctl.push(Ctl::Temp(2));
                    match expr {
                        Expr::SuperMember(p) => self.emit_atom_str(*p),
                        Expr::SuperIndex(i) => self.expr(i)?,
                        _ => {}
                    }
                    self.f().ctl.pop();
                    self.f().ctl.push(Ctl::Temp(3));
                    self.emit(Op::DupAt(3));
                    self.emit(if is_rest { Op::IterRest } else { Op::IterValue });
                    self.emit(Op::Swap);
                    self.emit(Op::Pop);
                    if let Some(d) = default {
                        let j = self.emit(Op::JumpIfNotUndef(0));
                        self.expr(d)?;
                        self.patch(j);
                    }
                    self.f().ctl.pop();
                    self.emit(Op::SetSuper);
                    self.emit(Op::Pop);
                    return Ok(());
                }
                Expr::Call { .. } => {
                    self.expr(expr)?;
                    self.emit(Op::Pop);
                    let i = self.str_const(&JsStr::new("Invalid left-hand side in assignment"));
                    self.emit(Op::ThrowError { kind: 1, msg: i });
                    return Ok(());
                }
                _ => return self.err("Invalid assignment target", 0),
            }
        }
        self.emit(if is_rest { Op::IterRest } else { Op::IterValue });
        if is_rest {
            self.bind(target, mode)
        } else {
            self.default_and_bind(target, default, mode)
        }
    }

    /// Reads property `key` (static `Some(k)`, or computed on stack just below
    /// `extra` target slots when `None`) from the destructuring source object.
    fn emit_obj_prop_get(&mut self, extra: u32, has_rest: bool, key: Option<Atom>) {
        match key {
            Some(k) => {
                self.emit(Op::DupAt((if has_rest { 1 } else { 0 }) + extra));
                if self.plain_key(k) {
                    self.emit(Op::GetProp(k.0));
                } else {
                    self.emit_key(k);
                    self.emit(Op::GetElem);
                }
            }
            None => {
                self.emit(Op::DupAt((if has_rest { 2 } else { 1 }) + extra));
                self.emit(Op::DupAt(extra + 1));
                self.emit(Op::GetElem);
            }
        }
    }

    /// Evaluates one keyed property of `Pattern::Object` per ECMA-262 §13.15.5.6:
    /// when the target is a non-destructuring reference, evaluate it before
    /// reading `GetV(value, propertyName)` and before evaluating any default.
    fn obj_prop_bind(&mut self, target: &Pattern, default: &Option<Expr>, has_rest: bool, key: Option<Atom>, mode: Mode) -> CResult<()> {
        if let Pattern::Ident(a, _) = target {
            if matches!(mode, Mode::Assign | Mode::Init(VarKind::Var)) {
                let (res, withs) = self.resolve(*a);
                if !withs.is_empty() {
                    self.emit_with_resolve(*a, &withs);
                    self.f().ctl.push(Ctl::Temp(1));
                    self.emit_obj_prop_get(1, has_rest, key);
                    if let Some(d) = default {
                        let j = self.emit(Op::JumpIfNotUndef(0));
                        self.expr_named(d, *a)?;
                        self.patch(j);
                    }
                    self.f().ctl.pop();
                    self.emit_with_put_ref(*a, &res);
                    self.emit(Op::Pop);
                    return Ok(());
                }
            }
        }
        if let Pattern::Expr(e) = target {
            let mut expr = e;
            let mut parens = false;
            while let Expr::Paren(inner) = expr {
                parens = true;
                expr = inner;
            }
            match expr {
                Expr::Ident(a, p) => {
                    let (res, withs) = self.resolve(*a);
                    if !withs.is_empty() {
                        self.emit_with_resolve(*a, &withs);
                        self.f().ctl.push(Ctl::Temp(1));
                        self.emit_obj_prop_get(1, has_rest, key);
                        if let Some(d) = default {
                            let j = self.emit(Op::JumpIfNotUndef(0));
                            if parens {
                                self.expr(d)?;
                            } else {
                                self.expr_named(d, *a)?;
                            }
                            self.patch(j);
                        }
                        self.f().ctl.pop();
                        self.emit_with_put_ref(*a, &res);
                        self.emit(Op::Pop);
                        return Ok(());
                    }
                    let ident = Pattern::Ident(*a, *p);
                    self.emit_obj_prop_get(0, has_rest, key);
                    if parens {
                        if let Some(d) = default {
                            let j = self.emit(Op::JumpIfNotUndef(0));
                            self.expr(d)?;
                            self.patch(j);
                        }
                        return self.bind(&ident, mode);
                    }
                    return self.default_and_bind(&ident, default, mode);
                }
                Expr::Member { obj, prop, .. } => {
                    self.expr(obj)?;
                    self.f().ctl.push(Ctl::Temp(1));
                    self.emit_obj_prop_get(1, has_rest, key);
                    if let Some(d) = default {
                        let j = self.emit(Op::JumpIfNotUndef(0));
                        self.expr(d)?;
                        self.patch(j);
                    }
                    self.f().ctl.pop();
                    self.emit(Op::SetProp(prop.0));
                    self.emit(Op::Pop);
                    return Ok(());
                }
                Expr::Index { obj, index, .. } => {
                    self.expr(obj)?;
                    self.f().ctl.push(Ctl::Temp(1));
                    self.expr(index)?;
                    self.f().ctl.pop();
                    self.f().ctl.push(Ctl::Temp(2));
                    self.emit_obj_prop_get(2, has_rest, key);
                    if let Some(d) = default {
                        let j = self.emit(Op::JumpIfNotUndef(0));
                        self.expr(d)?;
                        self.patch(j);
                    }
                    self.f().ctl.pop();
                    self.emit(Op::SetElem);
                    self.emit(Op::Pop);
                    return Ok(());
                }
                Expr::PrivMember { obj, name, .. } => {
                    self.expr(obj)?;
                    self.load_private(*name)?;
                    self.f().ctl.push(Ctl::Temp(2));
                    self.emit_obj_prop_get(2, has_rest, key);
                    if let Some(d) = default {
                        let j = self.emit(Op::JumpIfNotUndef(0));
                        self.expr(d)?;
                        self.patch(j);
                    }
                    self.f().ctl.pop();
                    self.emit(Op::SetPrivate);
                    self.emit(Op::Pop);
                    return Ok(());
                }
                Expr::SuperMember(_) | Expr::SuperIndex(_) => {
                    self.load_home_fn(0)?;
                    self.load_this();
                    self.f().ctl.push(Ctl::Temp(2));
                    match expr {
                        Expr::SuperMember(p) => self.emit_atom_str(*p),
                        Expr::SuperIndex(i) => {
                            self.expr(i)?;
                            self.emit(Op::ToPropKey);
                        }
                        _ => {}
                    }
                    self.f().ctl.pop();
                    self.f().ctl.push(Ctl::Temp(3));
                    self.emit_obj_prop_get(3, has_rest, key);
                    if let Some(d) = default {
                        let j = self.emit(Op::JumpIfNotUndef(0));
                        self.expr(d)?;
                        self.patch(j);
                    }
                    self.f().ctl.pop();
                    self.emit(Op::SetSuper);
                    self.emit(Op::Pop);
                    return Ok(());
                }
                Expr::Call { .. } => {
                    self.expr(expr)?;
                    self.emit(Op::Pop);
                    let i = self.str_const(&JsStr::new("Invalid left-hand side in assignment"));
                    self.emit(Op::ThrowError { kind: 1, msg: i });
                    return Ok(());
                }
                _ => return self.err("Invalid assignment target", 0),
            }
        }
        self.emit_obj_prop_get(0, has_rest, key);
        self.default_and_bind(target, default, mode)
    }

    fn bind_inner(&mut self, pat: &Pattern, mode: Mode) -> CResult<()> {
        match pat {
            Pattern::Ident(n, _) => match mode {
                Mode::Assign => self.store_var(*n),
                Mode::Init(k) => self.init_var(*n, k),
            },
            Pattern::Expr(e) => match e {
                Expr::Member { obj, prop, .. } => {
                    self.expr(obj)?;
                    self.emit(Op::Swap);
                    self.emit(Op::SetProp(prop.0));
                    self.emit(Op::Pop);
                }
                Expr::Index { obj, index, .. } => {
                    self.expr(obj)?;
                    self.expr(index)?;
                    self.emit(Op::Rot3);
                    self.emit(Op::Rot3);
                    self.emit(Op::SetElem);
                    self.emit(Op::Pop);
                }
                Expr::PrivMember { obj, name, .. } => {
                    self.expr(obj)?;
                    self.load_private(*name)?;
                    self.emit(Op::Rot3);
                    self.emit(Op::Rot3);
                    self.emit(Op::SetPrivate);
                    self.emit(Op::Pop);
                }
                Expr::SuperMember(_) | Expr::SuperIndex(_) => {
                    // [v] -> [v fn this key] -> [fn this key v]
                    self.load_home_fn(0)?;
                    self.load_this();
                    match e {
                        Expr::SuperMember(p) => self.emit_atom_str(*p),
                        Expr::SuperIndex(i) => self.expr(i)?,
                        _ => {}
                    }
                    self.emit(Op::DupAt(3));
                    self.emit(Op::SetSuper);
                    self.emit(Op::Pop);
                    self.emit(Op::Pop);
                }
                Expr::Paren(inner) => {
                    // Parenthesised simple target.
                    let tmp = match &**inner {
                        Expr::Ident(a, p) => {
                            return self.bind(&Pattern::Ident(*a, *p), mode);
                        }
                        other => other,
                    };
                    return self.bind_member_ref(tmp);
                }
                Expr::Call { .. } => {
                    self.emit(Op::Pop);
                    self.expr(e)?;
                    self.emit(Op::Pop);
                    let i = self.str_const(&JsStr::new("Invalid left-hand side in assignment"));
                    self.emit(Op::ThrowError { kind: 1, msg: i });
                }
                _ => return self.err("Invalid assignment target", 0),
            },
            Pattern::Array { elems, rest } => {
                self.emit(Op::GetIter);
                self.emit(Op::PushIterClose);
                self.f().ctl.push(Ctl::Iter { is_async: false });
                for e in elems {
                    match e {
                        None => {
                            self.emit(Op::IterValue);
                            self.emit(Op::Pop);
                        }
                        Some(el) => self.array_elem_bind(&el.target, &el.default, false, mode)?,
                    }
                }
                if let Some(r) = rest {
                    self.array_elem_bind(r, &None, true, mode)?;
                }
                self.f().ctl.pop();
                self.emit(Op::PopHandler);
                self.emit(Op::IterClose);
            }
            Pattern::Object { props, rest } => {
                self.emit(Op::RequireCoercible);
                let has_rest = rest.is_some();
                if has_rest {
                    self.emit(Op::NewArray);
                }
                self.f().ctl.push(Ctl::Temp(if has_rest { 2 } else { 1 }));
                for p in props {
                    match &p.key {
                        PropName::Static(k) => {
                            if has_rest {
                                self.emit_key(*k);
                                self.emit(Op::ArrayPush);
                            }
                            self.obj_prop_bind(&p.target, &p.default, has_rest, Some(*k), mode)?;
                        }
                        PropName::Computed(e) => {
                            self.expr(e)?;
                            self.emit(Op::ToPropKey);
                            if has_rest {
                                self.emit(Op::ArrayPushKeep);
                            }
                            self.f().ctl.push(Ctl::Temp(1));
                            self.obj_prop_bind(&p.target, &p.default, has_rest, None, mode)?;
                            self.f().ctl.pop();
                            self.emit(Op::Pop);
                        }
                        PropName::Private(_) => return self.err("Unexpected private name", 0),
                    }
                }
                self.f().ctl.pop();
                match rest {
                    Some(r) => {
                        self.emit(Op::ObjRest);
                        self.bind(r, mode)?;
                    }
                    None => {
                        self.emit(Op::Pop);
                    }
                }
            }
        }
        Ok(())
    }

    fn bind_member_ref(&mut self, e: &Expr) -> CResult<()> {
        match e {
            Expr::Member { obj, prop, .. } => {
                self.expr(obj)?;
                self.emit(Op::Swap);
                self.emit(Op::SetProp(prop.0));
                self.emit(Op::Pop);
                Ok(())
            }
            Expr::Index { obj, index, .. } => {
                self.expr(obj)?;
                self.expr(index)?;
                self.emit(Op::Rot3);
                self.emit(Op::Rot3);
                self.emit(Op::SetElem);
                self.emit(Op::Pop);
                Ok(())
            }
            Expr::Paren(inner) => match &**inner {
                Expr::Ident(a, _) => {
                    self.store_var(*a);
                    Ok(())
                }
                other => self.bind_member_ref(other),
            },
            Expr::Call { .. } => {
                self.emit(Op::Pop);
                self.expr(e)?;
                self.emit(Op::Pop);
                let i = self.str_const(&JsStr::new("Invalid left-hand side in assignment"));
                self.emit(Op::ThrowError { kind: 1, msg: i });
                Ok(())
            }
            _ => self.err("Invalid assignment target", 0),
        }
    }

    // ---- functions ----

    /// Declares a function body's `var`s, function declarations and lexical
    /// declarations in the current scope.
    fn declare_body(&mut self, f: &Func, is_arrow: bool) -> CResult<()> {
        let mut vars = Vec::new();
        collect_vars(&f.body, &mut vars, true, false);
        let lex = lexical_decls(&f.body, true);
        for v in &vars {
            if lex.iter().any(|(n, _)| n == v) {
                let msg = format!("Identifier '{}' has already been declared", self.interner.atom_string(*v));
                return self.err(&msg, f.src_start);
            }
            self.declare(*v, Bind::Var, 0)?;
        }
        if !f.strict {
            // Annex B.3.3.1: block-level functions also get a var binding
            // unless that would clash with a lexical or parameter name.
            let mut outer: Vec<Atom> = lex.iter().map(|(n, _)| *n).collect();
            for p in &f.params {
                pattern_names(&p.target, &mut outer);
            }
            if let Some(r) = &f.rest {
                pattern_names(r, &mut outer);
            }
            if !is_arrow {
                outer.push(atoms::ARGUMENTS);
            }
            let annex = annex_b_fns(&f.body, &outer);
            for (_, n) in &annex {
                self.declare(*n, Bind::Var, 0)?;
            }
            self.f().annex_b = annex.iter().map(|(p, _)| *p).collect();
        }
        for s in &f.body {
            if let Some(fd) = as_func_decl(s) {
                if let Some(n) = fd.name {
                    self.declare(n, Bind::Var, 0)?;
                }
            }
        }
        for (n, b) in &lex {
            self.declare(*n, *b, f.src_start)?;
        }
        Ok(())
    }

    fn function(&mut self, func: &Rc<Func>, name_hint: Option<Atom>) -> CResult<u32> {
        self.function_with_fields(func, name_hint, true)
    }

    fn function_with_fields(&mut self, func: &Rc<Func>, name_hint: Option<Atom>, has_instance_elements: bool) -> CResult<u32> {
        let f: &Func = func;
        let prefix = match (f.kind, f.name) {
            (FuncKind::Normal, Some(n)) => {
                let s = self.interner.atom_string(n);
                if s.chars().next().is_some_and(char::is_uppercase) { Some(Rc::from(s)) } else { None }
            }
            (FuncKind::Normal | FuncKind::Arrow, None) => self.fns.last().and_then(|p| p.infer_prefix.clone()),
            _ => None,
        };
        let parent_cap = self.fns.last().and_then(|p| p.by_val_cap);
        self.push_fn(f.kind, f.is_async, f.is_generator, f.strict, f.has_closures);
        self.f().infer_prefix = prefix;
        self.f().parent_cap = parent_cap;
        self.f().is_field_init = f.is_field_init;
        // Declarations, in shadowing order.
        let mut param_names = Vec::new();
        for p in &f.params {
            pattern_names(&p.target, &mut param_names);
        }
        if let Some(r) = &f.rest {
            pattern_names(r, &mut param_names);
        }
        // With a non-simple parameter list the parameters are in their TDZ
        // until bound (§10.2.11 step 21), and the body's variables live in a
        // separate environment (step 28) so that parameter expressions do not
        // see them.
        let separate = !f.simple_params;
        // Registers for what no nested function or class mentions. A mapped
        // arguments object aliases the parameters by environment slot, so a
        // function that uses `arguments` keeps its top scope in the environment.
        // With a direct eval in it, any name may be looked up: no registers.
        self.f().captured = if f.has_direct_eval { None } else { Some(f.closure_names.clone()) };
        self.f().scopes[0].regs = !f.uses_arguments && !f.has_direct_eval;
        if f.has_direct_eval && !f.strict {
            self.f().scopes[0].has_eval_vars = true;
        }
        for n in &param_names {
            self.declare(*n, if separate { Bind::Let } else { Bind::Var }, f.src_start)?;
        }
        let is_arrow = f.kind == FuncKind::Arrow;
        // A `let`/`const`/`class` named `arguments` in the body means no
        // arguments object, when the parameters share the body's environment
        // (§10.2.11 step 18). With parameter expressions the body's
        // declarations live apart, so both exist.
        let lexical_arguments = !separate && lexical_decls(&f.body, true).iter().any(|(n, _)| *n == atoms::ARGUMENTS);
        let args_slot = if f.uses_arguments && !is_arrow && !lexical_arguments && !param_names.contains(&atoms::ARGUMENTS) {
            Some(self.declare(atoms::ARGUMENTS, Bind::Var, 0)?)
        } else {
            None
        };
        // Sloppy functions with simple parameter lists get a mapped arguments
        // object (§10.4.4.7) whose indices alias the parameter bindings.
        // Non-simple parameter lists get an unmapped arguments object (§10.2.11).
        if args_slot.is_some() && !f.strict {
            if f.simple_params && f.rest.is_none() {
                let mut map = Vec::with_capacity(f.params.len());
                for p in &f.params {
                    match (&p.target, &p.default) {
                        (Pattern::Ident(n, _), None) => map.push(self.declare(*n, Bind::Var, 0)?),
                        _ => {
                            map.clear();
                            break;
                        }
                    }
                }
                // With duplicate names only the last parameter is mapped.
                for i in 0..map.len() {
                    if map[i + 1..].contains(&map[i]) {
                        map[i] = UNMAPPED;
                    }
                }
                self.f().arg_map = map;
            } else {
                self.f().arg_map = vec![crate::bytecode::UNMAPPED_ARGS];
            }
        }
        if !separate {
            self.declare_body(f, is_arrow)?;
        }
        let derived = f.kind == FuncKind::DerivedCtor;
        let this_slot = if (f.this_captured || derived) && !is_arrow { Some(self.declare(atoms::THIS, Bind::Let, 0)?) } else { None };
        let nt_slot = if f.new_target_captured && !is_arrow { Some(self.declare(atoms::NEW, Bind::Var, 0)?) } else { None };
        let fn_slot = if f.super_captured && !is_arrow { Some(self.declare(atoms::SUPER, Bind::Var, 0)?) } else { None };
        let self_slot = match f.name {
            Some(n) if f.is_expr && f.kind == FuncKind::Normal && self.f().scopes[0].find(n).is_none() => Some(self.declare(n, Bind::FuncName, 0)?),
            _ => None,
        };

        // Every name of the function-level scope is declared by now. If none
        // of them needs an environment slot, the scope has no environment:
        // a call allocates none, and names further out are one hop nearer.
        {
            let sc = &mut self.f().scopes[0];
            if sc.regs && sc.env_slots == 0 {
                sc.has_env = false;
            }
        }
        // Prologue. An async function starts its promise first, so that errors
        // while binding parameters reject it instead of throwing.
        let early_start = f.is_async && !f.is_generator;
        if early_start {
            self.emit(Op::GenStart);
        }
        if let Some(slot) = this_slot {
            if !derived {
                self.emit(Op::LoadThis);
                self.emit(Op::SetLocal { hops: 0, slot });
            }
        }
        if let Some(slot) = nt_slot {
            self.emit(Op::LoadNewTarget);
            self.emit(Op::SetLocal { hops: 0, slot });
        }
        if let Some(slot) = fn_slot {
            self.emit(Op::LoadCallee);
            self.emit(Op::SetLocal { hops: 0, slot });
        }
        if let Some(slot) = self_slot {
            self.emit(Op::LoadCallee);
            self.emit(Op::SetLocal { hops: 0, slot });
        }
        if f.kind == FuncKind::ClassCtor && has_instance_elements {
            self.emit(Op::LoadThis);
            self.emit(Op::LoadCallee);
            self.emit(Op::InitFields);
        }
        if let Some(slot) = args_slot {
            self.emit(Op::CreateArguments);
            self.emit(Op::SetLocal { hops: 0, slot });
        }
        if separate {
            self.f().in_param_expr = true;
        }
        for (i, p) in f.params.iter().enumerate() {
            self.emit(Op::LoadArg(i as u32));
            self.default_and_bind(&p.target, &p.default, Mode::Init(if separate { VarKind::Let } else { VarKind::Var }))?;
        }
        if let Some(r) = &f.rest {
            self.emit(Op::RestArgs(f.params.len() as u32));
            self.bind(r, Mode::Init(if separate { VarKind::Let } else { VarKind::Var }))?;
        }
        if separate {
            self.f().in_param_expr = false;
            // Parameters are initialised from here on.
            for v in self.f().scopes[0].vars.iter_mut() {
                if param_names.contains(&v.0) {
                    v.2 = Bind::Var;
                }
            }
            self.push_scope();
            let var_sc = self.f().scopes.len() - 1;
            self.f().var_scope = var_sc;
            if f.has_direct_eval && !f.strict {
                self.f().scopes[var_sc].has_eval_vars = true;
            }
            self.declare_body(f, is_arrow)?;
        }
        if separate {
            let lex = lexical_decls(&f.body, true);
            if let Some((n, _)) = lex.iter().find(|(n, _)| param_names.contains(n)) {
                let msg = format!("Identifier '{}' has already been declared", self.interner.atom_string(*n));
                return self.err(&msg, f.src_start);
            }
            // A body variable named like a parameter (or `arguments`) starts
            // with that binding's value.
            let names: Vec<(Atom, u16)> = self.f().scopes.last().map(|sc| sc.vars.iter().filter(|v| v.2 == Bind::Var).map(|v| (v.0, v.1)).collect()).unwrap_or_default();
            for (n, slot) in names {
                if !param_names.contains(&n) && n != atoms::ARGUMENTS {
                    continue;
                }
                if let Some(outer) = self.f().scopes[0].find(n).map(|i| self.f().scopes[0].vars[i].1) {
                    self.emit(Op::GetLocal { hops: 1, slot: outer });
                    self.emit(Op::SetLocal { hops: 0, slot });
                }
            }
        }
        self.hoist_functions(&f.body)?;
        if f.is_generator {
            self.emit(Op::GenStart);
        }
        if f.default_ctor && derived {
            self.emit(Op::SuperCallForward);
            if let Some(slot) = this_slot {
                self.emit(Op::Dup);
                self.emit(Op::InitThis { hops: 0, slot });
                self.emit(Op::LoadCallee);
                self.emit(Op::InitFields);
            }
        }
        self.stmts_disposing(&f.body)?;
        if separate {
            self.pop_scope();
        }
        self.emit(Op::Undef);
        if derived {
            if let Some(slot) = this_slot {
                self.emit(Op::CheckCtorRet { hops: 0, slot });
            }
        }
        self.emit(Op::Return);
        let name = f.name.or(name_hint).unwrap_or(atoms::EMPTY);
        let used_cap = if self.f().used_parent_cap { self.f().parent_cap.map(|(_, reg)| reg) } else { None };
        let mut proto = self.pop_fn(name, f.length, f.src_start, f.src_end);
        proto.inferred_name = self.inferred.remove(&Rc::as_ptr(func));
        let parent = self.f();
        parent.last_fn_cap = used_cap;
        parent.funcs.push(Rc::new(proto));
        Ok(parent.funcs.len() as u32 - 1)
    }

    fn emit_func_closure(&mut self, func: &Rc<Func>, name_hint: Option<Atom>) -> CResult<()> {
        let idx = self.function(func, name_hint)?;
        if let Some(reg) = self.f().last_fn_cap.take() {
            self.emit(Op::ClosureCap { func: idx, reg });
        } else {
            self.emit(Op::Closure(idx));
        }
        Ok(())
    }

    fn push_prop_key(&mut self, key: &PropName) -> CResult<()> {
        match key {
            PropName::Static(a) => self.emit_key(*a),
            PropName::Computed(e) => {
                self.expr(e)?;
                self.emit(Op::ToPropKey);
            }
            PropName::Private(n) => self.load_private(*n)?,
        }
        Ok(())
    }

    /// Pushes the class constructor.
    fn class(&mut self, c: &Class, name_hint: Option<Atom>) -> CResult<()> {
        let mut privs: Vec<Atom> = Vec::new();
        for m in &c.members {
            if let PropName::Private(n) = &m.key {
                let a = self.priv_atom(*n);
                if !privs.contains(&a) {
                    privs.push(a);
                }
            }
        }
        let has_static_computed = c.members.iter().any(|m| {
            m.is_static && matches!(m.kind, MemberKind::Field(_)) && matches!(m.key, PropName::Computed(_))
        });
        let scoped = c.name.is_some() || !privs.is_empty() || has_static_computed;
        if scoped {
            self.push_scope();
            if let Some(n) = c.name {
                self.declare(n, Bind::Const, c.src_start)?;
            }
        }
        let was_strict = self.f().strict;
        self.f().strict = true;
        // ClassHeritage evaluates in the outer PrivateEnvironment (§15.7.14),
        // before this class's private names are declared in classScope.
        if let Some(s) = &c.superclass {
            self.expr(s)?;
        }
        for a in &privs {
            let slot = self.declare(*a, Bind::Var, 0)?;
            self.emit(Op::NewPrivateName(a.0));
            self.emit(Op::SetLocal { hops: 0, slot });
        }
        let mut static_key_slots: Vec<Option<u16>> = Vec::with_capacity(c.members.len());
        for (mi, m) in c.members.iter().enumerate() {
            if m.is_static && matches!(m.kind, MemberKind::Field(_)) && matches!(m.key, PropName::Computed(_)) {
                let a = self.interner.intern_str(&format!("\0sfk{}", mi));
                let slot = self.declare(a, Bind::Var, 0)?;
                static_key_slots.push(Some(slot));
            } else {
                static_key_slots.push(None);
            }
        }
        let name = c.name.or(name_hint);
        let has_instance_elements = c.members.iter().any(|m| {
            !m.is_static && (matches!(m.kind, MemberKind::Field(_)) || matches!(m.key, PropName::Private(_)))
        });
        let idx = self.function_with_fields(&c.ctor, name, has_instance_elements)?;
        // Class source text is what toString shows.
        if let Some(p) = self.f().funcs.pop() {
            let mut p = Rc::try_unwrap(p).unwrap_or_else(|rc| clone_proto(&rc));
            p.src_start = c.src_start;
            p.src_end = c.src_end;
            if c.name.is_none() {
                p.name = name.unwrap_or(atoms::EMPTY);
            }
            self.f().funcs.push(Rc::new(p));
        }
        self.emit(Op::MakeClass { has_super: c.superclass.is_some(), func: idx });
        // [ctor proto]
        self.f().ctl.push(Ctl::Temp(2));
        for (mi, m) in c.members.iter().enumerate() {
            let is_priv = matches!(m.key, PropName::Private(_));
            match &m.kind {
                MemberKind::Method(f) | MemberKind::Get(f) | MemberKind::Set(f) => {
                    let kind = match &m.kind {
                        MemberKind::Method(_) => 1u8,
                        MemberKind::Get(_) => 2,
                        _ => 3,
                    };
                    if is_priv && !m.is_static {
                        self.emit(Op::DupAt(1));
                        self.push_prop_key(&m.key)?;
                        let fi = self.function(f, None)?;
                        self.emit(Op::Closure(fi));
                        self.emit(Op::AddField(kind));
                    } else {
                        self.emit(Op::DupAt(if m.is_static { 1 } else { 0 }));
                        self.push_prop_key(&m.key)?;
                        let fi = self.function(f, None)?;
                        self.emit(Op::Closure(fi));
                        self.emit(match kind {
                            1 => Op::DefMethod { enumerable: false },
                            2 => Op::DefGetter { enumerable: false },
                            _ => Op::DefSetter { enumerable: false },
                        });
                    }
                    self.emit(Op::Pop);
                }
                MemberKind::Field(init) if !m.is_static => {
                    self.emit(Op::DupAt(1));
                    self.push_prop_key(&m.key)?;
                    match init {
                        Some(f) => {
                            let fi = self.function(f, None)?;
                            self.emit(Op::Closure(fi));
                        }
                        None => {
                            self.emit(Op::Undef);
                        }
                    }
                    self.emit(Op::AddField(0));
                    self.emit(Op::Pop);
                }
                MemberKind::Field(_) if m.is_static => {
                    // §15.7.14: evaluate computed static field keys in source order
                    // alongside methods and instance fields, before initializing statics.
                    if let Some(slot) = static_key_slots[mi] {
                        self.push_prop_key(&m.key)?;
                        self.emit(Op::SetLocal { hops: 0, slot });
                    }
                }
                _ => {}
            }
        }
        if let Some(n) = c.name {
            if let (Res::Local { hops, slot, .. }, _) = self.resolve(n) {
                self.emit(Op::DupAt(1));
                self.emit(Op::SetLocal { hops, slot });
            }
        }
        for (mi, m) in c.members.iter().enumerate() {
            match &m.kind {
                MemberKind::Field(init) if m.is_static => {
                    self.emit(Op::DupAt(1));
                    if let Some(slot) = static_key_slots[mi] {
                        self.emit(Op::GetLocal { hops: 0, slot });
                    } else {
                        self.push_prop_key(&m.key)?;
                    }
                    match init {
                        Some(f) => {
                            let fi = self.function(f, None)?;
                            self.emit(Op::Closure(fi));
                        }
                        None => {
                            self.emit(Op::Undef);
                        }
                    }
                    self.emit(Op::InitStaticField);
                    self.emit(Op::Pop);
                }
                MemberKind::StaticBlock(f) => {
                    self.emit(Op::DupAt(1));
                    let fi = self.function(f, None)?;
                    self.emit(Op::Closure(fi));
                    self.emit(Op::StaticBlock);
                    self.emit(Op::Pop);
                }
                _ => {}
            }
        }
        self.f().ctl.pop();
        self.emit(Op::Pop);
        self.f().strict = was_strict;
        if scoped {
            self.pop_scope();
        }
        Ok(())
    }

    // ---- expressions ----

    /// Compiles `e`, naming it `name` if it is an anonymous function or class.
    fn expr_named(&mut self, e: &Expr, name: Atom) -> CResult<()> {
        match e {
            Expr::Function(f) if f.name.is_none() => {
                self.emit_func_closure(f, Some(name))
            }
            Expr::Class(c) if c.name.is_none() => self.class(c, Some(name)),
            Expr::Paren(inner) if is_anon_fn(inner) => self.expr_named(inner, name),
            _ => self.expr(e),
        }
    }

    fn expr(&mut self, e: &Expr) -> CResult<()> {
        self.depth += 1;
        if self.depth > max_depth() {
            self.depth -= 1;
            return self.err("Too much nesting", 0);
        }
        let r = self.expr_inner(e);
        self.depth -= 1;
        r
    }

    fn binop(op: BinOp) -> Op {
        match op {
            BinOp::Add => Op::Add,
            BinOp::Sub => Op::Sub,
            BinOp::Mul => Op::Mul,
            BinOp::Div => Op::Div,
            BinOp::Mod => Op::Mod,
            BinOp::Exp => Op::Exp,
            BinOp::Shl => Op::Shl,
            BinOp::Shr => Op::Shr,
            BinOp::UShr => Op::UShr,
            BinOp::BitAnd => Op::BitAnd,
            BinOp::BitOr => Op::BitOr,
            BinOp::BitXor => Op::BitXor,
            BinOp::Eq => Op::Eq,
            BinOp::Ne => Op::Ne,
            BinOp::StrictEq => Op::StrictEq,
            BinOp::StrictNe => Op::StrictNe,
            BinOp::Lt => Op::Lt,
            BinOp::Gt => Op::Gt,
            BinOp::Le => Op::Le,
            BinOp::Ge => Op::Ge,
            BinOp::In => Op::In,
            BinOp::InstanceOf => Op::InstanceOf,
        }
    }

    fn short_jump(&mut self, op: Op) -> CResult<()> {
        let j = self.emit(op);
        match self.f().chains.last_mut() {
            Some(c) => {
                c.push(j);
                Ok(())
            }
            None => self.err("Invalid optional chain", 0),
        }
    }

    /// Compiles a callee, leaving [f this].
    fn callee(&mut self, e: &Expr) -> CResult<()> {
        match e {
            Expr::Member { obj, prop, optional, pos } => {
                self.expr(obj)?;
                if *optional {
                    self.short_jump(Op::JumpIfNullish(0))?;
                }
                self.emit(Op::Dup);
                self.mark(*pos);
                self.emit(Op::GetProp(prop.0));
                self.emit(Op::Swap);
            }
            Expr::Index { obj, index, optional, pos } => {
                self.expr(obj)?;
                if *optional {
                    self.short_jump(Op::JumpIfNullish(0))?;
                }
                self.emit(Op::Dup);
                self.expr(index)?;
                self.mark(*pos);
                self.emit(Op::GetElem);
                self.emit(Op::Swap);
            }
            Expr::PrivMember { obj, name, optional } => {
                self.expr(obj)?;
                if *optional {
                    self.short_jump(Op::JumpIfNullish(0))?;
                }
                self.emit(Op::Dup);
                self.load_private(*name)?;
                self.emit(Op::GetPrivate);
                self.emit(Op::Swap);
            }
            Expr::SuperMember(_) | Expr::SuperIndex(_) => {
                self.expr(e)?;
                self.load_this();
            }
            Expr::Ident(name, _) => {
                let (res, withs) = self.resolve(*name);
                if withs.is_empty() {
                    self.load_var(*name);
                    self.emit(Op::Undef);
                } else {
                    let mut patches = Vec::new();
                    for h in withs {
                        patches.push(self.emit(Op::WithGetCall { hops: h, name: name.0, target: 0 }));
                    }
                    match res {
                        Res::Local { hops, slot, bind } => {
                            if matches!(bind, Bind::Var | Bind::FuncName) {
                                self.emit(Op::GetLocal { hops, slot });
                            } else {
                                self.emit(Op::GetLocalChecked { hops, slot, name: name.0 });
                            }
                        }
                        Res::Captured(n) => {
                            self.f().used_parent_cap = true;
                            self.emit(Op::GetCaptured(n.0));
                        }
                        Res::Import(index) => {
                            self.emit(Op::GetImport { module: self.module, index });
                        }
                        Res::Global => {
                            self.emit(Op::GetGlobal(name.0));
                        }
                    }
                    self.emit(Op::Undef);
                    for p in patches {
                        self.patch(p);
                    }
                }
            }
            Expr::Paren(inner) if matches!(**inner, Expr::Member { .. } | Expr::Index { .. } | Expr::PrivMember { .. } | Expr::OptChain(_) | Expr::Paren(_)) => self.callee(inner)?,
            Expr::OptChain(inner) if matches!(**inner, Expr::Member { .. } | Expr::Index { .. } | Expr::PrivMember { .. }) => {
                // `(a?.b)()` / `a?.b` used as a callee of an outer chain: keep `this`.
                self.f().chains.push(Vec::new());
                self.callee(inner)?;
                let shorts = self.f().chains.pop().unwrap_or_default();
                if !shorts.is_empty() {
                    let j = self.emit(Op::Jump(0));
                    for s in shorts {
                        self.patch(s);
                    }
                    self.emit(Op::Undef);
                    self.emit(Op::Undef);
                    self.patch(j);
                }
            }
            _ => {
                self.expr(e)?;
                self.emit(Op::Undef);
            }
        }
        Ok(())
    }

    /// Pushes arguments; returns Some(count) or None if they were packed into an array (spread).
    fn args(&mut self, args: &[Expr]) -> CResult<Option<u32>> {
        if args.iter().any(|a| matches!(a, Expr::Spread(..))) {
            self.emit(Op::NewArray);
            for a in args {
                match a {
                    Expr::Spread(inner, _) => {
                        self.expr(inner)?;
                        self.emit(Op::ArraySpread);
                    }
                    _ => {
                        self.expr(a)?;
                        self.emit(Op::ArrayPush);
                    }
                }
            }
            Ok(None)
        } else {
            for a in args {
                self.expr(a)?;
            }
            Ok(Some(args.len() as u32))
        }
    }

    fn expr_inner(&mut self, e: &Expr) -> CResult<()> {
        match e {
            Expr::Num(n) => self.emit_num(*n),
            Expr::BigInt(b) => {
                let f = self.f();
                f.consts.push(Value::BigInt(std::rc::Rc::new(b.clone())));
                let i = f.consts.len() as u32 - 1;
                self.emit(Op::Const(i));
            }
            Expr::Str(s) => self.emit_str(s),
            Expr::Bool(b) => {
                self.emit(if *b { Op::True } else { Op::False });
            }
            Expr::Null => {
                self.emit(Op::Null);
            }
            Expr::This => self.load_this(),
            Expr::Ident(name, pos) => {
                self.mark(*pos);
                self.load_var(*name);
            }
            Expr::Template { quasis, exprs } => {
                self.emit_str(&quasis[0]);
                for (i, ex) in exprs.iter().enumerate() {
                    self.expr(ex)?;
                    self.emit(Op::ToStr);
                    self.emit(Op::Add);
                    if let Some(q) = quasis.get(i + 1) {
                        if !q.is_empty() {
                            self.emit_str(q);
                            self.emit(Op::Add);
                        }
                    }
                }
            }
            Expr::TaggedTemplate { tag, cooked, raw, exprs, pos } => {
                self.callee(tag)?;
                self.f().templates.push(TemplateSite { cooked: cooked.clone(), raw: raw.clone() });
                let idx = self.f().templates.len() as u32 - 1;
                self.emit(Op::TemplateObject(idx));
                for ex in exprs {
                    self.expr(ex)?;
                }
                self.mark(*pos);
                self.emit(Op::Call(exprs.len() as u32 + 1));
            }
            Expr::Regex(body, flags) => {
                self.f().regexes.push((body.clone(), flags.clone()));
                let idx = self.f().regexes.len() as u32 - 1;
                self.emit(Op::RegExp(idx));
            }
            Expr::Array(items) => {
                self.emit(Op::NewArray);
                for it in items {
                    match it {
                        None => {
                            self.emit(Op::ArrayHole);
                        }
                        Some(Expr::Spread(inner, _)) => {
                            self.expr(inner)?;
                            self.emit(Op::ArraySpread);
                        }
                        Some(ex) => {
                            self.expr(ex)?;
                            self.emit(Op::ArrayPush);
                        }
                    }
                }
            }
            Expr::Object(props) => {
                // Early error (§13.2.5.1): two `__proto__: v` definitions. Checked
                // here rather than in the parser because the same literal is
                // valid as a destructuring assignment target, which never
                // reaches this point.
                let protos = props.iter().filter(|p| matches!((&p.key, &p.kind), (PropName::Static(a), PropKind::Init) if *a == atoms::PROTO)).count();
                if protos > 1 {
                    return self.err("Duplicate __proto__ fields are not allowed in object literals", 0);
                }
                // Fast path: plain object literal with 1..=32 unique non-index non-__proto__
                // static keys — prebuild the final `Shape` so creation is a single opcode.
                let all_plain_unique = !props.is_empty()
                    && props.len() <= 32
                    && props.iter().all(|p| {
                        matches!((&p.key, &p.kind), (PropName::Static(a), PropKind::Init | PropKind::Shorthand) if *a != atoms::PROTO && self.plain_key(*a))
                    })
                    && {
                        let mut uniq = true;
                        'dup: for i in 0..props.len() {
                            if let PropName::Static(ai) = props[i].key {
                                for p in &props[i + 1..] {
                                    if matches!(p.key, PropName::Static(aj) if aj == ai) {
                                        uniq = false;
                                        break 'dup;
                                    }
                                }
                            }
                        }
                        uniq
                    };
                if all_plain_unique {
                    let keys: Vec<crate::value::PropKey> = props
                        .iter()
                        .map(|p| match p.key {
                            PropName::Static(a) => crate::value::PropKey::Atom(a),
                            _ => unreachable!(),
                        })
                        .collect();
                    let shape = crate::heap::Shape::of(&keys);
                    let shape_idx = {
                        let f = self.f();
                        match f.obj_shapes.iter().position(|s| Rc::ptr_eq(s, &shape)) {
                            Some(i) => i as u32,
                            None => {
                                let i = f.obj_shapes.len() as u32;
                                f.obj_shapes.push(shape);
                                i
                            }
                        }
                    };
                    for p in props {
                        if let PropName::Static(a) = &p.key {
                            self.expr_named(&p.value, *a)?;
                        }
                    }
                    self.emit(Op::NewObjectShape(shape_idx));
                    return Ok(());
                }
                // The properties that are plain `key: value` pairs: room for
                // them is reserved when the object is made.
                let plain = props.iter().filter(|p| matches!((&p.key, &p.kind), (PropName::Static(a), PropKind::Init | PropKind::Shorthand) if *a != atoms::PROTO)).count();
                self.emit(if plain > 0 { Op::NewObjectCap(plain as u32) } else { Op::NewObject });
                for p in props {
                    match &p.kind {
                        PropKind::Spread(_) => {
                            self.expr(&p.value)?;
                            self.emit(Op::ObjSpread);
                        }
                        PropKind::Init | PropKind::Shorthand => {
                            if let (PropName::Static(a), PropKind::Init) = (&p.key, &p.kind) {
                                if *a == atoms::PROTO {
                                    self.expr(&p.value)?;
                                    self.emit(Op::SetProtoLit);
                                    continue;
                                }
                            }
                            if let PropName::Static(a) = &p.key {
                                if self.plain_key(*a) {
                                    self.expr_named(&p.value, *a)?;
                                    self.emit(Op::DefFieldKey(a.0));
                                    continue;
                                }
                            }
                            self.push_prop_key(&p.key)?;
                            match &p.key {
                                PropName::Static(a) => self.expr_named(&p.value, *a)?,
                                _ => {
                                    self.expr(&p.value)?;
                                    if is_anon_fn(&p.value) {
                                        self.emit(Op::SetFuncName);
                                    }
                                }
                            }
                            self.emit(Op::DefField);
                        }
                        PropKind::Get | PropKind::Set | PropKind::Method => {
                            self.push_prop_key(&p.key)?;
                            if let Expr::Function(f) = &p.value {
                                self.emit_func_closure(f, None)?;
                            } else {
                                self.expr(&p.value)?;
                            }
                            self.emit(match p.kind {
                                PropKind::Get => Op::DefGetter { enumerable: true },
                                PropKind::Set => Op::DefSetter { enumerable: true },
                                _ => Op::DefMethod { enumerable: true },
                            });
                        }
                        PropKind::CoverInit(_) => return self.err("Invalid shorthand property initializer", 0),
                    }
                }
            }
            Expr::Function(f) => {
                self.emit_func_closure(f, None)?;
            }
            Expr::Class(c) => self.class(c, None)?,
            Expr::Unary(op, arg) => match op {
                UnOp::TypeOf => {
                    let mut inner: &Expr = arg;
                    while let Expr::Paren(i) = inner {
                        inner = i;
                    }
                    if let Expr::Ident(name, _) = inner {
                        let (res, withs) = self.resolve(*name);
                        if matches!(res, Res::Global) && *name != atoms::UNDEFINED {
                            let mut patches = Vec::new();
                            for h in withs {
                                patches.push(self.emit(Op::WithGet { hops: h, name: name.0, target: 0 }));
                            }
                            self.emit(Op::GetGlobalOpt(name.0));
                            for p in patches {
                                self.patch(p);
                            }
                            self.emit(Op::TypeOf);
                            return Ok(());
                        }
                    }
                    self.expr(arg)?;
                    self.emit(Op::TypeOf);
                }
                UnOp::Delete => self.delete(arg)?,
                UnOp::Void => {
                    self.expr(arg)?;
                    self.emit(Op::Pop);
                    self.emit(Op::Undef);
                }
                UnOp::Neg => {
                    if let Expr::Num(n) = &**arg {
                        self.emit_num(-*n);
                    } else {
                        self.expr(arg)?;
                        self.emit(Op::Neg);
                    }
                }
                UnOp::Plus => {
                    self.expr(arg)?;
                    self.emit(Op::Plus);
                }
                UnOp::Not => {
                    self.expr(arg)?;
                    self.emit(Op::Not);
                }
                UnOp::BitNot => {
                    self.expr(arg)?;
                    self.emit(Op::BitNot);
                }
            },
            Expr::Update { inc, prefix, target } => self.update(*inc, *prefix, target)?,
            Expr::Binary(..) => {
                // Left-deep chains are compiled iteratively.
                let mut spine = Vec::new();
                let mut cur = e;
                while let Expr::Binary(op, l, r) = cur {
                    spine.push((*op, r));
                    cur = l;
                }
                self.expr(cur)?;
                for (op, r) in spine.into_iter().rev() {
                    self.expr(r)?;
                    self.emit(Self::binop(op));
                }
            }
            Expr::Logical(op, l, r) => {
                self.expr(l)?;
                let j = self.emit(match op {
                    LogOp::And => Op::JumpIfFalseKeep(0),
                    LogOp::Or => Op::JumpIfTrueKeep(0),
                    LogOp::Nullish => Op::JumpIfNotNullishKeep(0),
                });
                self.expr(r)?;
                self.patch(j);
            }
            Expr::Assign { op, target, value } => self.assign(*op, target, value)?,
            Expr::Cond(t, a, b) => {
                self.expr(t)?;
                let j = self.emit(Op::JumpIfFalse(0));
                self.expr(a)?;
                let j2 = self.emit(Op::Jump(0));
                self.patch(j);
                self.expr(b)?;
                self.patch(j2);
            }
            Expr::Call { callee, args, optional, pos } => {
                self.callee(callee)?;
                if *optional {
                    self.short_jump(Op::JumpIfNullish2(0))?;
                }
                let n = self.args(args)?;
                // Where V8 says the call is: the callee's name for `f()` and
                // `a.f()`, else the argument list.
                self.mark(match &**callee {
                    Expr::Ident(_, p) | Expr::Member { pos: p, .. } => *p,
                    _ => *pos,
                });
                let direct_eval = !*optional && matches!(**callee, Expr::Ident(a, _) if a == atoms::EVAL);
                let name = self.callee_text(callee);
                let at = match n {
                    Some(n) if direct_eval && n < u16::MAX as u32 => match self.eval_scope() {
                        Some(scope) => {
                            let f = self.f();
                            f.eval_scopes.push(Rc::new(scope));
                            let scope = (f.eval_scopes.len() - 1) as u32;
                            self.emit(Op::CallEval { argc: n as u16, scope })
                        }
                        None => self.emit(Op::Call(n)),
                    },
                    None if direct_eval => match self.eval_scope() {
                        Some(scope) => {
                            let f = self.f();
                            f.eval_scopes.push(Rc::new(scope));
                            let scope = (f.eval_scopes.len() - 1) as u32;
                            self.emit(Op::CallEval { argc: u16::MAX, scope })
                        }
                        None => self.emit(Op::CallSpread),
                    },
                    Some(n) => self.emit(Op::Call(n)),
                    None => self.emit(Op::CallSpread),
                };
                // Calls are emitted in order, so the list stays sorted.
                self.f().call_names.push((at as u32, name.into()));
            }
            Expr::New { callee, args, pos } => {
                self.expr(callee)?;
                let n = self.args(args)?;
                self.mark(*pos);
                let name = self.callee_text(callee);
                let at = match n {
                    Some(n) => self.emit(Op::New(n)),
                    None => self.emit(Op::NewSpread),
                };
                if !name.is_empty() {
                    self.f().call_names.push((at as u32, Rc::from(name)));
                }
            }
            Expr::Member { obj, prop, optional, pos } => {
                self.expr(obj)?;
                if *optional {
                    self.short_jump(Op::JumpIfNullish(0))?;
                }
                self.mark(*pos);
                self.emit(Op::GetProp(prop.0));
            }
            Expr::Index { obj, index, optional, pos } => {
                self.expr(obj)?;
                if *optional {
                    self.short_jump(Op::JumpIfNullish(0))?;
                }
                self.expr(index)?;
                self.mark(*pos);
                self.emit(Op::GetElem);
            }
            Expr::PrivMember { obj, name, optional } => {
                self.expr(obj)?;
                if *optional {
                    self.short_jump(Op::JumpIfNullish(0))?;
                }
                self.load_private(*name)?;
                self.emit(Op::GetPrivate);
            }
            Expr::SuperMember(prop) => {
                self.load_home_fn(0)?;
                self.load_this();
                self.emit_atom_str(*prop);
                self.emit(Op::GetSuper);
            }
            Expr::SuperIndex(index) => {
                self.load_home_fn(0)?;
                self.load_this();
                self.expr(index)?;
                self.emit(Op::GetSuper);
            }
            Expr::SuperCall(args, pos) => {
                self.load_home_fn(*pos)?;
                self.load_new_target();
                let n = self.args(args)?;
                self.mark(*pos);
                match n {
                    Some(n) => self.emit(Op::SuperCall(n)),
                    None => self.emit(Op::SuperCallSpread),
                };
                match self.resolve(atoms::THIS).0 {
                    Res::Local { hops, slot, .. } => {
                        self.emit(Op::Dup);
                        self.emit(Op::InitThis { hops, slot });
                        self.emit(Op::Dup);
                        self.load_home_fn(*pos)?;
                        self.emit(Op::InitFields);
                    }
                    Res::Import(_) | Res::Global | Res::Captured(_) => return self.err("'super' keyword unexpected here", *pos),
                }
            }
            Expr::OptChain(inner) => {
                self.f().chains.push(Vec::new());
                self.expr(inner)?;
                let shorts = self.f().chains.pop().unwrap_or_default();
                if !shorts.is_empty() {
                    let j = self.emit(Op::Jump(0));
                    for s in shorts {
                        self.patch(s);
                    }
                    self.emit(Op::Undef);
                    self.patch(j);
                }
            }
            Expr::Seq(items) => {
                if items.is_empty() {
                    self.emit(Op::Undef);
                }
                for (i, it) in items.iter().enumerate() {
                    if i > 0 {
                        self.emit(Op::Pop);
                    }
                    self.expr(it)?;
                }
            }
            Expr::Spread(..) => return self.err("Unexpected token '...'", 0),
            Expr::Yield(arg, delegate) => {
                let is_async = self.f().is_async;
                match arg {
                    Some(a) => self.expr(a)?,
                    None => {
                        self.emit(Op::Undef);
                    }
                }
                if is_async && *delegate {
                    return self.async_delegate();
                }
                let y = if *delegate {
                    self.emit(if is_async { Op::GetAsyncIter } else { Op::GetIter });
                    self.emit(Op::Undef);
                    self.emit(Op::YieldStar(0))
                } else {
                    if is_async {
                        self.emit(Op::Await);
                    }
                    self.emit(Op::Yield(0))
                };
                let over = self.emit(Op::Jump(0));
                self.patch(y);
                if is_async {
                    self.emit(Op::Await);
                }
                self.emit_return()?;
                self.patch(over);
            }
            Expr::Await(arg) => {
                self.expr(arg)?;
                self.emit(Op::Await);
            }
            Expr::NewTarget => self.load_new_target(),
            Expr::Import(spec, options) => {
                self.expr(spec)?;
                if let Some(o) = options {
                    self.expr(o)?;
                    self.emit(Op::Pop);
                }
                self.emit(Op::DynamicImport);
            }
            Expr::ImportSource(spec, options) => {
                self.expr(spec)?;
                if let Some(o) = options {
                    self.expr(o)?;
                    self.emit(Op::Pop);
                }
                self.emit(Op::DynamicImportSource);
            }
            Expr::ImportMeta => {
                self.emit(Op::ImportMeta(self.module));
            }
            Expr::PrivIn(name, obj) => {
                self.load_private(*name)?;
                self.expr(obj)?;
                self.emit(Op::PrivateIn);
            }
            Expr::Paren(inner) => self.expr(inner)?,
        }
        Ok(())
    }

    /// `yield*` in an async generator (§15.5.5): [iterable] -> [value].
    fn async_delegate(&mut self) -> CResult<()> {
        self.emit(Op::GetAsyncIter);
        self.emit(Op::Undef);
        // [rec received]
        let l_next = self.here();
        self.emit(Op::AsyncDelegateCall { mode: 0, target: 0 });
        let l_await = self.here();
        self.emit(Op::Await);
        let done = self.emit(Op::DelegateResult(0));
        let l_yield = self.here();
        let c1 = self.emit(Op::PushCatch(0));
        let y = self.emit(Op::Yield(0));
        self.emit(Op::PopHandler);
        self.emit(Op::Jump(l_next));
        // Resumed with throw(): [rec exc]
        let l_throw = self.here();
        self.patch_to(c1, l_throw);
        let no_throw = self.emit(Op::AsyncDelegateCall { mode: 1, target: 0 });
        self.emit(Op::Jump(l_await));
        self.patch(no_throw);
        self.emit(Op::AsyncIterClose);
        self.emit(Op::Await);
        self.emit(Op::Pop);
        let msg = self.str_const(&JsStr::new("The iterator does not provide a 'throw' method"));
        self.emit(Op::ThrowError { kind: 0, msg });
        // Resumed with return(): [rec value].
        // Note: `c1` (PushCatch(l_throw)) is still on the handler stack because
        // `Op::Yield` jumped straight here without executing `PopHandler`.
        // Keep `c1` active across the resumption `Await` (§27.6.3.7), then pop it
        // so errors from `GetMethod("return")`, `return()`, or `DelegateResult`
        // propagate normally instead of routing to `l_throw`.
        self.patch(y);
        self.emit(Op::Await);
        self.emit(Op::PopHandler);
        let no_return = self.emit(Op::AsyncDelegateCall { mode: 2, target: 0 });
        self.emit(Op::Await);
        let ret_done = self.emit(Op::DelegateResult(0));
        self.emit(Op::Jump(l_yield));
        self.patch(no_return);
        self.emit(Op::Swap);
        self.emit(Op::Pop);
        // §15.5.5 step 7.c.iii.1: Await received.[[Value]] when return is undefined.
        self.emit(Op::Await);
        self.emit_return()?;
        self.patch(ret_done);
        self.emit_return()?;
        self.patch(done);
        Ok(())
    }

    fn delete(&mut self, arg: &Expr) -> CResult<()> {
        match arg {
            Expr::Member { obj, prop, optional, .. } => {
                self.expr(obj)?;
                if *optional {
                    self.short_jump(Op::JumpIfNullish(0))?;
                }
                self.emit(Op::DeleteProp(prop.0));
            }
            Expr::Index { obj, index, optional, .. } => {
                self.expr(obj)?;
                if *optional {
                    self.short_jump(Op::JumpIfNullish(0))?;
                }
                self.expr(index)?;
                self.emit(Op::DeleteElem);
            }
            Expr::OptChain(inner) => {
                self.f().chains.push(Vec::new());
                self.delete(inner)?;
                let shorts = self.f().chains.pop().unwrap_or_default();
                if !shorts.is_empty() {
                    let j = self.emit(Op::Jump(0));
                    for s in shorts {
                        self.patch(s);
                    }
                    self.emit(Op::True);
                    self.patch(j);
                }
            }
            Expr::Paren(inner) => self.delete(inner)?,
            Expr::Ident(name, _) => {
                let (res, withs) = self.resolve(*name);
                let mut patches = Vec::new();
                for h in withs {
                    patches.push(self.emit(Op::WithDelete { hops: h, name: name.0, target: 0 }));
                }
                match res {
                    Res::Local { .. } | Res::Import(_) | Res::Captured(_) => {
                        self.emit(Op::False);
                    }
                    Res::Global => {
                        self.emit(Op::DeleteGlobal(name.0));
                    }
                }
                for p in patches {
                    self.patch(p);
                }
            }
            Expr::SuperMember(_) | Expr::SuperIndex(_) => {
                let i = self.str_const(&JsStr::new("Unsupported reference to 'super'"));
                self.emit(Op::ThrowError { kind: 1, msg: i });
                self.emit(Op::Undef);
            }
            _ => {
                self.expr(arg)?;
                self.emit(Op::Pop);
                self.emit(Op::True);
            }
        }
        Ok(())
    }

    fn update(&mut self, inc: bool, prefix: bool, target: &Expr) -> CResult<()> {
        let op = if inc { Op::Inc } else { Op::Dec };
        match target {
            Expr::Ident(name, _) => {
                let (res, withs) = self.resolve(*name);
                if withs.is_empty() {
                    self.load_res(*name, &res);
                    if prefix {
                        self.emit(op);
                        self.emit(Op::Dup);
                    } else {
                        self.emit(Op::ToNumeric);
                        self.emit(Op::Dup);
                        self.emit(op);
                    }
                    self.store_res(*name, &res);
                } else {
                    self.emit_with_resolve(*name, &withs);
                    self.emit_with_get_ref(*name, &res);
                    if prefix {
                        self.emit(op);
                        self.emit_with_put_ref(*name, &res);
                    } else {
                        self.emit(Op::ToNumeric);
                        self.emit(Op::Swap);
                        self.emit(Op::DupAt(1));
                        self.emit(op);
                        self.emit_with_put_ref(*name, &res);
                        self.emit(Op::Pop);
                    }
                }
            }
            Expr::Member { obj, prop, .. } => {
                self.expr(obj)?;
                self.emit(Op::Dup);
                self.emit(Op::GetProp(prop.0));
                if prefix {
                    self.emit(op);
                    self.emit(Op::SetProp(prop.0));
                } else {
                    self.emit(Op::ToNumeric);
                    self.emit(Op::Swap);
                    self.emit(Op::DupAt(1));
                    self.emit(op);
                    self.emit(Op::SetProp(prop.0));
                    self.emit(Op::Pop);
                }
            }
            Expr::Index { .. } | Expr::PrivMember { .. } => {
                let (get, set) = match target {
                    Expr::Index { obj, index, .. } => {
                        self.expr(obj)?;
                        self.expr(index)?;
                        self.emit(Op::RequireObjCoercibleAt(1));
                        self.emit(Op::ToPropKey);
                        (Op::GetElem, Op::SetElem)
                    }
                    Expr::PrivMember { obj, name, .. } => {
                        self.expr(obj)?;
                        self.load_private(*name)?;
                        (Op::GetPrivate, Op::SetPrivate)
                    }
                    _ => (Op::Nop, Op::Nop),
                };
                self.emit(Op::Dup2);
                self.emit(get);
                if prefix {
                    self.emit(op);
                    self.emit(set);
                } else {
                    self.emit(Op::ToNumeric);
                    self.emit(Op::Rot3);
                    self.emit(Op::DupAt(2));
                    self.emit(op);
                    self.emit(set);
                    self.emit(Op::Pop);
                }
            }
            Expr::SuperMember(_) | Expr::SuperIndex(_) => {
                // fn this key (fn this key GetSuper) op SetSuper
                for _ in 0..2 {
                    self.load_home_fn(0)?;
                    self.load_this();
                    match target {
                        Expr::SuperMember(p) => self.emit_atom_str(*p),
                        Expr::SuperIndex(i) => self.expr(i)?,
                        _ => {}
                    }
                }
                self.emit(Op::GetSuper);
                if prefix {
                    self.emit(op);
                    self.emit(Op::SetSuper);
                } else {
                    self.emit(Op::ToNumeric);
                    self.emit(Op::Dup);
                    self.emit(op);
                    // [fn this key old new] -> set, keep old
                    self.emit(Op::Rot3);
                    self.emit(Op::Rot3);
                    // [fn this old new key] is wrong order; recompute simply:
                    self.emit(Op::Pop);
                    self.emit(Op::Pop);
                    self.emit(Op::Pop);
                    self.emit(Op::Pop);
                    self.emit(Op::Pop);
                    let i = self.str_const(&JsStr::new("Postfix update of a super property is not supported"));
                    self.emit(Op::ThrowError { kind: 0, msg: i });
                    self.emit(Op::Undef);
                }
            }
            Expr::Paren(inner) => self.update(inc, prefix, inner)?,
            Expr::Call { .. } => {
                self.expr(target)?;
                self.emit(Op::Pop);
                let i = self.str_const(&JsStr::new("Invalid left-hand side expression in prefix/postfix operation"));
                self.emit(Op::ThrowError { kind: 1, msg: i });
                self.emit(Op::Undef);
            }
            _ => return self.err("Invalid left-hand side expression in prefix/postfix operation", 0),
        }
        Ok(())
    }

    /// V8's FuncNameInferrer, for stack traces: the anonymous functions in
    /// `value` (through conditionals, logical operators and array
    /// literals) get a name from the target they are assigned to: its chain
    /// of names (`a.b["c"].d` is "a.b.c.d", a computed key "<computed>",
    /// starting over after anything else such as `(0, x).f`), after the
    /// name of an enclosing capitalized function.
    fn infer_names(&mut self, target: &Pattern, value: &Expr) {
        fn chain(c: &Compiler, e: &Expr, out: &mut Vec<String>) {
            match e {
                Expr::Ident(a, _) => out.push(c.interner.atom_string(*a)),
                Expr::Member { obj, prop, .. } => {
                    chain(c, obj, out);
                    if *prop != atoms::PROTOTYPE {
                        out.push(c.interner.atom_string(*prop));
                    }
                }
                Expr::Index { obj, index, .. } => {
                    chain(c, obj, out);
                    out.push(match &**index {
                        Expr::Str(s) => s.to_rust_string(),
                        _ => "<computed>".into(),
                    });
                }
                _ => out.clear(),
            }
        }
        fn targets<'e>(e: &'e Expr, out: &mut Vec<&'e Rc<Func>>) {
            match e {
                Expr::Function(f) if f.name.is_none() => out.push(f),
                Expr::Paren(i) => targets(i, out),
                Expr::Logical(_, a, b) => {
                    targets(a, out);
                    targets(b, out);
                }
                Expr::Cond(_, a, b) => {
                    targets(a, out);
                    targets(b, out);
                }
                Expr::Array(items) => items.iter().flatten().for_each(|i| targets(i, out)),
                _ => {}
            }
        }
        let mut funcs = Vec::new();
        targets(value, &mut funcs);
        if funcs.is_empty() {
            return;
        }
        let mut names = Vec::new();
        match target {
            Pattern::Ident(a, _) => names.push(self.interner.atom_string(*a)),
            Pattern::Expr(e) => chain(self, e, &mut names),
            _ => return,
        }
        if names.is_empty() {
            return;
        }
        if let Some(p) = self.fns.last().and_then(|f| f.infer_prefix.clone()) {
            names.insert(0, p.to_string());
        }
        let name: Rc<str> = Rc::from(names.join("."));
        for f in funcs {
            self.inferred.insert(Rc::as_ptr(f), name.clone());
        }
    }

    fn assign_ident(&mut self, op: AssignOp, name: Atom, pos: u32, value: &Expr, infer_name: bool) -> CResult<()> {
        let log_jump = |l: LogOp| match l {
            LogOp::And => Op::JumpIfFalseKeep(0),
            LogOp::Or => Op::JumpIfTrueKeep(0),
            LogOp::Nullish => Op::JumpIfNotNullishKeep(0),
        };
        self.mark(pos);
        let (res, withs) = self.resolve(name);
        if withs.is_empty() {
            match op {
                AssignOp::Assign => {
                    let check_global = self.f().strict
                        && matches!(res, Res::Global)
                        && !matches!(value, Expr::Num(_) | Expr::Str(_) | Expr::Bool(_) | Expr::Null | Expr::BigInt(_));
                    if check_global {
                        self.emit(Op::WithResolve { hops: u16::MAX, name: name.0, target: 0 });
                        if infer_name {
                            self.expr_named(value, name)?;
                        } else {
                            self.expr(value)?;
                        }
                        self.emit_with_put_ref(name, &res);
                    } else {
                        if infer_name {
                            self.expr_named(value, name)?;
                        } else {
                            self.expr(value)?;
                        }
                        self.emit(Op::Dup);
                        self.store_res(name, &res);
                    }
                }
                AssignOp::Bin(b) => {
                    self.load_res(name, &res);
                    self.expr(value)?;
                    self.emit(Self::binop(b));
                    self.emit(Op::Dup);
                    self.store_res(name, &res);
                }
                AssignOp::Log(l) => {
                    self.load_res(name, &res);
                    let j = self.emit(log_jump(l));
                    if infer_name {
                        self.expr_named(value, name)?;
                    } else {
                        self.expr(value)?;
                    }
                    self.emit(Op::Dup);
                    self.store_res(name, &res);
                    self.patch(j);
                }
            }
        } else {
            self.emit_with_resolve(name, &withs);
            match op {
                AssignOp::Assign => {
                    if infer_name {
                        self.expr_named(value, name)?;
                    } else {
                        self.expr(value)?;
                    }
                    self.emit_with_put_ref(name, &res);
                }
                AssignOp::Bin(b) => {
                    self.emit_with_get_ref(name, &res);
                    self.expr(value)?;
                    self.emit(Self::binop(b));
                    self.emit_with_put_ref(name, &res);
                }
                AssignOp::Log(l) => {
                    self.emit_with_get_ref(name, &res);
                    let j = self.emit(log_jump(l));
                    if infer_name {
                        self.expr_named(value, name)?;
                    } else {
                        self.expr(value)?;
                    }
                    self.emit_with_put_ref(name, &res);
                    let end = self.emit(Op::Jump(0));
                    self.patch(j);
                    self.emit(Op::Swap);
                    self.emit(Op::Pop);
                    self.patch(end);
                }
            }
        }
        Ok(())
    }

    fn assign(&mut self, op: AssignOp, target: &Pattern, value: &Expr) -> CResult<()> {
        if op == AssignOp::Assign {
            self.infer_names(target, value);
        }
        let log_jump = |l: LogOp| match l {
            LogOp::And => Op::JumpIfFalseKeep(0),
            LogOp::Or => Op::JumpIfTrueKeep(0),
            LogOp::Nullish => Op::JumpIfNotNullishKeep(0),
        };
        match target {
            Pattern::Ident(name, pos) => {
                return self.assign_ident(op, *name, *pos, value, true);
            }
            Pattern::Expr(e) => {
                let mut e: &Expr = e;
                let mut parens = false;
                while let Expr::Paren(inner) = e {
                    parens = true;
                    e = inner;
                }
                match e {
                    Expr::Ident(name, pos) => {
                        return self.assign_ident(op, *name, *pos, value, !parens);
                    }
                    Expr::Member { obj, prop, pos, .. } => {
                        self.expr(obj)?;
                        match op {
                            AssignOp::Assign => {
                                self.expr(value)?;
                                self.mark(*pos);
                                self.emit(Op::SetProp(prop.0));
                            }
                            AssignOp::Bin(b) => {
                                self.emit(Op::Dup);
                                self.emit(Op::GetProp(prop.0));
                                self.expr(value)?;
                                self.emit(Self::binop(b));
                                self.emit(Op::SetProp(prop.0));
                            }
                            AssignOp::Log(l) => {
                                self.emit(Op::Dup);
                                self.emit(Op::GetProp(prop.0));
                                let j = self.emit(log_jump(l));
                                self.expr(value)?;
                                self.emit(Op::SetProp(prop.0));
                                let end = self.emit(Op::Jump(0));
                                self.patch(j);
                                self.emit(Op::Swap);
                                self.emit(Op::Pop);
                                self.patch(end);
                            }
                        }
                    }
                    Expr::Index { .. } | Expr::PrivMember { .. } => {
                        let (get, set) = match e {
                            Expr::Index { obj, index, .. } => {
                                self.expr(obj)?;
                                self.expr(index)?;
                                if op != AssignOp::Assign {
                                    self.emit(Op::RequireObjCoercibleAt(1));
                                    self.emit(Op::ToPropKey);
                                }
                                (Op::GetElem, Op::SetElem)
                            }
                            Expr::PrivMember { obj, name, .. } => {
                                self.expr(obj)?;
                                self.load_private(*name)?;
                                (Op::GetPrivate, Op::SetPrivate)
                            }
                            _ => (Op::Nop, Op::Nop),
                        };
                        match op {
                            AssignOp::Assign => {
                                self.expr(value)?;
                                self.emit(set);
                            }
                            AssignOp::Bin(b) => {
                                self.emit(Op::Dup2);
                                self.emit(get);
                                self.expr(value)?;
                                self.emit(Self::binop(b));
                                self.emit(set);
                            }
                            AssignOp::Log(l) => {
                                self.emit(Op::Dup2);
                                self.emit(get);
                                let j = self.emit(log_jump(l));
                                self.expr(value)?;
                                self.emit(set);
                                let end = self.emit(Op::Jump(0));
                                self.patch(j);
                                self.emit(Op::Swap);
                                self.emit(Op::Pop);
                                self.emit(Op::Swap);
                                self.emit(Op::Pop);
                                self.patch(end);
                            }
                        }
                    }
                    Expr::SuperMember(_) | Expr::SuperIndex(_) => {
                        let reps = if op == AssignOp::Assign { 1 } else { 2 };
                        for _ in 0..reps {
                            self.load_home_fn(0)?;
                            self.load_this();
                            match e {
                                Expr::SuperMember(p) => self.emit_atom_str(*p),
                                Expr::SuperIndex(i) => self.expr(i)?,
                                _ => {}
                            }
                        }
                        match op {
                            AssignOp::Assign => {
                                self.expr(value)?;
                            }
                            AssignOp::Bin(b) => {
                                self.emit(Op::GetSuper);
                                self.expr(value)?;
                                self.emit(Self::binop(b));
                            }
                            AssignOp::Log(_) => {
                                // Approximation: always assigns.
                                self.emit(Op::GetSuper);
                                self.emit(Op::Pop);
                                self.expr(value)?;
                            }
                        }
                        self.emit(Op::SetSuper);
                    }
                    Expr::Call { .. } => {
                        self.expr(e)?;
                        self.emit(Op::Pop);
                        let i = self.str_const(&JsStr::new("Invalid left-hand side in assignment"));
                        self.emit(Op::ThrowError { kind: 1, msg: i });
                        self.emit(Op::Undef);
                    }
                    _ => return self.err("Invalid left-hand side in assignment", 0),
                }
            }
            Pattern::Array { .. } | Pattern::Object { .. } => {
                self.expr(value)?;
                self.emit(Op::Dup);
                self.f().ctl.push(Ctl::Temp(1));
                self.bind(target, Mode::Assign)?;
                self.f().ctl.pop();
            }
        }
        Ok(())
    }
}

fn bind_code(b: Bind) -> u8 {
    match b {
        Bind::Var => 0,
        Bind::Let => 1,
        Bind::Const => 2,
        Bind::FuncName => 3,
        Bind::SimpleCatch => 4,
    }
}

fn bind_from_code(c: u8) -> Bind {
    match c {
        1 => Bind::Let,
        2 => Bind::Const,
        3 => Bind::FuncName,
        4 => Bind::SimpleCatch,
        _ => Bind::Var,
    }
}

/// Code run by a direct `eval` (§19.2.1.1 PerformEval & §19.2.1.3 EvalDeclarationInstantiation):
/// an arrow-like function closed over the caller's environment, whose free names resolve
/// against `scope` (the caller's environments, by slot / dynamic eval_vars / with) and
/// then the global object. It returns the completion value.
pub fn compile_direct_eval(prog: &Program, source: Rc<Source>, interner: &mut Interner, scope: &EvalScope) -> CResult<Rc<FuncProto>> {
    let mut c = Compiler { interner, source, fns: Vec::new(), depth: 0, module: 0, inferred: HashMap::new() };
    // The caller's environments, outermost first, as one function's scopes.
    let caller_kind = if scope.allow_super_call {
        FuncKind::DerivedCtor
    } else if scope.allow_super_prop {
        FuncKind::Method
    } else {
        FuncKind::Normal
    };
    c.push_fn(caller_kind, false, false, scope.strict, true);
    c.f().is_script = !scope.in_function;
    c.f().is_field_init = scope.in_field_init;
    c.f().scopes.clear();
    for level in scope.levels.iter().rev() {
        match level {
            EvalLevel::With => c.f().scopes.push(Scope::new(true, None)),
            EvalLevel::Env(vars, has_eval_vars) => {
                let mut sc = Scope::new(false, None);
                sc.has_eval_vars = *has_eval_vars;
                for &(name, slot, bind) in vars {
                    sc.push((name, slot, bind_from_code(bind)));
                }
                c.f().scopes.push(sc);
            }
        }
    }
    let strict = scope.strict || prog.strict;
    c.push_fn(FuncKind::Arrow, false, false, strict, true);
    c.f().completion = true;
    c.f().is_sloppy_eval = !strict;
    c.f().in_param_expr = !strict && scope.in_param_expr;
    c.f().direct_eval_var_env = if strict { None } else { scope.var_env_level };
    let mut vars = Vec::new();
    collect_vars(&prog.body, &mut vars, true, false);
    let mut fnames = Vec::new();
    for s in &prog.body {
        if let Some(f) = as_func_decl(s) {
            if let Some(n) = f.name {
                if !fnames.contains(&n) {
                    fnames.push(n);
                }
            }
        }
    }
    let lex = lexical_decls(&prog.body, true);
    for (n, b) in &lex {
        if vars.contains(n) || fnames.contains(n) {
            return Err(SyntaxError { msg: format!("Identifier '{}' has already been declared", c.interner.atom_string(*n)), pos: 0 });
        }
        c.declare(*n, *b, 0)?;
    }
    if strict {
        for v in &vars {
            c.declare(*v, Bind::Var, 0)?;
        }
        for n in &fnames {
            c.declare(*n, Bind::Var, 0)?;
        }
        c.hoist_functions(&prog.body)?;
    } else {
        // ECMA-262 §19.2.1.3 EvalDeclarationInstantiation step 5:
        // Check intervening declarative environments between lexEnv and varEnv.
        let var_env_idx = scope.var_env_level.map(|v| v as usize).unwrap_or(scope.levels.len());
        for level in scope.levels.iter().take(var_env_idx) {
            if let EvalLevel::Env(evars, _) = level {
                for &(name, _, bind) in evars {
                    let is_fn = fnames.contains(&name);
                    if is_fn || vars.contains(&name) {
                        // Annex B.3.5: simple `catch (e)` does not conflict with `var e` or `function e`.
                        if bind_from_code(bind) == Bind::SimpleCatch {
                            continue;
                        }
                        return Err(SyntaxError { msg: format!("Identifier '{}' has already been declared", c.interner.atom_string(name)), pos: 0 });
                    }
                }
            }
        }
        // ECMA-262 §10.2.11 step 29: top-level lexical declarations in a sloppy
        // function live in a distinct lexEnv above varEnv, so direct eval `var` /
        // `function` declarations cannot shadow them.
        if let Some(vl) = scope.var_env_level {
            if let Some(EvalLevel::Env(evars, _)) = scope.levels.get(vl as usize) {
                for &(name, _, bind) in evars {
                    if matches!(bind_from_code(bind), Bind::Let | Bind::Const) && (fnames.contains(&name) || vars.contains(&name)) {
                        return Err(SyntaxError { msg: format!("Identifier '{}' has already been declared", c.interner.atom_string(name)), pos: 0 });
                    }
                }
            }
        }
        // Parameter expression eval (§10.2.11 / §19.2.1.3): cannot declare a var/function
        // colliding with any parameter or implicit `arguments` binding.
        if scope.in_param_expr {
            if let Some(vl) = scope.var_env_level {
                if let Some(EvalLevel::Env(evars, _)) = scope.levels.get(vl as usize) {
                    for &(name, _, _) in evars {
                        if fnames.contains(&name) || vars.contains(&name) {
                            return Err(SyntaxError { msg: format!("Identifier '{}' has already been declared", c.interner.atom_string(name)), pos: 0 });
                        }
                    }
                }
            }
        }
        // Annex B.3.3.3: block-level function declarations in sloppy direct eval.
        let mut outer: Vec<Atom> = lex.iter().map(|(n, _)| *n).collect();
        let lex_limit = scope.var_env_level.map(|v| v as usize + 1).unwrap_or(scope.levels.len());
        for level in scope.levels.iter().take(lex_limit) {
            if let EvalLevel::Env(evars, _) = level {
                for &(name, _, bind) in evars {
                    if bind_from_code(bind) != Bind::Var && !outer.contains(&name) {
                        outer.push(name);
                    }
                }
            }
        }
        let annex = annex_b_fns(&prog.body, &outer);
        c.f().annex_b = annex.iter().map(|(p, _)| *p).collect();

        if let Some(vl) = scope.var_env_level {
            let hops = vl + 1;
            let static_slot = |n: Atom| -> Option<u16> {
                match scope.levels.get(vl as usize) {
                    Some(EvalLevel::Env(evars, _)) => evars.iter().find(|&&(name, _, _)| name == n).map(|&(_, slot, _)| slot),
                    _ => None,
                }
            };
            let mut declared = Vec::new();
            for v in &vars {
                if !fnames.contains(v) && !declared.contains(v) && static_slot(*v).is_none() {
                    declared.push(*v);
                    c.emit(Op::DeclEvalVar { hops, name: v.0 });
                }
            }
            for (_, n) in &annex {
                if !vars.contains(n) && !fnames.contains(n) && !declared.contains(n) && static_slot(*n).is_none() {
                    declared.push(*n);
                    c.emit(Op::DeclEvalVar { hops, name: n.0 });
                }
            }
            for s in &prog.body {
                if let Some(f) = as_func_decl(s) {
                    if let Some(name) = f.name {
                        let idx = c.function(f, None)?;
                        c.emit(Op::Closure(idx));
                        if let Some(slot) = static_slot(name) {
                            c.emit(Op::SetLocal { hops, slot });
                        } else {
                            c.emit(Op::InitEvalVar { hops, name: name.0 });
                        }
                    }
                }
            }
        } else {
            // Sloppy direct eval whose varEnv is the Global Environment Record.
            c.f().eval_code = true;
            for v in &vars {
                if !c.f().global_vars.contains(v) && !fnames.contains(v) {
                    c.f().global_vars.push(*v);
                }
            }
            c.f().global_fns = fnames.clone();
            for (_, n) in &annex {
                if !vars.contains(n) && !fnames.contains(n) && !c.f().global_annex_b.contains(n) {
                    c.f().global_annex_b.push(*n);
                }
            }
            c.emit(Op::DeclGlobals);
            for s in &prog.body {
                if let Some(f) = as_func_decl(s) {
                    if let Some(name) = f.name {
                        let idx = c.function(f, None)?;
                        c.emit(Op::Closure(idx));
                        c.emit(Op::DefGlobalFunc(name.0));
                    }
                }
            }
        }
    }
    c.stmts(&prog.body)?;
    c.emit(Op::ReturnRet);
    let end = c.source.text.len() as u32;
    Ok(Rc::new(c.pop_fn(atoms::EVAL, 0, 0, end)))
}

fn clone_proto(p: &FuncProto) -> FuncProto {
    FuncProto {
        ops: p.ops.clone(),
        param_slots: p.param_slots.clone(),
        entry_pc: p.entry_pc,
        needs_args: p.needs_args,
        env_local: p.env_local,
        ics: p.ics.iter().map(|ic| crate::bytecode::PropIc::new(ic.name)).collect(),
        aux: p.aux.clone(),
        consts: p.consts.clone(),
        funcs: p.funcs.clone(),
        obj_shapes: p.obj_shapes.clone(),
        templates: p.templates.iter().map(|t| TemplateSite { cooked: t.cooked.clone(), raw: t.raw.clone() }).collect(),
        regexes: p.regexes.clone(),
        name: p.name,
        nslots: p.nslots,
        nregs: p.nregs,
        no_env: p.no_env,
        length: p.length,
        kind: p.kind,
        strict: p.strict,
        is_async: p.is_async,
        is_generator: p.is_generator,
        source: p.source.clone(),
        src_start: p.src_start,
        src_end: p.src_end,
        lines: p.lines.clone(),
        local_names: p.local_names.clone(),
        global_vars: p.global_vars.clone(),
        global_lex: p.global_lex.clone(),
        arg_map: p.arg_map.clone(),
        global_fns: p.global_fns.clone(),
        global_annex_b: p.global_annex_b.clone(),
        eval_code: p.eval_code,
        eval_scopes: p.eval_scopes.clone(),
        call_names: p.call_names.clone(),
        inferred_name: p.inferred_name.clone(),
        hotness: std::cell::Cell::new(0),
        upval_fast: p.upval_fast,
        fast_reg_call: p.fast_reg_call,
        #[cfg(target_arch = "x86_64")]
        jit: std::cell::RefCell::new(crate::jit::JitState::Uncompiled),
    }
}

/// Returns `true` iff `name` (the single `let` binding of a `for` loop) is never
/// mutated inside `body` or any closure in `body`, never captured from `init`/`test`/`update`,
/// never shadowed, never captured across >1 nested function boundary, and free of `with`/`eval`.
/// When true, `name` can stay in a frame register with `Op::ClosureCap` (zero `Env`/`CopyEnv`).
fn can_capture_by_val(
    name: Atom,
    init_expr: Option<&Expr>,
    test: Option<&Expr>,
    update: Option<&Expr>,
    body: &Stmt,
) -> bool {
    if init_expr.is_some_and(|e| !expr_no_closure(e))
        || test.is_some_and(|e| !expr_no_closure(e))
        || update.is_some_and(|e| !expr_no_closure(e))
    {
        return false;
    }
    check_cap_stmt(body, name, false)
}

fn is_ident_named(e: &Expr, name: Atom) -> bool {
    match e {
        Expr::Ident(a, _) => *a == name,
        Expr::Paren(inner) => is_ident_named(inner, name),
        _ => false,
    }
}

fn expr_no_closure(e: &Expr) -> bool {
    match e {
        Expr::Num(_)
        | Expr::BigInt(_)
        | Expr::Str(_)
        | Expr::Bool(_)
        | Expr::Null
        | Expr::This
        | Expr::Ident(_, _)
        | Expr::Regex(_, _)
        | Expr::SuperMember(_)
        | Expr::NewTarget
        | Expr::ImportMeta => true,
        Expr::Function(_) | Expr::Class(_) => false,
        Expr::Template { exprs, .. } | Expr::Seq(exprs) | Expr::SuperCall(exprs, _) => {
            exprs.iter().all(expr_no_closure)
        }
        Expr::TaggedTemplate { tag, exprs, .. } => expr_no_closure(tag) && exprs.iter().all(expr_no_closure),
        Expr::Array(elems) => elems.iter().all(|o| o.as_ref().is_none_or(expr_no_closure)),
        Expr::Object(props) => props.iter().all(|p| {
            let key_ok = match &p.key {
                PropName::Static(_) | PropName::Private(_) => true,
                PropName::Computed(ke) => expr_no_closure(ke),
            };
            let kind_ok = match &p.kind {
                PropKind::CoverInit(ce) => expr_no_closure(ce),
                _ => true,
            };
            key_ok && kind_ok && expr_no_closure(&p.value)
        }),
        Expr::Unary(_, a)
        | Expr::Update { target: a, .. }
        | Expr::Member { obj: a, .. }
        | Expr::PrivMember { obj: a, .. }
        | Expr::SuperIndex(a)
        | Expr::OptChain(a)
        | Expr::Spread(a, _)
        | Expr::Await(a)
        | Expr::PrivIn(_, a)
        | Expr::Paren(a) => expr_no_closure(a),
        Expr::Yield(a, _) => a.as_deref().is_none_or(expr_no_closure),
        Expr::Binary(_, a, b) | Expr::Logical(_, a, b) | Expr::Index { obj: a, index: b, .. } => {
            expr_no_closure(a) && expr_no_closure(b)
        }
        Expr::Import(a, b) | Expr::ImportSource(a, b) => expr_no_closure(a) && b.as_deref().is_none_or(expr_no_closure),
        Expr::Cond(a, b, c) => expr_no_closure(a) && expr_no_closure(b) && expr_no_closure(c),
        Expr::Assign { target, value, .. } => pat_no_closure(target) && expr_no_closure(value),
        Expr::Call { callee, args, .. } => {
            !is_ident_named(callee, atoms::EVAL) && expr_no_closure(callee) && args.iter().all(expr_no_closure)
        }
        Expr::New { callee, args, .. } => expr_no_closure(callee) && args.iter().all(expr_no_closure),
    }
}

fn pat_no_closure(p: &Pattern) -> bool {
    match p {
        Pattern::Ident(_, _) => true,
        Pattern::Expr(e) => expr_no_closure(e),
        Pattern::Array { elems, rest } => {
            elems.iter().all(|o| {
                o.as_ref().is_none_or(|pe| pat_no_closure(&pe.target) && pe.default.as_ref().is_none_or(expr_no_closure))
            }) && rest.as_deref().is_none_or(pat_no_closure)
        }
        Pattern::Object { props, rest } => {
            props.iter().all(|pp| {
                let k_ok = match &pp.key {
                    PropName::Computed(e) => expr_no_closure(e),
                    _ => true,
                };
                k_ok && pat_no_closure(&pp.target) && pp.default.as_ref().is_none_or(expr_no_closure)
            }) && rest.as_deref().is_none_or(pat_no_closure)
        }
    }
}

fn check_cap_pat(p: &Pattern, name: Atom, in_fn: bool) -> bool {
    match p {
        Pattern::Ident(a, _) => *a != name,
        Pattern::Expr(e) => !is_ident_named(e, name) && check_cap_expr(e, name, in_fn),
        Pattern::Array { elems, rest } => {
            elems.iter().all(|o| {
                o.as_ref().is_none_or(|pe| {
                    check_cap_pat(&pe.target, name, in_fn)
                        && pe.default.as_ref().is_none_or(|d| check_cap_expr(d, name, in_fn))
                })
            }) && rest.as_deref().is_none_or(|r| check_cap_pat(r, name, in_fn))
        }
        Pattern::Object { props, rest } => {
            props.iter().all(|pp| {
                let k_ok = match &pp.key {
                    PropName::Computed(e) => check_cap_expr(e, name, in_fn),
                    _ => true,
                };
                k_ok
                    && check_cap_pat(&pp.target, name, in_fn)
                    && pp.default.as_ref().is_none_or(|d| check_cap_expr(d, name, in_fn))
            }) && rest.as_deref().is_none_or(|r| check_cap_pat(r, name, in_fn))
        }
    }
}

fn check_cap_stmt(s: &Stmt, name: Atom, in_fn: bool) -> bool {
    match s {
        Stmt::Empty | Stmt::Debugger(_) | Stmt::Break(_, _) | Stmt::Continue(_, _) => true,
        Stmt::With(_, _)
        | Stmt::Class(_)
        | Stmt::Func(_)
        | Stmt::ExportDefault(_, _)
        | Stmt::ExportDefaultFunc(_) => false,
        Stmt::Expr(e, _) | Stmt::Throw(e, _) => check_cap_expr(e, name, in_fn),
        Stmt::Return(e, _) => e.as_ref().is_none_or(|e| check_cap_expr(e, name, in_fn)),
        Stmt::VarDecl(_, decls, _) | Stmt::Using(_, decls, _) => decls.iter().all(|(p, init)| {
            check_cap_pat(p, name, in_fn) && init.as_ref().is_none_or(|e| check_cap_expr(e, name, in_fn))
        }),
        Stmt::If(t, a, b) => {
            check_cap_expr(t, name, in_fn)
                && check_cap_stmt(a, name, in_fn)
                && b.as_deref().is_none_or(|b| check_cap_stmt(b, name, in_fn))
        }
        Stmt::Block(ss) => ss.iter().all(|s| check_cap_stmt(s, name, in_fn)),
        Stmt::While(t, b) | Stmt::DoWhile(b, t) => {
            check_cap_expr(t, name, in_fn) && check_cap_stmt(b, name, in_fn)
        }
        Stmt::For { init, test, update, body } => {
            let init_ok = match init {
                None => true,
                Some(ForInit::Expr(e)) => check_cap_expr(e, name, in_fn),
                Some(ForInit::Decl(_, decls)) => decls.iter().all(|(p, init)| {
                    check_cap_pat(p, name, in_fn) && init.as_ref().is_none_or(|e| check_cap_expr(e, name, in_fn))
                }),
            };
            init_ok
                && test.as_ref().is_none_or(|e| check_cap_expr(e, name, in_fn))
                && update.as_ref().is_none_or(|e| check_cap_expr(e, name, in_fn))
                && check_cap_stmt(body, name, in_fn)
        }
        Stmt::ForIn { left, init, right, body } => {
            let left_ok = match left {
                ForLeft::Decl(_, p) | ForLeft::Pat(p) => check_cap_pat(p, name, in_fn),
            };
            left_ok
                && init.as_ref().is_none_or(|e| check_cap_expr(e, name, in_fn))
                && check_cap_expr(right, name, in_fn)
                && check_cap_stmt(body, name, in_fn)
        }
        Stmt::ForOf { left, right, body, .. } => {
            let left_ok = match left {
                ForLeft::Decl(_, p) | ForLeft::Pat(p) => check_cap_pat(p, name, in_fn),
            };
            left_ok && check_cap_expr(right, name, in_fn) && check_cap_stmt(body, name, in_fn)
        }
        Stmt::Try { block, param, handler, finalizer } => {
            block.iter().all(|s| check_cap_stmt(s, name, in_fn))
                && param.as_ref().is_none_or(|p| check_cap_pat(p, name, in_fn))
                && handler.as_ref().is_none_or(|h| h.iter().all(|s| check_cap_stmt(s, name, in_fn)))
                && finalizer.as_ref().is_none_or(|f| f.iter().all(|s| check_cap_stmt(s, name, in_fn)))
        }
        Stmt::Switch(e, cases) => {
            check_cap_expr(e, name, in_fn)
                && cases.iter().all(|c| {
                    c.test.as_ref().is_none_or(|t| check_cap_expr(t, name, in_fn))
                        && c.body.iter().all(|s| check_cap_stmt(s, name, in_fn))
                })
        }
        Stmt::Labeled(_, b) => check_cap_stmt(b, name, in_fn),
    }
}

fn check_cap_expr(e: &Expr, name: Atom, in_fn: bool) -> bool {
    match e {
        Expr::Num(_)
        | Expr::BigInt(_)
        | Expr::Str(_)
        | Expr::Bool(_)
        | Expr::Null
        | Expr::This
        | Expr::Ident(_, _)
        | Expr::Regex(_, _)
        | Expr::SuperMember(_)
        | Expr::NewTarget
        | Expr::ImportMeta => true,
        Expr::Class(_) => false,
        Expr::Function(f) => {
            if in_fn || f.has_direct_eval || f.has_closures || f.name == Some(name) {
                return false;
            }
            for p in &f.params {
                if !check_cap_pat(&p.target, name, true)
                    || p.default.as_ref().is_some_and(|d| !check_cap_expr(d, name, true))
                {
                    return false;
                }
            }
            if let Some(r) = &f.rest {
                if !check_cap_pat(r, name, true) {
                    return false;
                }
            }
            f.body.iter().all(|s| check_cap_stmt(s, name, true))
        }
        Expr::Template { exprs, .. } | Expr::Seq(exprs) | Expr::SuperCall(exprs, _) => {
            exprs.iter().all(|x| check_cap_expr(x, name, in_fn))
        }
        Expr::TaggedTemplate { tag, exprs, .. } => {
            check_cap_expr(tag, name, in_fn) && exprs.iter().all(|x| check_cap_expr(x, name, in_fn))
        }
        Expr::Array(elems) => elems.iter().all(|o| o.as_ref().is_none_or(|x| check_cap_expr(x, name, in_fn))),
        Expr::Object(props) => props.iter().all(|p| {
            let key_ok = match &p.key {
                PropName::Static(_) | PropName::Private(_) => true,
                PropName::Computed(ke) => check_cap_expr(ke, name, in_fn),
            };
            let kind_ok = match &p.kind {
                PropKind::CoverInit(ce) => check_cap_expr(ce, name, in_fn),
                _ => true,
            };
            key_ok && kind_ok && check_cap_expr(&p.value, name, in_fn)
        }),
        Expr::Unary(_, a)
        | Expr::Member { obj: a, .. }
        | Expr::PrivMember { obj: a, .. }
        | Expr::SuperIndex(a)
        | Expr::OptChain(a)
        | Expr::Spread(a, _)
        | Expr::Await(a)
        | Expr::PrivIn(_, a)
        | Expr::Paren(a) => check_cap_expr(a, name, in_fn),
        Expr::Update { target, .. } => !is_ident_named(target, name) && check_cap_expr(target, name, in_fn),
        Expr::Yield(a, _) => a.as_deref().is_none_or(|x| check_cap_expr(x, name, in_fn)),
        Expr::Binary(_, a, b) | Expr::Logical(_, a, b) | Expr::Index { obj: a, index: b, .. } => {
            check_cap_expr(a, name, in_fn) && check_cap_expr(b, name, in_fn)
        }
        Expr::Import(a, b) | Expr::ImportSource(a, b) => {
            check_cap_expr(a, name, in_fn) && b.as_deref().is_none_or(|x| check_cap_expr(x, name, in_fn))
        }
        Expr::Cond(a, b, c) => {
            check_cap_expr(a, name, in_fn)
                && check_cap_expr(b, name, in_fn)
                && check_cap_expr(c, name, in_fn)
        }
        Expr::Assign { target, value, .. } => {
            check_cap_pat(target, name, in_fn) && check_cap_expr(value, name, in_fn)
        }
        Expr::Call { callee, args, .. } => {
            !is_ident_named(callee, atoms::EVAL)
                && check_cap_expr(callee, name, in_fn)
                && args.iter().all(|x| check_cap_expr(x, name, in_fn))
        }
        Expr::New { callee, args, .. } => {
            check_cap_expr(callee, name, in_fn) && args.iter().all(|x| check_cap_expr(x, name, in_fn))
        }
    }
}
