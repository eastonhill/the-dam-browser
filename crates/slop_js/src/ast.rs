//! Abstract syntax tree.

use crate::value::{Atom, JsStr};
use std::rc::Rc;

/// Source offset in UTF-16 code units.
pub type Pos = u32;

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum UnOp {
    Neg,
    Plus,
    Not,
    BitNot,
    TypeOf,
    Void,
    Delete,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Exp,
    Shl,
    Shr,
    UShr,
    BitAnd,
    BitOr,
    BitXor,
    Eq,
    Ne,
    StrictEq,
    StrictNe,
    Lt,
    Gt,
    Le,
    Ge,
    In,
    InstanceOf,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum LogOp {
    And,
    Or,
    Nullish,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum AssignOp {
    Assign,
    Bin(BinOp),
    Log(LogOp),
}

#[derive(Debug)]
pub enum PropName {
    /// Identifier, string or numeric literal key (already converted to its string form).
    Static(Atom),
    Computed(Box<Expr>),
    Private(Atom),
}

#[derive(Debug)]
pub enum PropKind {
    Init,
    Shorthand,
    Get,
    Set,
    Method,
    /// `...expr`; `true` if followed by a comma (disallowed in assignment patterns).
    Spread(bool),
    /// `{a = 1}`: only valid when reinterpreted as a pattern.
    CoverInit(Box<Expr>),
}

#[derive(Debug)]
pub struct Prop {
    pub key: PropName,
    pub value: Expr,
    pub kind: PropKind,
}

#[derive(Debug)]
pub enum Expr {
    Num(f64),
    BigInt(crate::bigint::BigInt),
    Str(JsStr),
    Bool(bool),
    Null,
    This,
    Ident(Atom, Pos),
    Template { quasis: Vec<JsStr>, exprs: Vec<Expr> },
    TaggedTemplate { tag: Box<Expr>, cooked: Vec<Option<JsStr>>, raw: Vec<JsStr>, exprs: Vec<Expr>, pos: Pos },
    Regex(JsStr, JsStr),
    /// `None` is a hole; spreads are `Expr::Spread`.
    Array(Vec<Option<Expr>>),
    Object(Vec<Prop>),
    Function(Rc<Func>),
    Class(Box<Class>),
    Unary(UnOp, Box<Expr>),
    Update { inc: bool, prefix: bool, target: Box<Expr> },
    Binary(BinOp, Box<Expr>, Box<Expr>),
    Logical(LogOp, Box<Expr>, Box<Expr>),
    Assign { op: AssignOp, target: Box<Pattern>, value: Box<Expr> },
    Cond(Box<Expr>, Box<Expr>, Box<Expr>),
    Call { callee: Box<Expr>, args: Vec<Expr>, optional: bool, pos: Pos },
    New { callee: Box<Expr>, args: Vec<Expr>, pos: Pos },
    Member { obj: Box<Expr>, prop: Atom, optional: bool, pos: Pos },
    Index { obj: Box<Expr>, index: Box<Expr>, optional: bool, pos: Pos },
    PrivMember { obj: Box<Expr>, name: Atom, optional: bool },
    SuperMember(Atom),
    SuperIndex(Box<Expr>),
    SuperCall(Vec<Expr>, Pos),
    /// Delimits the part of a member/call chain skipped when a `?.` short-circuits.
    OptChain(Box<Expr>),
    Seq(Vec<Expr>),
    /// `...expr`; `true` if followed by a comma (disallowed in assignment patterns).
    Spread(Box<Expr>, bool),
    Yield(Option<Box<Expr>>, bool),
    Await(Box<Expr>),
    NewTarget,
    PrivIn(Atom, Box<Expr>),
    Paren(Box<Expr>),
    /// `import(specifier)`; a second (options) argument is evaluated and ignored.
    Import(Box<Expr>, Option<Box<Expr>>),
    /// `import.source(specifier)`; dynamic source phase import.
    ImportSource(Box<Expr>, Option<Box<Expr>>),
    /// `import.meta` (module code only).
    ImportMeta,
}

#[derive(Debug)]
pub enum Pattern {
    Ident(Atom, Pos),
    /// A member expression (assignment targets only).
    Expr(Expr),
    Array { elems: Vec<Option<PatElem>>, rest: Option<Box<Pattern>> },
    Object { props: Vec<PatProp>, rest: Option<Box<Pattern>> },
}

#[derive(Debug)]
pub struct PatElem {
    pub target: Pattern,
    pub default: Option<Expr>,
}

#[derive(Debug)]
pub struct PatProp {
    pub key: PropName,
    pub target: Pattern,
    pub default: Option<Expr>,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum FuncKind {
    Normal,
    Arrow,
    Method,
    Getter,
    Setter,
    ClassCtor,
    DerivedCtor,
}

#[derive(Debug)]
pub struct Func {
    pub name: Option<Atom>,
    pub params: Vec<PatElem>,
    pub rest: Option<Pattern>,
    pub body: Vec<Stmt>,
    pub kind: FuncKind,
    pub is_async: bool,
    pub is_generator: bool,
    pub strict: bool,
    /// Function expression (its name is bound inside the body only).
    pub is_expr: bool,
    /// Body or a nested arrow references `arguments`.
    pub uses_arguments: bool,
    /// A nested arrow references `this` / `new.target` / `super`.
    pub this_captured: bool,
    pub new_target_captured: bool,
    pub super_captured: bool,
    /// Contains nested functions or classes (closures may capture its variables).
    pub has_closures: bool,
    /// Every identifier that occurs inside a nested function or class of
    /// this one: a variable with another name is never captured.
    pub closure_names: Rc<crate::fxhash::FxHashSet<Atom>>,
    /// A direct `eval(...)` occurs in this function or a nested one: none of
    /// its variables may live in a register.
    pub has_direct_eval: bool,
    /// Class field initializer or static initialization block (`arguments` forbidden).
    pub is_field_init: bool,
    /// Synthesised `constructor(...args) { super(...args) }`.
    pub default_ctor: bool,
    /// Number of parameters before the first default/rest (`length`).
    pub length: u32,
    pub simple_params: bool,
    pub src_start: Pos,
    pub src_end: Pos,
}

#[derive(Debug)]
pub enum MemberKind {
    Method(Rc<Func>),
    Get(Rc<Func>),
    Set(Rc<Func>),
    /// Initialiser wrapped in a method returning the value.
    Field(Option<Rc<Func>>),
    StaticBlock(Rc<Func>),
}

#[derive(Debug)]
pub struct ClassMember {
    pub key: PropName,
    pub is_static: bool,
    pub kind: MemberKind,
}

#[derive(Debug)]
pub struct Class {
    pub name: Option<Atom>,
    pub superclass: Option<Expr>,
    pub ctor: Rc<Func>,
    pub members: Vec<ClassMember>,
    pub src_start: Pos,
    pub src_end: Pos,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum VarKind {
    Var,
    Let,
    Const,
}

#[derive(Debug)]
pub enum ForInit {
    Decl(VarKind, Vec<(Pattern, Option<Expr>)>),
    Expr(Expr),
}

#[derive(Debug)]
pub enum ForLeft {
    Decl(VarKind, Pattern),
    Pat(Pattern),
}

#[derive(Debug)]
pub struct Case {
    pub test: Option<Expr>,
    pub body: Vec<Stmt>,
}

#[derive(Debug)]
pub enum Stmt {
    Empty,
    Debugger(Pos),
    Expr(Expr, Pos),
    VarDecl(VarKind, Vec<(Pattern, Option<Expr>)>, Pos),
    /// `using x = v` / `await using x = v` (`true`): const bindings whose
    /// values are disposed when the enclosing statement list exits.
    Using(bool, Vec<(Pattern, Option<Expr>)>, Pos),
    Func(Rc<Func>),
    Class(Box<Class>),
    Return(Option<Expr>, Pos),
    If(Expr, Box<Stmt>, Option<Box<Stmt>>),
    Block(Vec<Stmt>),
    For { init: Option<ForInit>, test: Option<Expr>, update: Option<Expr>, body: Box<Stmt> },
    ForIn { left: ForLeft, init: Option<Expr>, right: Expr, body: Box<Stmt> },
    ForOf { left: ForLeft, right: Expr, body: Box<Stmt>, is_await: bool },
    While(Expr, Box<Stmt>),
    DoWhile(Box<Stmt>, Expr),
    Break(Option<Atom>, Pos),
    Continue(Option<Atom>, Pos),
    Throw(Expr, Pos),
    Try { block: Vec<Stmt>, param: Option<Pattern>, handler: Option<Vec<Stmt>>, finalizer: Option<Vec<Stmt>> },
    Switch(Expr, Vec<Case>),
    Labeled(Atom, Box<Stmt>),
    With(Expr, Box<Stmt>),
    /// `export default <expression>` (also an anonymous class): initialises `*default*`.
    ExportDefault(Expr, Pos),
    /// `export default function () {}`: hoisted like a declaration, bound to `*default*`.
    ExportDefaultFunc(Rc<Func>),
}

#[derive(Debug)]
pub struct Program {
    pub body: Vec<Stmt>,
    pub strict: bool,
    /// Import/export entries, for a program parsed as a module.
    pub module: Option<Box<ModuleInfo>>,
    /// Specifiers of `import("literal")` calls (for hosts that prefetch).
    pub dynamic_imports: Vec<JsStr>,
}

/// Phase of a static `import` declaration (TC39 Source Phase Imports).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum ImportPhase {
    Evaluation,
    Source,
}

/// `import ... from` binding (§16.2.1.6 ImportEntry).
#[derive(Debug)]
pub struct ImportEntry {
    /// Index into [`ModuleInfo::requests`].
    pub request: u32,
    /// The imported name; `None` for `* as local` or `import source local`.
    pub name: Option<Atom>,
    pub local: Atom,
    pub pos: Pos,
    pub phase: ImportPhase,
}

/// A re-export: `export { a as b } from`, `export * from`, `export * as ns from`.
#[derive(Debug)]
pub struct ReExport {
    /// The exported name; `None` for `export * from` (all names but `default`).
    pub export: Option<Atom>,
    pub request: u32,
    /// The name imported from the other module; `None` for its whole namespace.
    pub import: Option<Atom>,
}

/// The static module structure the linker works from.
#[derive(Debug, Default)]
pub struct ModuleInfo {
    /// Module specifiers, in source order, without duplicates.
    pub requests: Vec<JsStr>,
    /// Parallel to `requests`: `true` if any evaluation-phase import/re-export
    /// uses this request; `false` if only `import source` requests it.
    pub eval_requests: Vec<bool>,
    pub imports: Vec<ImportEntry>,
    /// (exported name, local binding name); `export default <expr>` exports `*default*`.
    pub exports: Vec<(Atom, Atom, Pos)>,
    pub reexports: Vec<ReExport>,
    /// The top level uses `await`: the body runs as an async function.
    pub has_await: bool,
}
