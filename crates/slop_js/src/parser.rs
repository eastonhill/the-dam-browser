//! Recursive-descent parser (ECMA-262 §13-§15) producing the AST in `ast`.
//! Arrow parameters and destructuring assignment targets are parsed as
//! expressions first and reinterpreted (the spec's cover grammars).

use crate::ast::*;
use crate::interner::{Interner, atoms, is_reserved, is_strict_reserved};
use crate::lexer::{Lexer, P, SyntaxError, Tok, Token};
use crate::numconv::num_to_string;
use crate::value::{Atom, JsStr};
use std::rc::Rc;

mod module;

/// Nesting limit: keeps the parser (and later the compiler) off the end of
/// the stack. The default suits a 2 MB thread stack; hosts that run scripts
/// on deeper stacks raise it with [`set_max_nesting`].
static MAX_DEPTH: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(220);

/// How deeply scripts may nest (the compiler allows proportionally more).
/// Real scripts (obfuscated challenge code) can nest a thousand levels: hosts
/// that want them must run scripts on a thread with a large stack and raise
/// this.
pub fn set_max_nesting(levels: u32) {
    MAX_DEPTH.store(levels.max(1), std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn max_nesting() -> u32 {
    MAX_DEPTH.load(std::sync::atomic::Ordering::Relaxed)
}
const MAX_CHAIN: u32 = 2500;

type PResult<T> = Result<T, SyntaxError>;

struct FnCtx {
    arrow: bool,
    is_async: bool,
    is_gen: bool,
    strict: bool,
    uses_arguments: bool,
    this_captured: bool,
    nt_captured: bool,
    super_captured: bool,
    has_closures: bool,
    /// Every identifier that occurs inside a nested function or class: the
    /// names of this function's variables that a closure may capture.
    closure_names: crate::fxhash::FxHashSet<Atom>,
    /// A direct `eval(...)` call occurs here or in a nested function: eval
    /// code may name any of this function's variables.
    direct_eval: bool,
    /// `return` allowed.
    is_function: bool,
    /// `new.target` allowed (function body or direct eval inside a function).
    allow_new_target: bool,
    /// `super(...)` / `super.x` allowed here.
    super_call: bool,
    super_prop: bool,
    /// Class field initialiser or static block: `arguments` is an error.
    field_init: bool,
    /// Parsing a function's formal parameters: `yield` (in generators) and `await` (in async) are errors.
    in_params: bool,
    /// Class static initialization block: `await` is disallowed as an identifier/binding.
    static_block: bool,
}

#[derive(Copy, Clone)]
enum Lex {
    This,
    NewTarget,
    Super,
}

pub struct Parser<'a> {
    lx: Lexer<'a>,
    tok: Token,
    prev_end: u32,
    fns: Vec<FnCtx>,
    /// Every identifier token read so far, with its position, in reading
    /// order: what `capture_from` looks through.
    idents: Vec<(u32, Atom)>,
    depth: u32,
    no_in: bool,
    /// Bumped on every `this`/`super`/`new.target`, to notice uses inside arrow parameters.
    lex_uses: u32,
    /// Bumped on every direct `eval(...)`, to notice calls inside arrow parameters.
    eval_uses: u32,
    /// Rest parameter seen in a parenthesised arrow head.
    pending_rest: Option<Pattern>,
    /// Parsing a module: collects its imports and exports.
    module: Option<ModuleInfo>,
    /// String literal specifiers of `import()` calls seen.
    dynamic_imports: Vec<JsStr>,
    /// The last body parsed by `parse_body` had a "use strict" directive.
    body_use_strict: bool,
}

struct Snapshot {
    pos: usize,
    tok: Token,
    prev_end: u32,
    octal: Option<u32>,
}

#[derive(Default)]
pub struct ParseOptions {
    pub strict: bool,
    /// Parse as a function body (allows `return`): used by `new Function`.
    pub function_body: bool,
    /// Direct eval flags (§19.2.1.1 PerformEval).
    pub allow_new_target: bool,
    pub allow_super_prop: bool,
    pub allow_super_call: bool,
    pub in_field_init: bool,
}

fn pat_names(p: &Pattern, out: &mut Vec<Atom>) {
    match p {
        Pattern::Ident(a, _) => out.push(*a),
        Pattern::Expr(_) => {}
        Pattern::Array { elems, rest } => {
            for e in elems.iter().flatten() {
                pat_names(&e.target, out);
            }
            if let Some(r) = rest {
                pat_names(r, out);
            }
        }
        Pattern::Object { props, rest } => {
            for p in props {
                pat_names(&p.target, out);
            }
            if let Some(r) = rest {
                pat_names(r, out);
            }
        }
    }
}

pub fn parse_program(src: &[u16], interner: &mut Interner, opts: &ParseOptions) -> PResult<Program> {
    let mut lx = Lexer::new(src, interner);
    let tok = lx.next()?;
    let mut p = Parser { lx, tok, prev_end: 0, fns: Vec::new(), depth: 0, no_in: false, lex_uses: 0, eval_uses: 0, pending_rest: None, module: None, dynamic_imports: Vec::new(), body_use_strict: false, idents: Vec::new() };
    p.fns.push(FnCtx {
        arrow: false,
        is_async: false,
        is_gen: false,
        strict: opts.strict,
        uses_arguments: false,
        this_captured: false,
        nt_captured: false,
        super_captured: false,
        has_closures: false, closure_names: Default::default(), direct_eval: false,
        is_function: opts.function_body,
        allow_new_target: opts.function_body || opts.allow_new_target,
        super_call: opts.allow_super_call,
        super_prop: opts.allow_super_prop,
        field_init: opts.in_field_init,
        in_params: false,
        static_block: false,
    });
    let body = p.parse_body(None)?;
    if !opts.function_body {
        // A using declaration must be inside a block or function, not at the
        // top level of a Script.
        if let Some(Stmt::Using(_, _, pos)) = body.iter().find(|s| matches!(s, Stmt::Using(..))) {
            return p.err_at("using declarations are not allowed at the top level of a script", *pos);
        }
    }
    let strict = p.fns[0].strict;
    Ok(Program { body, strict, module: None, dynamic_imports: std::mem::take(&mut p.dynamic_imports) })
}

/// Parses module code (§16.2): strict, with import/export declarations,
/// `import.meta` and top-level `await`.
pub fn parse_module(src: &[u16], interner: &mut Interner) -> PResult<Program> {
    let mut lx = Lexer::new(src, interner);
    lx.html_comments = false;
    let tok = lx.next()?;
    let mut p = Parser { lx, tok, prev_end: 0, fns: Vec::new(), depth: 0, no_in: false, lex_uses: 0, eval_uses: 0, pending_rest: None, module: Some(ModuleInfo::default()), dynamic_imports: Vec::new(), body_use_strict: false, idents: Vec::new() };
    p.fns.push(FnCtx {
        arrow: false,
        // Top-level await: the module body behaves like an async function body.
        is_async: true,
        is_gen: false,
        strict: true,
        uses_arguments: false,
        this_captured: false,
        nt_captured: false,
        super_captured: false,
        has_closures: false, closure_names: Default::default(), direct_eval: false,
        is_function: false,
        allow_new_target: false,
        super_call: false,
        super_prop: false,
        field_init: false,
        in_params: false,
        static_block: false,
    });
    let mut body = Vec::new();
    while !matches!(p.tok.tok, Tok::Eof) {
        body.push(p.parse_module_item()?);
    }
    p.check_module()?;
    let module = p.module.take().map(Box::new);
    Ok(Program { body, strict: true, module, dynamic_imports: std::mem::take(&mut p.dynamic_imports) })
}

/// Parses `(params) { body }` text assembled by the Function constructor.
pub fn parse_function_source(src: &[u16], interner: &mut Interner, is_async: bool, is_gen: bool) -> PResult<Rc<Func>> {
    let mut lx = Lexer::new(src, interner);
    let tok = lx.next()?;
    let mut p = Parser { lx, tok, prev_end: 0, fns: Vec::new(), depth: 0, no_in: false, lex_uses: 0, eval_uses: 0, pending_rest: None, module: None, dynamic_imports: Vec::new(), body_use_strict: false, idents: Vec::new() };
    p.fns.push(FnCtx {
        arrow: false,
        is_async: false,
        is_gen: false,
        strict: false,
        uses_arguments: false,
        this_captured: false,
        nt_captured: false,
        super_captured: false,
        has_closures: false, closure_names: Default::default(), direct_eval: false,
        is_function: false,
        allow_new_target: false,
        super_call: false,
        super_prop: false,
        field_init: false,
        in_params: false,
        static_block: false,
    });
    // `src` is the whole CreateDynamicFunction source text; skip its fixed
    // `[async] function[*] anonymous` header.
    while !p.is_p(P::LParen) && !matches!(p.tok.tok, Tok::Eof) {
        p.next()?;
    }
    let f = p.parse_function_rest(Some(atoms::ANONYMOUS), FuncKind::Normal, is_async, is_gen, true, 0)?;
    if !matches!(p.tok.tok, Tok::Eof) {
        return p.unexpected();
    }
    Ok(f)
}

impl<'a> Parser<'a> {
    // ---- token helpers ----

    fn next(&mut self) -> PResult<()> {
        let after_dot = matches!(self.tok.tok, Tok::P(P::Dot | P::QDot));
        self.prev_end = self.tok.end;
        self.tok = self.lx.next()?;
        if !after_dot {
            if let Tok::Ident(a, _) = self.tok.tok {
                self.idents.push((self.tok.start, a));
            }
        }
        Ok(())
    }
    /// A nested function or class began at `start` and ends here: every
    /// identifier in it is a name the enclosing function's variables may be
    /// captured under. (Coarse on purpose: a name counts wherever it occurs,
    /// as a variable or not. After a `restore` the tokens read again are
    /// logged again, so looking back from the end finds them all.)
    fn capture_from(&mut self, start: Pos) {
        let Some(ctx) = self.fns.last_mut() else { return };
        for &(pos, a) in self.idents.iter().rev() {
            if pos < start {
                break;
            }
            ctx.closure_names.insert(a);
        }
    }
    fn snapshot(&self) -> Snapshot {
        Snapshot { pos: self.lx.pos, tok: self.tok.clone(), prev_end: self.prev_end, octal: self.lx.octal_pos }
    }
    fn restore(&mut self, s: Snapshot) {
        self.lx.pos = s.pos;
        self.tok = s.tok;
        self.prev_end = s.prev_end;
        self.lx.octal_pos = s.octal;
    }
    fn peek(&mut self) -> PResult<Token> {
        let pos = self.lx.pos;
        let octal = self.lx.octal_pos;
        let t = self.lx.next();
        self.lx.pos = pos;
        self.lx.octal_pos = octal;
        t
    }
    fn err<T>(&self, msg: &str) -> PResult<T> {
        Err(SyntaxError { msg: msg.to_string(), pos: self.tok.start })
    }
    fn err_at<T>(&self, msg: &str, pos: u32) -> PResult<T> {
        Err(SyntaxError { msg: msg.to_string(), pos })
    }
    fn unexpected<T>(&self) -> PResult<T> {
        let what = match &self.tok.tok {
            Tok::Eof => "Unexpected end of input".to_string(),
            Tok::Ident(a, _) => format!("Unexpected identifier '{}'", self.lx.interner.atom_string(*a)),
            Tok::Num(_) | Tok::BigInt(_) => "Unexpected number".to_string(),
            Tok::Str(..) => "Unexpected string".to_string(),
            Tok::Template { .. } => "Unexpected template string".to_string(),
            _ => {
                let s = String::from_utf16_lossy(&self.lx.src[self.tok.start as usize..(self.tok.end as usize).min(self.lx.src.len())]);
                format!("Unexpected token '{}'", s)
            }
        };
        self.err(&what)
    }
    fn is_p(&self, p: P) -> bool {
        matches!(&self.tok.tok, Tok::P(q) if *q == p)
    }
    fn eat(&mut self, p: P) -> PResult<bool> {
        if self.is_p(p) {
            self.next()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }
    fn expect(&mut self, p: P) -> PResult<()> {
        if self.is_p(p) {
            self.next()
        } else {
            self.unexpected()
        }
    }
    /// Current token is the (unescaped) word `a`.
    fn is_kw(&self, a: Atom) -> bool {
        matches!(&self.tok.tok, Tok::Ident(b, false) if *b == a)
    }
    fn eat_kw(&mut self, a: Atom) -> PResult<bool> {
        if self.is_kw(a) {
            self.next()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }
    fn expect_kw(&mut self, a: Atom) -> PResult<()> {
        if self.is_kw(a) {
            self.next()
        } else {
            self.unexpected()
        }
    }
    /// Automatic semicolon insertion (§12.10).
    fn semi(&mut self) -> PResult<()> {
        if self.eat(P::Semi)? {
            return Ok(());
        }
        if self.is_p(P::RBrace) || matches!(self.tok.tok, Tok::Eof) || self.tok.nl {
            return Ok(());
        }
        self.unexpected()
    }
    fn enter(&mut self) -> PResult<()> {
        self.depth += 1;
        if self.depth > max_nesting() {
            return self.err("Too much nesting");
        }
        Ok(())
    }
    fn ctx(&mut self) -> &mut FnCtx {
        let n = self.fns.len() - 1;
        &mut self.fns[n]
    }
    fn strict(&self) -> bool {
        self.fns.last().map(|c| c.strict).unwrap_or(false)
    }
    fn mark_lexical(&mut self, which: Lex) {
        self.lex_uses += 1;
        let mut i = self.fns.len() - 1;
        let mut crossed = false;
        while i > 0 && self.fns[i].arrow {
            crossed = true;
            i -= 1;
        }
        if crossed {
            match which {
                Lex::This => self.fns[i].this_captured = true,
                Lex::NewTarget => self.fns[i].nt_captured = true,
                Lex::Super => self.fns[i].super_captured = true,
            }
        }
    }
    /// `eval(...)`: the code it runs may name any variable of the enclosing
    /// functions, and `this`, `new.target` and `arguments` of the nearest
    /// non-arrow one, so all of them must live in environments.
    fn mark_direct_eval(&mut self) {
        self.eval_uses += 1;
        for c in self.fns.iter_mut() {
            c.direct_eval = true;
        }
        let mut i = self.fns.len() - 1;
        while i > 0 && self.fns[i].arrow {
            i -= 1;
        }
        let c = &mut self.fns[i];
        c.this_captured = true;
        c.nt_captured = true;
        c.super_captured = true;
        if !c.field_init {
            c.uses_arguments = true;
        }
    }
    fn mark_arguments(&mut self) -> PResult<()> {
        let mut i = self.fns.len() - 1;
        while i > 0 && self.fns[i].arrow {
            i -= 1;
        }
        if self.fns[i].field_init {
            return self.err("'arguments' is not allowed in class field initializer or static initialization block");
        }
        self.fns[i].uses_arguments = true;
        Ok(())
    }
    /// Is `a` usable as an identifier reference/binding here?
    fn check_ident(&self, a: Atom, escaped: bool) -> PResult<()> {
        let c = self.fns.last();
        let strict = c.map(|c| c.strict).unwrap_or(false);
        let bad = is_reserved(a)
            || (strict && is_strict_reserved(a))
            || (a == atoms::YIELD && c.map(|c| c.is_gen).unwrap_or(false))
            || (a == atoms::AWAIT && c.map(|c| c.is_async || c.static_block).unwrap_or(false));
        if bad {
            let _ = escaped;
            return self.unexpected();
        }
        Ok(())
    }
    fn binding_ident(&mut self) -> PResult<(Atom, Pos)> {
        match self.tok.tok {
            Tok::Ident(a, esc) => {
                self.check_ident(a, esc)?;
                let pos = self.tok.start;
                self.next()?;
                Ok((a, pos))
            }
            _ => self.unexpected(),
        }
    }

    // ---- statements ----

    /// Statement list up to `}` (or EOF when `end` is None), with directive prologue.
    fn parse_body(&mut self, end: Option<P>) -> PResult<Vec<Stmt>> {
        let mut out = Vec::new();
        let mut prologue = true;
        let mut use_strict = false;
        let mut prologue_octal: Option<u32> = None;
        loop {
            match end {
                Some(p) => {
                    if self.is_p(p) {
                        break;
                    }
                    if matches!(self.tok.tok, Tok::Eof) {
                        return self.unexpected();
                    }
                }
                None => {
                    if matches!(self.tok.tok, Tok::Eof) {
                        break;
                    }
                }
            }
            if prologue {
                if let Tok::Str(s, esc) = &self.tok.tok {
                    let is_use_strict = !*esc && s.eq_str("use strict");
                    let tok_octal = self.tok.octal;
                    let tok_start = self.tok.start;
                    let nx = self.peek()?;
                    let is_directive = matches!(nx.tok, Tok::P(P::Semi) | Tok::P(P::RBrace) | Tok::Eof) || nx.nl;
                    if is_directive {
                        if tok_octal && prologue_octal.is_none() {
                            prologue_octal = Some(tok_start);
                        }
                        if is_use_strict {
                            if let Some(pos) = prologue_octal {
                                return self.err_at("Octal escape sequences are not allowed in strict mode.", pos);
                            }
                            self.ctx().strict = true;
                            use_strict = true;
                        }
                    } else {
                        prologue = false;
                    }
                } else {
                    prologue = false;
                }
            }
            out.push(self.parse_stmt()?);
        }
        self.body_use_strict = use_strict;
        Ok(out)
    }

    fn parse_block(&mut self) -> PResult<Vec<Stmt>> {
        self.expect(P::LBrace)?;
        let mut out = Vec::new();
        while !self.is_p(P::RBrace) {
            if matches!(self.tok.tok, Tok::Eof) {
                return self.unexpected();
            }
            out.push(self.parse_stmt()?);
        }
        self.next()?;
        Ok(out)
    }

    /// Statement in a position where declarations are not allowed (bodies of
    /// if/loops/with/labels). `allow_fn`: Annex B function declarations.
    fn parse_sub_stmt(&mut self, allow_fn: bool) -> PResult<Stmt> {
        if self.is_kw(atoms::CLASS) || self.is_kw(atoms::CONST) {
            return self.unexpected();
        }
        if self.is_kw(atoms::LET) {
            let nx = self.peek()?;
            let decl = match nx.tok {
                Tok::P(P::LBracket) => true,
                Tok::Ident(b, _) => !nx.nl && (!is_reserved(b) || b == atoms::LET),
                Tok::P(P::LBrace) => !nx.nl,
                _ => false,
            };
            if decl {
                return self.err("Lexical declaration cannot appear in a single-statement context");
            }
        }
        if self.using_decl_start()?.is_some() {
            return self.err("Lexical declaration cannot appear in a single-statement context");
        }
        if self.is_kw(atoms::FUNCTION) {
            let nx = self.peek()?;
            if !allow_fn || self.strict() || matches!(nx.tok, Tok::P(P::Star)) {
                return self.err("In strict mode code, functions can only be declared at top level or inside a block.");
            }
        }
        if self.is_kw(atoms::ASYNC) {
            let nx = self.peek()?;
            if !nx.nl && matches!(nx.tok, Tok::Ident(b, false) if b == atoms::FUNCTION) {
                return self.err("Async functions can only be declared at the top level or inside a block.");
            }
        }
        self.enter()?;
        let r = self.parse_stmt_inner(false);
        self.depth -= 1;
        let st = r?;
        // IsLabelledFunction (§14.7.1.1, §14.6.1, §14.11.1), in every mode.
        if !allow_fn && is_labelled_fn(&st) {
            return self.err("Labelled function declarations cannot be the body of a statement");
        }
        Ok(st)
    }

    fn parse_stmt(&mut self) -> PResult<Stmt> {
        self.enter()?;
        let r = self.parse_stmt_inner(true);
        self.depth -= 1;
        r
    }

    fn parse_stmt_inner(&mut self, allow_lex: bool) -> PResult<Stmt> {
        let pos = self.tok.start;
        match self.tok.tok.clone() {
            Tok::P(P::LBrace) => Ok(Stmt::Block(self.parse_block()?)),
            Tok::P(P::Semi) => {
                self.next()?;
                Ok(Stmt::Empty)
            }
            Tok::Ident(a, false) => {
                if a == atoms::USING || a == atoms::AWAIT {
                    if let Some(is_await) = self.using_decl_start()? {
                        if is_await {
                            self.note_await();
                            self.next()?;
                        }
                        self.next()?;
                        let d = self.parse_using_decls()?;
                        self.semi()?;
                        return Ok(Stmt::Using(is_await, d, pos));
                    }
                }
                if a == atoms::VAR {
                    self.next()?;
                    let d = self.parse_var_decls(VarKind::Var)?;
                    self.semi()?;
                    return Ok(Stmt::VarDecl(VarKind::Var, d, pos));
                }
                if a == atoms::CONST {
                    self.next()?;
                    let d = self.parse_var_decls(VarKind::Const)?;
                    self.semi()?;
                    return Ok(Stmt::VarDecl(VarKind::Const, d, pos));
                }
                if allow_lex && a == atoms::LET {
                    let nx = self.peek()?;
                    let is_decl = match nx.tok {
                        Tok::Ident(b, _) => !is_reserved(b) || b == atoms::LET,
                        Tok::P(P::LBracket) | Tok::P(P::LBrace) => true,
                        _ => false,
                    };
                    if is_decl {
                        self.next()?;
                        let d = self.parse_var_decls(VarKind::Let)?;
                        self.semi()?;
                        return Ok(Stmt::VarDecl(VarKind::Let, d, pos));
                    }
                }
                if a == atoms::FUNCTION {
                    return Ok(Stmt::Func(self.parse_function(false, false)?));
                }
                if a == atoms::ASYNC {
                    let nx = self.peek()?;
                    if !nx.nl && matches!(nx.tok, Tok::Ident(b, false) if b == atoms::FUNCTION) {
                        self.next()?;
                        return Ok(Stmt::Func(self.parse_function(false, true)?));
                    }
                }
                if a == atoms::CLASS {
                    return Ok(Stmt::Class(Box::new(self.parse_class(false)?)));
                }
                if a == atoms::IF {
                    self.next()?;
                    self.expect(P::LParen)?;
                    let test = self.parse_expr_in()?;
                    self.expect(P::RParen)?;
                    let cons = self.parse_sub_stmt(true)?;
                    let alt = if self.eat_kw(atoms::ELSE)? { Some(Box::new(self.parse_sub_stmt(true)?)) } else { None };
                    if is_labelled_fn(&cons) || alt.as_deref().is_some_and(is_labelled_fn) {
                        return self.err("Labelled function declarations cannot be the body of a statement");
                    }
                    return Ok(Stmt::If(test, Box::new(cons), alt));
                }
                if a == atoms::FOR {
                    return self.parse_for();
                }
                if a == atoms::WHILE {
                    self.next()?;
                    self.expect(P::LParen)?;
                    let test = self.parse_expr_in()?;
                    self.expect(P::RParen)?;
                    let body = self.parse_sub_stmt(false)?;
                    return Ok(Stmt::While(test, Box::new(body)));
                }
                if a == atoms::DO {
                    self.next()?;
                    let body = self.parse_sub_stmt(false)?;
                    self.expect_kw(atoms::WHILE)?;
                    self.expect(P::LParen)?;
                    let test = self.parse_expr_in()?;
                    self.expect(P::RParen)?;
                    // A semicolon after do-while is always optional.
                    self.eat(P::Semi)?;
                    return Ok(Stmt::DoWhile(Box::new(body), test));
                }
                if a == atoms::RETURN {
                    if !self.fns.last().map(|c| c.is_function).unwrap_or(false) {
                        return self.err("Illegal return statement");
                    }
                    self.next()?;
                    let arg = if self.is_p(P::Semi) || self.is_p(P::RBrace) || matches!(self.tok.tok, Tok::Eof) || self.tok.nl {
                        None
                    } else {
                        Some(self.parse_expr_in()?)
                    };
                    self.semi()?;
                    return Ok(Stmt::Return(arg, pos));
                }
                if a == atoms::BREAK || a == atoms::CONTINUE {
                    self.next()?;
                    let label = match self.tok.tok {
                        Tok::Ident(l, esc) if !self.tok.nl && !is_reserved(l) => {
                            self.check_ident(l, esc)?;
                            self.next()?;
                            Some(l)
                        }
                        _ => None,
                    };
                    self.semi()?;
                    return Ok(if a == atoms::BREAK { Stmt::Break(label, pos) } else { Stmt::Continue(label, pos) });
                }
                if a == atoms::THROW {
                    self.next()?;
                    if self.tok.nl {
                        return self.err("Illegal newline after throw");
                    }
                    let e = self.parse_expr_in()?;
                    self.semi()?;
                    return Ok(Stmt::Throw(e, pos));
                }
                if a == atoms::TRY {
                    self.next()?;
                    let block = self.parse_block()?;
                    let mut param = None;
                    let mut handler = None;
                    let mut finalizer = None;
                    if self.eat_kw(atoms::CATCH)? {
                        if self.eat(P::LParen)? {
                            param = Some(self.parse_binding_pattern()?);
                            self.expect(P::RParen)?;
                        }
                        handler = Some(self.parse_block()?);
                    }
                    if self.eat_kw(atoms::FINALLY)? {
                        finalizer = Some(self.parse_block()?);
                    }
                    if handler.is_none() && finalizer.is_none() {
                        return self.err("Missing catch or finally after try");
                    }
                    return Ok(Stmt::Try { block, param, handler, finalizer });
                }
                if a == atoms::SWITCH {
                    self.next()?;
                    self.expect(P::LParen)?;
                    let disc = self.parse_expr_in()?;
                    self.expect(P::RParen)?;
                    self.expect(P::LBrace)?;
                    let mut cases = Vec::new();
                    let mut seen_default = false;
                    while !self.is_p(P::RBrace) {
                        let test = if self.eat_kw(atoms::CASE)? {
                            Some(self.parse_expr_in()?)
                        } else if self.eat_kw(atoms::DEFAULT)? {
                            if seen_default {
                                return self.err("More than one default clause in switch statement");
                            }
                            seen_default = true;
                            None
                        } else {
                            return self.unexpected();
                        };
                        self.expect(P::Colon)?;
                        let mut body = Vec::new();
                        while !self.is_p(P::RBrace) && !self.is_kw(atoms::CASE) && !self.is_kw(atoms::DEFAULT) {
                            if matches!(self.tok.tok, Tok::Eof) {
                                return self.unexpected();
                            }
                            body.push(self.parse_stmt()?);
                        }
                        cases.push(Case { test, body });
                    }
                    self.next()?;
                    return Ok(Stmt::Switch(disc, cases));
                }
                if a == atoms::WITH {
                    if self.strict() {
                        return self.err("Strict mode code may not include a with statement");
                    }
                    self.next()?;
                    self.expect(P::LParen)?;
                    let obj = self.parse_expr_in()?;
                    self.expect(P::RParen)?;
                    let body = self.parse_sub_stmt(false)?;
                    return Ok(Stmt::With(obj, Box::new(body)));
                }
                if a == atoms::DEBUGGER {
                    let pos = self.tok.start;
                    self.next()?;
                    self.semi()?;
                    return Ok(Stmt::Debugger(pos));
                }
                if a == atoms::IMPORT {
                    let nx = self.peek()?;
                    if !matches!(nx.tok, Tok::P(P::LParen) | Tok::P(P::Dot)) {
                        // (Module code reaches here only for nested declarations.)
                        return self.err(if self.module.is_some() { "An import declaration can only be used at the top level of a module" } else { "Cannot use import statement outside a module" });
                    }
                }
                if a == atoms::EXPORT {
                    return self.err(if self.module.is_some() { "An export declaration can only be used at the top level of a module" } else { "Unexpected token 'export'" });
                }
                // Labelled statement.
                if !is_reserved(a) {
                    let nx = self.peek()?;
                    if matches!(nx.tok, Tok::P(P::Colon)) {
                        self.check_ident(a, false)?;
                        self.next()?;
                        self.next()?;
                        let body = self.parse_sub_stmt(true)?;
                        return Ok(Stmt::Labeled(a, Box::new(body)));
                    }
                }
                self.parse_expr_stmt(pos)
            }
            Tok::Ident(a, true) => {
                // Escaped identifier: not a keyword, but may still be a label
                // (e.g. `aw\u0061it:` outside async/module or `yi\u0065ld:` outside generator/strict).
                if !is_reserved(a) {
                    let nx = self.peek()?;
                    if matches!(nx.tok, Tok::P(P::Colon)) {
                        self.check_ident(a, true)?;
                        self.next()?;
                        self.next()?;
                        let body = self.parse_sub_stmt(true)?;
                        return Ok(Stmt::Labeled(a, Box::new(body)));
                    }
                }
                self.parse_expr_stmt(pos)
            }
            _ => self.parse_expr_stmt(pos),
        }
    }

    fn parse_expr_stmt(&mut self, pos: Pos) -> PResult<Stmt> {
        let e = self.parse_expr_in()?;
        self.semi()?;
        Ok(Stmt::Expr(e, pos))
    }

    /// At `using x` or `await using x` (no line breaks in between, and `await`
    /// only where it is a keyword): `Some(is_await)` for a using declaration.
    fn using_decl_start(&mut self) -> PResult<Option<bool>> {
        let binding_next = |t: &Token| matches!(t.tok, Tok::Ident(b, _) if !t.nl && !is_reserved(b));
        match self.tok.tok {
            Tok::Ident(a, false) if a == atoms::USING => {
                let nx = self.peek()?;
                Ok(binding_next(&nx).then_some(false))
            }
            Tok::Ident(a, false) if a == atoms::AWAIT && self.fns.last().is_some_and(|c| c.is_async) => {
                let s = self.snapshot();
                self.next()?;
                let ok = if matches!(self.tok.tok, Tok::Ident(u, false) if u == atoms::USING) && !self.tok.nl {
                    let nx = self.peek()?;
                    binding_next(&nx)
                } else {
                    false
                };
                self.restore(s);
                Ok(ok.then_some(true))
            }
            _ => Ok(None),
        }
    }

    /// The BindingList of a using declaration: identifiers with initialisers.
    fn parse_using_decls(&mut self) -> PResult<Vec<(Pattern, Option<Expr>)>> {
        let mut out: Vec<(Pattern, Option<Expr>)> = Vec::new();
        loop {
            if !matches!(self.tok.tok, Tok::Ident(..)) {
                return self.unexpected();
            }
            let (a, pos) = self.binding_ident()?;
            if a == atoms::LET {
                return self.err_at("let is disallowed as a lexically bound name", pos);
            }
            if out.iter().any(|(p, _)| matches!(p, Pattern::Ident(b, _) if *b == a)) {
                return self.err_at("Identifier has already been declared", pos);
            }
            if !self.eat(P::Assign)? {
                return self.err("Missing initializer in using declaration");
            }
            let init = self.parse_assign()?;
            out.push((Pattern::Ident(a, pos), Some(init)));
            if !self.eat(P::Comma)? {
                break;
            }
        }
        Ok(out)
    }

    fn parse_var_decls(&mut self, kind: VarKind) -> PResult<Vec<(Pattern, Option<Expr>)>> {
        let mut out = Vec::new();
        loop {
            let pat = self.parse_binding_pattern()?;
            if kind != VarKind::Var {
                let mut names = Vec::new();
                pat_names(&pat, &mut names);
                if names.contains(&atoms::LET) {
                    return self.err("let is disallowed as a lexically bound name");
                }
                for (i, n) in names.iter().enumerate() {
                    if names[..i].contains(n) {
                        return self.err("Identifier has already been declared");
                    }
                }
            }
            let init = if self.eat(P::Assign)? { Some(self.parse_assign()?) } else { None };
            if init.is_none() && !self.no_in {
                if kind == VarKind::Const {
                    return self.err("Missing initializer in const declaration");
                }
                if !matches!(pat, Pattern::Ident(..)) {
                    return self.err("Missing initializer in destructuring declaration");
                }
            }
            out.push((pat, init));
            if !self.eat(P::Comma)? {
                break;
            }
        }
        Ok(out)
    }

    fn parse_for(&mut self) -> PResult<Stmt> {
        self.next()?;
        let is_await = self.eat_kw(atoms::AWAIT)?;
        if is_await {
            self.note_await();
        }
        self.expect(P::LParen)?;
        let mut init: Option<ForInit> = None;
        if self.is_p(P::Semi) {
        } else {
            // `for ([await] using x of y) body` runs as
            // `for (const %using of y) { [await] using x = %using; body }`.
            // `for ([await] using x = init; test; update) body` runs as
            // `{ [await] using x = init; for (; test; update) body }`.
            let s = self.snapshot();
            if let Some(using_await) = self.using_decl_start()? {
                let using_pos = self.tok.start;
                if using_await {
                    self.next()?;
                }
                self.next()?;
                let is_using_of_expr = !using_await
                    && self.is_kw(atoms::OF)
                    && !matches!(self.peek()?.tok, Tok::P(P::Assign) | Tok::P(P::Semi) | Tok::P(P::Comma));
                if is_using_of_expr {
                    // `for (using of ...`: `using` is an expression.
                    self.restore(s);
                } else {
                    if using_await {
                        self.note_await();
                    }
                    let old_no_in = self.no_in;
                    self.no_in = true;
                    let (name, npos) = match self.binding_ident() {
                        Ok(v) => v,
                        Err(err) => {
                            self.no_in = old_no_in;
                            return Err(err);
                        }
                    };
                    if name == atoms::LET {
                        self.no_in = old_no_in;
                        return self.err_at("let is disallowed as a lexically bound name", npos);
                    }
                    if self.is_kw(atoms::OF) {
                        self.no_in = old_no_in;
                        let tmp = atoms::USING_TMP;
                        let st = self.parse_for_in_of(ForLeft::Decl(VarKind::Const, Pattern::Ident(tmp, npos)), None, true, is_await)?;
                        return Ok(match st {
                            Stmt::ForOf { left, right, body, is_await } => {
                                let decl = Stmt::Using(using_await, vec![(Pattern::Ident(name, npos), Some(Expr::Ident(tmp, npos)))], npos);
                                Stmt::ForOf { left, right, body: Box::new(Stmt::Block(vec![decl, *body])), is_await }
                            }
                            other => other,
                        });
                    }
                    if self.is_kw(atoms::IN) {
                        self.no_in = old_no_in;
                        return self.err("using declarations are not allowed in for-in loops");
                    }
                    if is_await {
                        self.no_in = old_no_in;
                        return self.unexpected();
                    }
                    if !self.eat(P::Assign)? {
                        self.no_in = old_no_in;
                        return self.err("Missing initializer in using declaration");
                    }
                    let first_init = match self.parse_assign() {
                        Ok(e) => e,
                        Err(err) => {
                            self.no_in = old_no_in;
                            return Err(err);
                        }
                    };
                    let mut decls = vec![(Pattern::Ident(name, npos), Some(first_init))];
                    if self.eat(P::Comma)? {
                        let rest = self.parse_using_decls();
                        self.no_in = old_no_in;
                        for (p, i) in rest? {
                            if let Pattern::Ident(b, bp) = &p {
                                if decls.iter().any(|(dp, _)| matches!(dp, Pattern::Ident(a, _) if a == b)) {
                                    return self.err_at("Identifier has already been declared", *bp);
                                }
                            }
                            decls.push((p, i));
                        }
                    } else {
                        self.no_in = old_no_in;
                    }
                    self.expect(P::Semi)?;
                    let test = if self.is_p(P::Semi) { None } else { Some(self.parse_expr_in()?) };
                    self.expect(P::Semi)?;
                    let update = if self.is_p(P::RParen) { None } else { Some(self.parse_expr_in()?) };
                    self.expect(P::RParen)?;
                    let body = self.parse_sub_stmt(false)?;
                    let decl = Stmt::Using(using_await, decls, using_pos);
                    return Ok(Stmt::Block(vec![
                        decl,
                        Stmt::For { init: None, test, update, body: Box::new(body) },
                    ]));
                }
            }
            let kind = if self.is_kw(atoms::VAR) {
                Some(VarKind::Var)
            } else if self.is_kw(atoms::CONST) {
                Some(VarKind::Const)
            } else if self.is_kw(atoms::LET) {
                let nx = self.peek()?;
                match nx.tok {
                    Tok::Ident(b, _) if (!is_reserved(b) && b != atoms::OF) || b == atoms::LET => Some(VarKind::Let),
                    Tok::Ident(b, _) if b == atoms::OF => {
                        // `for (let of ...` is ambiguous; treat `let of = ` / `let of;` as a declaration.
                        let s = self.snapshot();
                        self.next()?;
                        self.next()?;
                        let decl = matches!(self.tok.tok, Tok::P(P::Assign) | Tok::P(P::Semi) | Tok::P(P::Comma));
                        self.restore(s);
                        if decl { Some(VarKind::Let) } else { None }
                    }
                    Tok::P(P::LBracket) | Tok::P(P::LBrace) => Some(VarKind::Let),
                    _ => None,
                }
            } else {
                None
            };
            let old = self.no_in;
            self.no_in = true;
            if let Some(kind) = kind {
                self.next()?;
                let decls = self.parse_var_decls(kind);
                self.no_in = old;
                let mut decls = decls?;
                if decls.len() == 1 && (self.is_kw(atoms::OF) || self.is_kw(atoms::IN)) {
                    let is_of = self.is_kw(atoms::OF);
                    if let Some((pat, init)) = decls.pop() {
                        if init.is_some() && (is_of || self.strict() || kind != VarKind::Var || !matches!(pat, Pattern::Ident(..))) {
                            return self.err("for-in/of loop variable declaration may not have an initializer");
                        }
                        // Annex B.3.6 `for (var x = init in obj)`: keep the initialiser.
                        return self.parse_for_in_of(ForLeft::Decl(kind, pat), init, is_of, is_await);
                    }
                }
                for (p, i) in &decls {
                    if i.is_none() && (kind == VarKind::Const || !matches!(p, Pattern::Ident(..))) {
                        return self.err("Missing initializer in declaration");
                    }
                }
                init = Some(ForInit::Decl(kind, decls));
            } else {
                let start_tok_is_let = self.is_kw(atoms::LET);
                let start_tok_is_async_of = !is_await
                    && self.is_kw(atoms::ASYNC)
                    && matches!(self.peek()?.tok, Tok::Ident(b, false) if b == atoms::OF);
                let e = self.parse_expr();
                self.no_in = old;
                let e = e?;
                if self.is_kw(atoms::OF) || self.is_kw(atoms::IN) {
                    let is_of = self.is_kw(atoms::OF);
                    if is_of && (start_tok_is_let || start_tok_is_async_of) {
                        return self.unexpected();
                    }
                    let pat = if self.is_web_compat_call_target(&e) {
                        Pattern::Expr(e)
                    } else {
                        self.expr_to_pattern(e)?
                    };
                    return self.parse_for_in_of(ForLeft::Pat(pat), None, is_of, is_await);
                }
                init = Some(ForInit::Expr(e));
            }
        }
        if is_await {
            return self.unexpected();
        }
        self.expect(P::Semi)?;
        let test = if self.is_p(P::Semi) { None } else { Some(self.parse_expr_in()?) };
        self.expect(P::Semi)?;
        let update = if self.is_p(P::RParen) { None } else { Some(self.parse_expr_in()?) };
        self.expect(P::RParen)?;
        let body = self.parse_sub_stmt(false)?;
        Ok(Stmt::For { init, test, update, body: Box::new(body) })
    }

    fn parse_for_in_of(&mut self, left: ForLeft, init: Option<Expr>, is_of: bool, is_await: bool) -> PResult<Stmt> {
        self.next()?;
        let right = if is_of { self.parse_assign_in()? } else { self.parse_expr_in()? };
        self.expect(P::RParen)?;
        let body = Box::new(self.parse_sub_stmt(false)?);
        if is_of {
            Ok(Stmt::ForOf { left, right, body, is_await })
        } else {
            if is_await {
                return self.unexpected();
            }
            Ok(Stmt::ForIn { left, init, right, body })
        }
    }

    // ---- binding patterns ----

    fn parse_binding_pattern(&mut self) -> PResult<Pattern> {
        self.enter()?;
        let r = self.parse_binding_pattern_inner();
        self.depth -= 1;
        r
    }

    fn parse_binding_pattern_inner(&mut self) -> PResult<Pattern> {
        if self.eat(P::LBracket)? {
            let mut elems = Vec::new();
            let mut rest = None;
            loop {
                if self.eat(P::RBracket)? {
                    break;
                }
                if self.eat(P::Comma)? {
                    elems.push(None);
                    continue;
                }
                if self.eat(P::Ellipsis)? {
                    rest = Some(Box::new(self.parse_binding_pattern()?));
                    self.expect(P::RBracket)?;
                    break;
                }
                let target = self.parse_binding_pattern()?;
                let default = if self.eat(P::Assign)? { Some(self.parse_assign_in()?) } else { None };
                elems.push(Some(PatElem { target, default }));
                if !self.is_p(P::RBracket) {
                    self.expect(P::Comma)?;
                }
            }
            return Ok(Pattern::Array { elems, rest });
        }
        if self.eat(P::LBrace)? {
            let mut props = Vec::new();
            let mut rest = None;
            loop {
                if self.eat(P::RBrace)? {
                    break;
                }
                if self.eat(P::Ellipsis)? {
                    let (a, p) = self.binding_ident()?;
                    rest = Some(Box::new(Pattern::Ident(a, p)));
                    self.expect(P::RBrace)?;
                    break;
                }
                let ident_tok = match self.tok.tok {
                    Tok::Ident(a, esc) => Some((a, esc, self.tok.start)),
                    _ => None,
                };
                let key = self.parse_prop_name()?;
                let target = if self.eat(P::Colon)? {
                    self.parse_binding_pattern()?
                } else {
                    match ident_tok {
                        Some((a, esc, pos)) => {
                            self.check_ident(a, esc)?;
                            Pattern::Ident(a, pos)
                        }
                        None => return self.unexpected(),
                    }
                };
                let default = if self.eat(P::Assign)? { Some(self.parse_assign_in()?) } else { None };
                props.push(PatProp { key, target, default });
                if !self.is_p(P::RBrace) {
                    self.expect(P::Comma)?;
                }
            }
            return Ok(Pattern::Object { props, rest });
        }
        let (a, p) = self.binding_ident()?;
        if self.strict() && (a == atoms::EVAL || a == atoms::ARGUMENTS) {
            return self.err_at("Unexpected eval or arguments in strict mode", p);
        }
        Ok(Pattern::Ident(a, p))
    }

    fn expr_to_pattern(&mut self, e: Expr) -> PResult<Pattern> {
        let bad = "Invalid destructuring assignment target";
        match e {
            Expr::Ident(a, p) => {
                if self.strict() && (a == atoms::EVAL || a == atoms::ARGUMENTS) {
                    return self.err_at("Unexpected eval or arguments in strict mode", p);
                }
                Ok(Pattern::Ident(a, p))
            }
            Expr::Member { optional: false, .. } | Expr::Index { optional: false, .. } | Expr::PrivMember { optional: false, .. } | Expr::SuperMember(_) | Expr::SuperIndex(_) => {
                Ok(Pattern::Expr(e))
            }
            Expr::Paren(inner) => {
                let mut cur: &Expr = &inner;
                while let Expr::Paren(p) = cur {
                    cur = p;
                }
                match cur {
                    Expr::Ident(a, p) => {
                        if self.strict() && (*a == atoms::EVAL || *a == atoms::ARGUMENTS) {
                            return self.err_at("Unexpected eval or arguments in strict mode", *p);
                        }
                        Ok(Pattern::Expr(Expr::Paren(inner)))
                    }
                    Expr::Member { optional: false, .. }
                    | Expr::Index { optional: false, .. }
                    | Expr::PrivMember { optional: false, .. }
                    | Expr::SuperMember(_)
                    | Expr::SuperIndex(_) => Ok(Pattern::Expr(Expr::Paren(inner))),
                    _ => self.err(bad),
                }
            }
            Expr::Array(items) => {
                let mut elems = Vec::new();
                let mut rest = None;
                let n = items.len();
                for (i, it) in items.into_iter().enumerate() {
                    match it {
                        None => elems.push(None),
                        Some(Expr::Spread(inner, trailing)) => {
                            if i != n - 1 || trailing {
                                return self.err("Rest element must be last element");
                            }
                            rest = Some(Box::new(self.expr_to_pattern(*inner)?));
                        }
                        Some(Expr::Assign { op: AssignOp::Assign, target, value }) => {
                            if let Pattern::Expr(ref pe) = *target {
                                if Self::is_call_expr(pe) {
                                    return self.err(bad);
                                }
                            }
                            elems.push(Some(PatElem { target: *target, default: Some(*value) }));
                        }
                        Some(other) => elems.push(Some(PatElem { target: self.expr_to_pattern(other)?, default: None })),
                    }
                }
                Ok(Pattern::Array { elems, rest })
            }
            Expr::Object(items) => {
                let mut props = Vec::new();
                let mut rest = None;
                let n = items.len();
                for (i, it) in items.into_iter().enumerate() {
                    match it.kind {
                        PropKind::Init => match it.value {
                            Expr::Assign { op: AssignOp::Assign, target, value } => {
                                if let Pattern::Expr(ref pe) = *target {
                                    if Self::is_call_expr(pe) {
                                        return self.err(bad);
                                    }
                                }
                                props.push(PatProp { key: it.key, target: *target, default: Some(*value) })
                            }
                            other => {
                                let target = self.expr_to_pattern(other)?;
                                props.push(PatProp { key: it.key, target, default: None })
                            }
                        },
                        PropKind::Shorthand => {
                            let target = self.expr_to_pattern(it.value)?;
                            props.push(PatProp { key: it.key, target, default: None })
                        }
                        PropKind::CoverInit(d) => {
                            let target = self.expr_to_pattern(it.value)?;
                            props.push(PatProp { key: it.key, target, default: Some(*d) })
                        }
                        PropKind::Spread(trailing) => {
                            if i != n - 1 || trailing {
                                return self.err("Rest element must be last element");
                            }
                            rest = Some(Box::new(self.expr_to_pattern(it.value)?));
                        }
                        _ => return self.err(bad),
                    }
                }
                Ok(Pattern::Object { props, rest })
            }
            Expr::Assign { .. } => self.err(bad),
            _ => self.err("Invalid left-hand side in assignment"),
        }
    }

    // ---- functions and classes ----

    fn push_fn(&mut self, arrow: bool, is_async: bool, is_gen: bool) {
        let strict = self.strict();
        let (sc, sp, fi) = match self.fns.last() {
            Some(c) if arrow => (c.super_call, c.super_prop, c.field_init),
            _ => (false, false, false),
        };
        self.ctx().has_closures = true;
        self.fns.push(FnCtx {
            arrow,
            is_async,
            is_gen,
            strict,
            uses_arguments: false,
            this_captured: false,
            nt_captured: false,
            super_captured: false,
            has_closures: false, closure_names: Default::default(), direct_eval: false,
            is_function: true,
            allow_new_target: !arrow,
            super_call: sc,
            super_prop: sp,
            field_init: fi,
            in_params: false,
            static_block: false,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_fn(&mut self, name: Option<Atom>, params: Vec<PatElem>, rest: Option<Pattern>, body: Vec<Stmt>, kind: FuncKind, is_expr: bool, start: Pos) -> Rc<Func> {
        let c = self.fns.pop().unwrap_or(FnCtx {
            arrow: false,
            is_async: false,
            is_gen: false,
            strict: false,
            uses_arguments: false,
            this_captured: false,
            nt_captured: false,
            super_captured: false,
            has_closures: false, closure_names: Default::default(), direct_eval: false,
            is_function: true,
            allow_new_target: true,
            super_call: false,
            super_prop: false,
            field_init: false,
            in_params: false,
            static_block: false,
        });
        self.capture_from(start);
        let mut length = 0;
        for p in &params {
            if p.default.is_some() {
                break;
            }
            length += 1;
        }
        let simple = rest.is_none() && params.iter().all(|p| p.default.is_none() && matches!(p.target, Pattern::Ident(..)));
        Rc::new(Func {
            name,
            params,
            rest,
            body,
            kind,
            is_async: c.is_async,
            is_generator: c.is_gen,
            strict: c.strict,
            is_expr,
            uses_arguments: c.uses_arguments,
            this_captured: c.this_captured,
            new_target_captured: c.nt_captured,
            super_captured: c.super_captured,
            has_closures: c.has_closures, closure_names: Rc::new(c.closure_names), has_direct_eval: c.direct_eval,
            is_field_init: c.field_init,
            default_ctor: false,
            length,
            simple_params: simple,
            src_start: start,
            src_end: self.prev_end,
        })
    }

    fn parse_params(&mut self) -> PResult<(Vec<PatElem>, Option<Pattern>)> {
        self.expect(P::LParen)?;
        let mut params = Vec::new();
        let mut rest = None;
        loop {
            if self.eat(P::RParen)? {
                break;
            }
            if self.eat(P::Ellipsis)? {
                rest = Some(self.parse_binding_pattern()?);
                self.expect(P::RParen)?;
                break;
            }
            let target = self.parse_binding_pattern()?;
            let default = if self.eat(P::Assign)? { Some(self.parse_assign_in()?) } else { None };
            params.push(PatElem { target, default });
            if !self.is_p(P::RParen) {
                self.expect(P::Comma)?;
            }
        }
        Ok((params, rest))
    }

    /// At `function`. `is_expr`: function expression.
    fn parse_function(&mut self, is_expr: bool, is_async: bool) -> PResult<Rc<Func>> {
        let start = if is_async { self.prev_end.saturating_sub(5) } else { self.tok.start };
        self.next()?;
        let is_gen = self.eat(P::Star)?;
        let name = match self.tok.tok {
            Tok::Ident(a, esc) => {
                // The name of an expression is scoped inside it: yield/await rules of the function itself.
                if is_expr {
                    if is_reserved(a) || (a == atoms::YIELD && (is_gen || self.strict())) || (a == atoms::AWAIT && is_async) {
                        return self.unexpected();
                    }
                } else {
                    self.check_ident(a, esc)?;
                }
                self.next()?;
                Some(a)
            }
            _ => {
                if !is_expr {
                    if matches!(self.tok.tok, Tok::P(P::LParen)) {
                        return self.err("Function statements require a function name");
                    }
                    return self.unexpected();
                }
                None
            }
        };
        self.parse_function_rest(name, FuncKind::Normal, is_async, is_gen, is_expr, start)
    }

    /// Parameters and body.
    fn parse_function_rest(&mut self, name: Option<Atom>, kind: FuncKind, is_async: bool, is_gen: bool, is_expr: bool, start: Pos) -> PResult<Rc<Func>> {
        self.push_fn(false, is_async, is_gen);
        self.ctx().super_prop = kind != FuncKind::Normal;
        self.ctx().super_call = kind == FuncKind::DerivedCtor;
        let old_in = self.no_in;
        self.no_in = false;
        let r = (|| {
            let params_start = self.tok.start;
            self.ctx().in_params = true;
            let (params, rest) = self.parse_params()?;
            self.ctx().in_params = false;
            if kind == FuncKind::Getter && (!params.is_empty() || rest.is_some()) {
                return self.err("Getter must not have any formal parameters");
            }
            if kind == FuncKind::Setter && (params.len() != 1 || rest.is_some()) {
                return self.err("Setter must have exactly one formal parameter");
            }
            self.expect(P::LBrace)?;
            let octal_before = self.lx.octal_pos;
            let body = self.parse_body(Some(P::RBrace))?;
            if self.strict() && self.lx.octal_pos != octal_before && self.lx.octal_pos.is_some() {
                return self.err_at("Octal literals are not allowed in strict mode", self.lx.octal_pos.unwrap_or(0));
            }
            let body_end = self.tok.start;
            self.next()?;
            let simple = rest.is_none() && params.iter().all(|p| p.default.is_none() && matches!(p.target, Pattern::Ident(..)));
            let strict = self.strict();
            if self.body_use_strict && !simple {
                return self.err("Illegal 'use strict' directive in function with non-simple parameter list");
            }
            if strict && kind == FuncKind::Normal {
                if let Some(fn_name) = name {
                    if fn_name == atoms::EVAL || fn_name == atoms::ARGUMENTS || is_strict_reserved(fn_name) {
                        return self.err("Unexpected eval or arguments in strict mode");
                    }
                }
            }
            if strict || !simple || kind != FuncKind::Normal {
                let mut names = Vec::new();
                for p in &params {
                    pat_names(&p.target, &mut names);
                }
                if let Some(r) = &rest {
                    pat_names(r, &mut names);
                }
                for (i, n) in names.iter().enumerate() {
                    if names[..i].contains(n) {
                        return self.err("Duplicate parameter name not allowed in this context");
                    }
                    if strict && (*n == atoms::EVAL || *n == atoms::ARGUMENTS || is_strict_reserved(*n)) {
                        return self.err("Unexpected eval or arguments in strict mode");
                    }
                }
            }
            if simple && !self.ctx().direct_eval && !params.is_empty() {
                // Simple parameters shadow any outer variable of the same name across
                // the entire function body and any nested closures inside it.
                let mut param_names: Vec<Atom> = Vec::with_capacity(params.len());
                for p in &params {
                    if let Pattern::Ident(a, _) = p.target {
                        param_names.push(a);
                    }
                }
                let first = self.idents.iter().rposition(|&(pos, _)| pos < params_start).map(|i| i + 1).unwrap_or(0);
                let mut w = first;
                for idx in first..self.idents.len() {
                    let entry = self.idents[idx];
                    if entry.0 >= params_start && entry.0 < body_end && param_names.contains(&entry.1) {
                        continue;
                    }
                    self.idents[w] = entry;
                    w += 1;
                }
                self.idents.truncate(w);
            }
            Ok((params, rest, body))
        })();
        self.no_in = old_in;
        match r {
            Ok((params, rest, body)) => Ok(self.finish_fn(name, params, rest, body, kind, is_expr, start)),
            Err(e) => {
                self.fns.pop();
                Err(e)
            }
        }
    }

    fn parse_arrow_body(&mut self, params: Vec<PatElem>, rest: Option<Pattern>, is_async: bool, param_eval: bool, start: Pos) -> PResult<Expr> {
        // At `=>`.
        if self.tok.nl {
            return self.unexpected();
        }
        let mut names = Vec::new();
        for p in &params {
            pat_names(&p.target, &mut names);
        }
        if let Some(r) = &rest {
            pat_names(r, &mut names);
        }
        for (i, n) in names.iter().enumerate() {
            if names[..i].contains(n) {
                return self.err("Duplicate parameter name not allowed in this context");
            }
        }
        if arrow_params_have_await(&params, &rest, is_async) {
            return self.err("'await' is not allowed in arrow function formal parameters");
        }
        if arrow_params_have_yield(&params, &rest) {
            return self.err("'yield' is not allowed in arrow function formal parameters");
        }
        self.next()?;
        self.push_fn(true, is_async, false);
        if param_eval {
            self.ctx().direct_eval = true;
        }
        let r = (|| {
            if self.is_p(P::LBrace) {
                self.next()?;
                let old_in = self.no_in;
                self.no_in = false;
                let body = self.parse_body(Some(P::RBrace));
                self.no_in = old_in;
                let body = body?;
                let simple = rest.is_none() && params.iter().all(|p| p.default.is_none() && matches!(p.target, Pattern::Ident(..)));
                if self.body_use_strict && !simple {
                    return self.err("Illegal 'use strict' directive in function with non-simple parameter list");
                }
                if self.strict() && names.iter().any(|n| *n == atoms::EVAL || *n == atoms::ARGUMENTS || is_strict_reserved(*n)) {
                    return self.err("Unexpected eval or arguments in strict mode");
                }
                self.next()?;
                Ok(body)
            } else {
                if self.strict() && names.iter().any(|n| *n == atoms::EVAL || *n == atoms::ARGUMENTS || is_strict_reserved(*n)) {
                    return self.err("Unexpected eval or arguments in strict mode");
                }
                let pos = self.tok.start;
                let e = self.parse_assign()?;
                Ok(vec![Stmt::Return(Some(e), pos)])
            }
        })();
        match r {
            Ok(body) => Ok(Expr::Function(self.finish_fn(None, params, rest, body, FuncKind::Arrow, true, start))),
            Err(e) => {
                self.fns.pop();
                Err(e)
            }
        }
    }

    fn parse_prop_name(&mut self) -> PResult<PropName> {
        match self.tok.tok.clone() {
            Tok::Ident(a, _) => {
                self.next()?;
                Ok(PropName::Static(a))
            }
            Tok::Str(s, _) => {
                if self.tok.octal && self.strict() {
                    return self.err("Octal escape sequences are not allowed in strict mode.");
                }
                self.next()?;
                Ok(PropName::Static(self.lx.interner.intern(&s)))
            }
            Tok::Num(n) => {
                if self.tok.octal && self.strict() {
                    return self.err("Octal literals are not allowed in strict mode.");
                }
                self.next()?;
                Ok(PropName::Static(self.lx.interner.intern_str(&num_to_string(n))))
            }
            Tok::BigInt(b) => {
                self.next()?;
                Ok(PropName::Static(self.lx.interner.intern_str(&b.to_string_radix(10))))
            }
            Tok::P(P::LBracket) => {
                self.next()?;
                let e = self.parse_assign_in()?;
                self.expect(P::RBracket)?;
                Ok(PropName::Computed(Box::new(e)))
            }
            Tok::Private(a) => {
                self.next()?;
                Ok(PropName::Private(a))
            }
            _ => self.unexpected(),
        }
    }

    fn parse_method(&mut self, kind: FuncKind, is_async: bool, is_gen: bool, start: Pos) -> PResult<Rc<Func>> {
        self.parse_function_rest(None, kind, is_async, is_gen, true, start)
    }

    fn parse_object(&mut self) -> PResult<Expr> {
        self.next()?;
        let mut props = Vec::new();
        let old_in = self.no_in;
        self.no_in = false;
        while !self.is_p(P::RBrace) {
            if self.eat(P::Ellipsis)? {
                let e = self.parse_assign()?;
                let trailing = if !self.is_p(P::RBrace) {
                    self.expect(P::Comma)?;
                    true
                } else {
                    false
                };
                props.push(Prop { key: PropName::Static(atoms::EMPTY), value: e, kind: PropKind::Spread(trailing) });
                continue;
            } else {
                let start = self.tok.start;
                let mut is_async = false;
                let mut is_gen = false;
                let mut accessor = None;
                if self.is_kw(atoms::ASYNC) {
                    let nx = self.peek()?;
                    if !nx.nl && !matches!(nx.tok, Tok::P(P::Comma) | Tok::P(P::Colon) | Tok::P(P::LParen) | Tok::P(P::RBrace) | Tok::P(P::Assign)) {
                        self.next()?;
                        is_async = true;
                    }
                }
                if self.eat(P::Star)? {
                    is_gen = true;
                }
                if !is_async && !is_gen && (self.is_kw(atoms::GET) || self.is_kw(atoms::SET)) {
                    let is_get = self.is_kw(atoms::GET);
                    let nx = self.peek()?;
                    if !matches!(nx.tok, Tok::P(P::Comma) | Tok::P(P::Colon) | Tok::P(P::LParen) | Tok::P(P::RBrace) | Tok::P(P::Assign)) {
                        self.next()?;
                        accessor = Some(is_get);
                    }
                }
                let ident_tok = match self.tok.tok {
                    Tok::Ident(a, esc) => Some((a, esc, self.tok.start)),
                    _ => None,
                };
                let key = self.parse_prop_name()?;
                if matches!(key, PropName::Private(_)) {
                    return self.unexpected();
                }
                if let Some(is_get) = accessor {
                    let f = self.parse_method(if is_get { FuncKind::Getter } else { FuncKind::Setter }, false, false, start)?;
                    props.push(Prop { key, value: Expr::Function(f), kind: if is_get { PropKind::Get } else { PropKind::Set } });
                } else if self.is_p(P::LParen) {
                    let f = self.parse_method(FuncKind::Method, is_async, is_gen, start)?;
                    props.push(Prop { key, value: Expr::Function(f), kind: PropKind::Method });
                } else if is_async || is_gen {
                    return self.unexpected();
                } else if self.eat(P::Colon)? {
                    let v = self.parse_assign()?;
                    props.push(Prop { key, value: v, kind: PropKind::Init });
                } else {
                    let (a, esc, pos) = match ident_tok {
                        Some(t) => t,
                        None => return self.unexpected(),
                    };
                    self.check_ident(a, esc)?;
                    if a == atoms::ARGUMENTS {
                        self.mark_arguments()?;
                    }
                    if self.eat(P::Assign)? {
                        let d = self.parse_assign()?;
                        props.push(Prop { key, value: Expr::Ident(a, pos), kind: PropKind::CoverInit(Box::new(d)) });
                    } else {
                        props.push(Prop { key, value: Expr::Ident(a, pos), kind: PropKind::Shorthand });
                    }
                }
            }
            if !self.is_p(P::RBrace) {
                self.expect(P::Comma)?;
            }
        }
        self.no_in = old_in;
        self.next()?;
        Ok(Expr::Object(props))
    }

    fn empty_func(&mut self, kind: FuncKind, start: Pos) -> Func {
        Func {
            name: None,
            params: Vec::new(),
            rest: None,
            body: Vec::new(),
            kind,
            is_async: false,
            is_generator: false,
            strict: true,
            is_expr: true,
            uses_arguments: false,
            this_captured: false,
            new_target_captured: false,
            super_captured: false,
            has_closures: false, closure_names: Default::default(), has_direct_eval: false,
            is_field_init: false,
            default_ctor: true,
            length: 0,
            simple_params: true,
            src_start: start,
            src_end: start,
        }
    }

    /// At `class`.
    fn parse_class(&mut self, is_expr: bool) -> PResult<Class> {
        let start = self.tok.start;
        self.next()?;
        self.ctx().has_closures = true;
        let outer_strict = self.strict();
        self.ctx().strict = true;
        let r = self.parse_class_inner(is_expr, start);
        self.ctx().strict = outer_strict;
        self.capture_from(start);
        r
    }

    fn parse_class_inner(&mut self, is_expr: bool, start: Pos) -> PResult<Class> {
        let name = match self.tok.tok {
            Tok::Ident(a, esc) if a != atoms::EXTENDS => {
                self.check_ident(a, esc)?;
                self.next()?;
                Some(a)
            }
            _ => {
                if !is_expr {
                    return self.unexpected();
                }
                None
            }
        };
        let superclass = if self.eat_kw(atoms::EXTENDS)? { Some(self.parse_lhs()?) } else { None };
        let derived = superclass.is_some();
        self.expect(P::LBrace)?;
        let mut ctor: Option<Rc<Func>> = None;
        let mut members = Vec::new();
        let mut private_seen: Vec<(Atom, u8, bool)> = Vec::new();
        while !self.is_p(P::RBrace) {
            if self.eat(P::Semi)? {
                continue;
            }
            let mut mstart = self.tok.start;
            let mut is_static = false;
            if self.is_kw(atoms::STATIC) {
                let nx = self.peek()?;
                if !matches!(nx.tok, Tok::P(P::LParen) | Tok::P(P::Assign) | Tok::P(P::Semi) | Tok::P(P::RBrace)) {
                    self.next()?;
                    is_static = true;
                    if self.is_p(P::LBrace) {
                        // Static initialisation block.
                        self.push_fn(false, false, false);
                        self.ctx().is_function = false;
                        self.ctx().super_prop = true;
                        self.ctx().field_init = true;
                        self.ctx().static_block = true;
                        self.next()?;
                        let body = self.parse_body(Some(P::RBrace));
                        let body = match body {
                            Ok(b) => b,
                            Err(e) => {
                                self.fns.pop();
                                return Err(e);
                            }
                        };
                        self.next()?;
                        let f = self.finish_fn(None, Vec::new(), None, body, FuncKind::Method, true, mstart);
                        members.push(ClassMember { key: PropName::Static(atoms::EMPTY), is_static: true, kind: MemberKind::StaticBlock(f) });
                        continue;
                    }
                    // A static method's source text starts after `static`.
                    mstart = self.tok.start;
                }
            }
            let mut is_async = false;
            let mut is_gen = false;
            let mut accessor = None;
            if self.is_kw(atoms::ASYNC) {
                let nx = self.peek()?;
                if !nx.nl && !matches!(nx.tok, Tok::P(P::LParen) | Tok::P(P::Assign) | Tok::P(P::Semi) | Tok::P(P::RBrace)) {
                    self.next()?;
                    is_async = true;
                }
            }
            if self.eat(P::Star)? {
                is_gen = true;
            }
            if !is_async && !is_gen && (self.is_kw(atoms::GET) || self.is_kw(atoms::SET)) {
                let is_get = self.is_kw(atoms::GET);
                let nx = self.peek()?;
                if !nx.nl && !matches!(nx.tok, Tok::P(P::LParen) | Tok::P(P::Assign) | Tok::P(P::Semi) | Tok::P(P::RBrace)) {
                    self.next()?;
                    accessor = Some(is_get);
                } else if nx.nl && !matches!(nx.tok, Tok::P(P::LParen) | Tok::P(P::Assign) | Tok::P(P::Semi) | Tok::P(P::RBrace) | Tok::P(P::Star)) {
                    // `get\n name(){}` is still an accessor.
                    self.next()?;
                    accessor = Some(is_get);
                }
            }
            let key_is_literal_name = !matches!(self.tok.tok, Tok::P(P::LBracket));
            let key = self.parse_prop_name()?;
            let is_ctor_name = key_is_literal_name && matches!(key, PropName::Static(a) if a == atoms::CONSTRUCTOR);
            let is_field = accessor.is_none() && !self.is_p(P::LParen);
            if let PropName::Private(n) = &key {
                if *n == atoms::CONSTRUCTOR {
                    return self.err("Classes may not have a private field named '#constructor'");
                }
                let kind = match accessor {
                    Some(true) => 1u8,
                    Some(false) => 2,
                    None => 0,
                };
                for (pn, pk, ps) in &private_seen {
                    let pair = (*pk == 1 && kind == 2) || (*pk == 2 && kind == 1);
                    if pn == n && !(pair && *ps == is_static) {
                        return self.err("Identifier has already been declared");
                    }
                }
                private_seen.push((*n, kind, is_static));
            }
            if key_is_literal_name {
                if let PropName::Static(a) = &key {
                    if is_static && *a == atoms::PROTOTYPE {
                        return self.err("Classes may not have a static property named 'prototype'");
                    }
                    if *a == atoms::CONSTRUCTOR && (is_field || (!is_static && accessor.is_some())) {
                        return self.err("Classes may not have a field or accessor named 'constructor'");
                    }
                }
            }
            if let Some(is_get) = accessor {
                let f = self.parse_method(if is_get { FuncKind::Getter } else { FuncKind::Setter }, false, false, mstart)?;
                members.push(ClassMember { key, is_static, kind: if is_get { MemberKind::Get(f) } else { MemberKind::Set(f) } });
            } else if self.is_p(P::LParen) {
                if is_ctor_name && !is_static {
                    if is_async || is_gen {
                        return self.err("Class constructor may not be a generator or async");
                    }
                    if ctor.is_some() {
                        return self.err("A class may only have one constructor");
                    }
                    let kind = if derived { FuncKind::DerivedCtor } else { FuncKind::ClassCtor };
                    ctor = Some(self.parse_method(kind, false, false, mstart)?);
                } else {
                    let f = self.parse_method(FuncKind::Method, is_async, is_gen, mstart)?;
                    members.push(ClassMember { key, is_static, kind: MemberKind::Method(f) });
                }
            } else {
                if is_async || is_gen {
                    return self.unexpected();
                }
                // Field.
                let init = if self.eat(P::Assign)? {
                    self.push_fn(false, false, false);
                    self.ctx().super_prop = true;
                    self.ctx().field_init = true;
                    let pos = self.tok.start;
                    let e = self.parse_assign_in();
                    let e = match e {
                        Ok(e) => e,
                        Err(e) => {
                            self.fns.pop();
                            return Err(e);
                        }
                    };
                    Some(self.finish_fn(None, Vec::new(), None, vec![Stmt::Return(Some(e), pos)], FuncKind::Method, true, mstart))
                } else {
                    None
                };
                self.semi()?;
                members.push(ClassMember { key, is_static, kind: MemberKind::Field(init) });
            }
        }
        self.next()?;
        let ctor = match ctor {
            Some(c) => c,
            None => {
                let f = self.empty_func(if derived { FuncKind::DerivedCtor } else { FuncKind::ClassCtor }, start);
                Rc::new(f)
            }
        };
        Ok(Class { name, superclass, ctor, members, src_start: start, src_end: self.prev_end })
    }

    // ---- expressions ----

    /// Expression with `in` allowed regardless of the enclosing for-head.
    fn parse_expr_in(&mut self) -> PResult<Expr> {
        let old = self.no_in;
        self.no_in = false;
        let r = self.parse_expr();
        self.no_in = old;
        r
    }
    fn parse_assign_in(&mut self) -> PResult<Expr> {
        let old = self.no_in;
        self.no_in = false;
        let r = self.parse_assign();
        self.no_in = old;
        r
    }

    fn parse_expr(&mut self) -> PResult<Expr> {
        let first = self.parse_assign()?;
        if !self.is_p(P::Comma) {
            return Ok(first);
        }
        let mut items = vec![first];
        while self.eat(P::Comma)? {
            items.push(self.parse_assign()?);
        }
        Ok(Expr::Seq(items))
    }

    fn parse_assign(&mut self) -> PResult<Expr> {
        self.enter()?;
        let r = self.parse_assign_inner();
        self.depth -= 1;
        r
    }

    fn args_to_params(&mut self, items: Vec<Expr>) -> PResult<(Vec<PatElem>, Option<Pattern>)> {
        let mut params = Vec::new();
        let mut rest = None;
        let n = items.len();
        for (i, it) in items.into_iter().enumerate() {
            match it {
                Expr::Spread(inner, trailing) => {
                    if i != n - 1 || trailing {
                        return self.err("Rest parameter must be last formal parameter");
                    }
                    rest = Some(self.expr_to_pattern(*inner)?);
                }
                Expr::Assign { op: AssignOp::Assign, target, value } => params.push(PatElem { target: *target, default: Some(*value) }),
                other => params.push(PatElem { target: self.expr_to_pattern(other)?, default: None }),
            }
        }
        for p in &params {
            if matches!(p.target, Pattern::Expr(_)) {
                return self.err("Invalid destructuring assignment target");
            }
        }
        Ok((params, rest))
    }

    fn parse_assign_inner(&mut self) -> PResult<Expr> {
        let start = self.tok.start;
        let ctx_gen = self.fns.last().map(|c| c.is_gen).unwrap_or(false);
        if ctx_gen && self.is_kw(atoms::YIELD) {
            if self.fns.last().is_some_and(|c| c.in_params) {
                return self.err("Yield expression not allowed in formal parameter");
            }
            self.next()?;
            if self.tok.nl || matches!(self.tok.tok, Tok::P(P::RParen) | Tok::P(P::RBracket) | Tok::P(P::RBrace) | Tok::P(P::Comma) | Tok::P(P::Semi) | Tok::P(P::Colon) | Tok::Eof)
                || self.is_kw(atoms::IN)
                || self.is_kw(atoms::OF)
            {
                return Ok(Expr::Yield(None, false));
            }
            let delegate = self.eat(P::Star)?;
            let arg = self.parse_assign()?;
            return Ok(Expr::Yield(Some(Box::new(arg)), delegate));
        }
        // `async x => ...`
        if self.is_kw(atoms::ASYNC) {
            let nx = self.peek()?;
            if !nx.nl {
                if let Tok::Ident(a, esc) = nx.tok {
                    if !is_reserved(a) {
                        let snap = self.snapshot();
                        self.next()?;
                        let pos = self.tok.start;
                        self.next()?;
                        if self.is_p(P::Arrow) && !self.tok.nl {
                            self.check_ident(a, esc)?;
                            let params = vec![PatElem { target: Pattern::Ident(a, pos), default: None }];
                            return self.parse_arrow_body(params, None, true, false, start);
                        }
                        self.restore(snap);
                    }
                }
            }
        }
        let is_async_call_head = self.is_kw(atoms::ASYNC) && {
            let nx = self.peek()?;
            !nx.nl && matches!(nx.tok, Tok::P(P::LParen))
        };
        let lex_before = self.lex_uses;
        let eval_before = self.eval_uses;
        let left = self.parse_cond()?;
        if self.is_p(P::Arrow) {
            let param_eval = self.eval_uses != eval_before;
            let (items, is_async) = match left {
                Expr::Ident(a, p) => (vec![Expr::Ident(a, p)], false),
                Expr::Paren(inner) => match *inner {
                    Expr::Seq(items) => (items, false),
                    other => (vec![other], false),
                },
                Expr::Call { callee, args, optional: false, .. } if is_async_call_head && matches!(*callee, Expr::Ident(a, _) if a == atoms::ASYNC) => (args, true),
                _ => return self.unexpected(),
            };
            let (params, mut rest) = self.args_to_params(items)?;
            if let Some(r) = self.pending_rest.take() {
                rest = Some(r);
            }
            if self.lex_uses != lex_before {
                // `this` etc. inside the parameter list belong to the arrow.
                let i = self.fns.len();
                self.fns.push(FnCtx {
                    arrow: true,
                    is_async: false,
                    is_gen: false,
                    strict: false,
                    uses_arguments: false,
                    this_captured: false,
                    nt_captured: false,
                    super_captured: false,
                    has_closures: false, closure_names: Default::default(), direct_eval: false,
                    is_function: true,
                    allow_new_target: false,
                    super_call: false,
                    super_prop: false,
                    field_init: false,
                    in_params: false,
                    static_block: false,
                });
                self.mark_lexical(Lex::This);
                self.mark_lexical(Lex::NewTarget);
                self.mark_lexical(Lex::Super);
                self.fns.truncate(i);
            }
            return self.parse_arrow_body(params, rest, is_async, param_eval, start);
        }
        if self.pending_rest.is_some() {
            return self.unexpected();
        }
        let op = match self.tok.tok {
            Tok::P(p) => match p {
                P::Assign => AssignOp::Assign,
                P::PlusAssign => AssignOp::Bin(BinOp::Add),
                P::MinusAssign => AssignOp::Bin(BinOp::Sub),
                P::StarAssign => AssignOp::Bin(BinOp::Mul),
                P::SlashAssign => AssignOp::Bin(BinOp::Div),
                P::PercentAssign => AssignOp::Bin(BinOp::Mod),
                P::StarStarAssign => AssignOp::Bin(BinOp::Exp),
                P::ShlAssign => AssignOp::Bin(BinOp::Shl),
                P::ShrAssign => AssignOp::Bin(BinOp::Shr),
                P::UShrAssign => AssignOp::Bin(BinOp::UShr),
                P::AmpAssign => AssignOp::Bin(BinOp::BitAnd),
                P::PipeAssign => AssignOp::Bin(BinOp::BitOr),
                P::CaretAssign => AssignOp::Bin(BinOp::BitXor),
                P::AmpAmpAssign => AssignOp::Log(LogOp::And),
                P::PipePipeAssign => AssignOp::Log(LogOp::Or),
                P::QQAssign => AssignOp::Log(LogOp::Nullish),
                _ => return Ok(left),
            },
            _ => return Ok(left),
        };
        let target = if op == AssignOp::Assign {
            if self.is_web_compat_call_target(&left) {
                Pattern::Expr(left)
            } else {
                self.expr_to_pattern(left)?
            }
        } else if matches!(op, AssignOp::Bin(_)) && self.is_web_compat_call_target(&left) {
            Pattern::Expr(left)
        } else {
            match self.expr_to_pattern(left)? {
                p @ (Pattern::Ident(..) | Pattern::Expr(_)) => p,
                _ => return self.err("Invalid left-hand side in assignment"),
            }
        };
        self.next()?;
        let value = self.parse_assign()?;
        Ok(Expr::Assign { op, target: Box::new(target), value: Box::new(value) })
    }

    fn parse_cond(&mut self) -> PResult<Expr> {
        let test = self.parse_binary(0)?;
        if !self.is_p(P::Question) {
            return Ok(test);
        }
        self.next()?;
        let a = self.parse_assign_in()?;
        self.expect(P::Colon)?;
        let b = self.parse_assign()?;
        Ok(Expr::Cond(Box::new(test), Box::new(a), Box::new(b)))
    }

    fn binop(&self) -> Option<(u8, Result<BinOp, LogOp>)> {
        Some(match &self.tok.tok {
            Tok::P(p) => match p {
                P::QQ => (1, Err(LogOp::Nullish)),
                P::PipePipe => (2, Err(LogOp::Or)),
                P::AmpAmp => (3, Err(LogOp::And)),
                P::Pipe => (4, Ok(BinOp::BitOr)),
                P::Caret => (5, Ok(BinOp::BitXor)),
                P::Amp => (6, Ok(BinOp::BitAnd)),
                P::EqEq => (7, Ok(BinOp::Eq)),
                P::Ne => (7, Ok(BinOp::Ne)),
                P::EqEqEq => (7, Ok(BinOp::StrictEq)),
                P::NeEq => (7, Ok(BinOp::StrictNe)),
                P::Lt => (8, Ok(BinOp::Lt)),
                P::Gt => (8, Ok(BinOp::Gt)),
                P::Le => (8, Ok(BinOp::Le)),
                P::Ge => (8, Ok(BinOp::Ge)),
                P::Shl => (9, Ok(BinOp::Shl)),
                P::Shr => (9, Ok(BinOp::Shr)),
                P::UShr => (9, Ok(BinOp::UShr)),
                P::Plus => (10, Ok(BinOp::Add)),
                P::Minus => (10, Ok(BinOp::Sub)),
                P::Star => (11, Ok(BinOp::Mul)),
                P::Slash => (11, Ok(BinOp::Div)),
                P::Percent => (11, Ok(BinOp::Mod)),
                P::StarStar => (12, Ok(BinOp::Exp)),
                _ => return None,
            },
            Tok::Ident(a, false) if *a == atoms::INSTANCEOF => (8, Ok(BinOp::InstanceOf)),
            Tok::Ident(a, false) if *a == atoms::IN && !self.no_in => (8, Ok(BinOp::In)),
            _ => return None,
        })
    }

    fn parse_binary(&mut self, min: u8) -> PResult<Expr> {
        let mut left = if let Tok::Private(name) = self.tok.tok {
            // `#x in obj` (§13.10 RelationalExpression[+In]: PrivateIdentifier in ShiftExpression)
            self.next()?;
            if !self.is_kw(atoms::IN) || self.no_in || min > 8 {
                return self.unexpected();
            }
            self.next()?;
            let right = self.parse_binary(9)?;
            Expr::PrivIn(name, Box::new(right))
        } else {
            self.parse_unary()?
        };
        let mut chain = 0;
        loop {
            let (prec, op) = match self.binop() {
                Some(x) => x,
                None => break,
            };
            if prec < min {
                break;
            }
            chain += 1;
            if chain > MAX_CHAIN {
                return self.err("Expression too complex");
            }
            if prec == 12 && matches!(left, Expr::Unary(..) | Expr::Await(_)) {
                return self.err("Unary operator used immediately before exponentiation expression. Parenthesis must be used to disambiguate operator precedence");
            }
            self.next()?;
            // `**` is right-associative: each one nests, so it counts as nesting.
            let right = if prec == 12 {
                self.enter()?;
                let r = self.parse_binary(12);
                self.depth -= 1;
                r?
            } else {
                self.parse_binary(prec + 1)?
            };
            left = match op {
                Ok(b) => Expr::Binary(b, Box::new(left), Box::new(right)),
                Err(l) => {
                    // `??` cannot be mixed with `||`/`&&` without parentheses.
                    let mixes = |e: &Expr| matches!(e, Expr::Logical(o, ..) if (*o == LogOp::Nullish) != (l == LogOp::Nullish));
                    if mixes(&left) || mixes(&right) {
                        return self.err("Cannot mix ?? with || or && without parentheses");
                    }
                    Expr::Logical(l, Box::new(left), Box::new(right))
                }
            };
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> PResult<Expr> {
        self.enter()?;
        let r = self.parse_unary_inner();
        self.depth -= 1;
        r
    }

    fn parse_unary_inner(&mut self) -> PResult<Expr> {
        let op = match &self.tok.tok {
            Tok::P(P::Minus) => Some(UnOp::Neg),
            Tok::P(P::Plus) => Some(UnOp::Plus),
            Tok::P(P::Bang) => Some(UnOp::Not),
            Tok::P(P::Tilde) => Some(UnOp::BitNot),
            Tok::Ident(a, false) if *a == atoms::TYPEOF => Some(UnOp::TypeOf),
            Tok::Ident(a, false) if *a == atoms::VOID => Some(UnOp::Void),
            Tok::Ident(a, false) if *a == atoms::DELETE => Some(UnOp::Delete),
            _ => None,
        };
        if let Some(op) = op {
            self.next()?;
            let arg = self.parse_unary()?;
            if op == UnOp::Delete {
                if self.strict() && matches!(arg, Expr::Ident(..)) {
                    return self.err("Delete of an unqualified identifier in strict mode.");
                }
                let mut inner = &arg;
                while let Expr::Paren(i) = inner {
                    inner = i;
                }
                if matches!(inner, Expr::PrivMember { .. }) || matches!(inner, Expr::OptChain(c) if matches!(**c, Expr::PrivMember { .. })) {
                    return self.err("Private fields can not be deleted");
                }
                if self.strict() && matches!(inner, Expr::Ident(..)) {
                    return self.err("Delete of an unqualified identifier in strict mode.");
                }
            }
            return Ok(Expr::Unary(op, Box::new(arg)));
        }
        if self.is_p(P::PlusPlus) || self.is_p(P::MinusMinus) {
            let inc = self.is_p(P::PlusPlus);
            self.next()?;
            let arg = self.parse_unary()?;
            self.check_simple_target(&arg)?;
            return Ok(Expr::Update { inc, prefix: true, target: Box::new(arg) });
        }
        if self.is_kw(atoms::AWAIT) && self.fns.last().map(|c| c.is_async).unwrap_or(false) {
            if self.fns.last().is_some_and(|c| c.in_params) {
                return self.err("Await expression not allowed in formal parameter");
            }
            self.note_await();
            self.next()?;
            let arg = self.parse_unary()?;
            return Ok(Expr::Await(Box::new(arg)));
        }
        let e = self.parse_lhs()?;
        if (self.is_p(P::PlusPlus) || self.is_p(P::MinusMinus)) && !self.tok.nl {
            let inc = self.is_p(P::PlusPlus);
            self.check_simple_target(&e)?;
            self.next()?;
            return Ok(Expr::Update { inc, prefix: false, target: Box::new(e) });
        }
        Ok(e)
    }

    fn check_simple_target(&self, e: &Expr) -> PResult<()> {
        match e {
            Expr::Ident(a, _) => {
                if self.strict() && (*a == atoms::EVAL || *a == atoms::ARGUMENTS) {
                    return self.err("Unexpected eval or arguments in strict mode");
                }
                Ok(())
            }
            Expr::Member { optional: false, .. } | Expr::Index { optional: false, .. } | Expr::PrivMember { optional: false, .. } | Expr::SuperMember(_) | Expr::SuperIndex(_) => Ok(()),
            Expr::Paren(inner) => self.check_simple_target(inner),
            _ if self.is_web_compat_call_target(e) => Ok(()),
            _ => self.err("Invalid left-hand side expression in prefix/postfix operation"),
        }
    }

    fn is_call_expr(mut e: &Expr) -> bool {
        while let Expr::Paren(inner) = e {
            e = inner;
        }
        matches!(e, Expr::Call { .. })
    }

    fn expr_in_optional_chain(e: &Expr) -> bool {
        match e {
            Expr::Member { obj, optional, .. }
            | Expr::PrivMember { obj, optional, .. } => *optional || Self::expr_in_optional_chain(obj),
            Expr::Index { obj, optional, .. } => *optional || Self::expr_in_optional_chain(obj),
            Expr::Call { callee, optional, .. } => *optional || Self::expr_in_optional_chain(callee),
            _ => false,
        }
    }

    /// Annex B.3.8: in sloppy mode a non-optional CallExpression has AssignmentTargetType
    /// `web-compat` and produces a runtime ReferenceError instead of an early SyntaxError.
    fn is_web_compat_call_target(&self, mut e: &Expr) -> bool {
        if self.strict() {
            return false;
        }
        while let Expr::Paren(inner) = e {
            e = inner;
        }
        matches!(e, Expr::Call { optional: false, .. }) && !Self::expr_in_optional_chain(e)
    }

    fn parse_args(&mut self) -> PResult<Vec<Expr>> {
        // At `(`.
        self.next()?;
        let old_in = self.no_in;
        self.no_in = false;
        let mut args = Vec::new();
        while !self.is_p(P::RParen) {
            if self.eat(P::Ellipsis)? {
                let e = self.parse_assign()?;
                let trailing = if !self.is_p(P::RParen) {
                    self.expect(P::Comma)?;
                    true
                } else {
                    false
                };
                args.push(Expr::Spread(Box::new(e), trailing));
                continue;
            } else {
                args.push(self.parse_assign()?);
            }
            if !self.is_p(P::RParen) {
                self.expect(P::Comma)?;
            }
        }
        self.no_in = old_in;
        self.next()?;
        Ok(args)
    }

    fn parse_template(&mut self, tagged: bool) -> PResult<(Vec<Option<JsStr>>, Vec<JsStr>, Vec<Expr>)> {
        let mut cooked = Vec::new();
        let mut raw = Vec::new();
        let mut exprs = Vec::new();
        loop {
            let (c, r, tail) = match self.tok.tok.clone() {
                Tok::Template { cooked, raw, tail } => (cooked, raw, tail),
                _ => return self.unexpected(),
            };
            if c.is_none() && !tagged {
                return self.err("Invalid escape sequence in template");
            }
            cooked.push(c);
            raw.push(r);
            if tail {
                self.next()?;
                break;
            }
            self.next()?;
            exprs.push(self.parse_expr_in()?);
            if !self.is_p(P::RBrace) {
                return self.unexpected();
            }
            self.tok = self.lx.rescan_template(self.tok.start)?;
        }
        Ok((cooked, raw, exprs))
    }

    /// LeftHandSideExpression: member accesses, calls, `new`, optional chains.
    fn parse_lhs(&mut self) -> PResult<Expr> {
        let base = if self.is_kw(atoms::NEW) { self.parse_new()? } else if self.is_kw(atoms::SUPER) { self.parse_super()? } else { self.parse_primary()? };
        self.parse_suffixes(base, true)
    }

    fn parse_super(&mut self) -> PResult<Expr> {
        let pos = self.tok.start;
        self.next()?;
        self.mark_lexical(Lex::Super);
        self.mark_lexical(Lex::This);
        let (can_call, can_prop) = self.fns.last().map(|c| (c.super_call, c.super_prop)).unwrap_or((false, false));
        if (self.is_p(P::LParen) && !can_call) || (!self.is_p(P::LParen) && !can_prop) {
            return self.err("'super' keyword unexpected here");
        }
        if self.is_p(P::LParen) {
            self.mark_lexical(Lex::NewTarget);
            let args = self.parse_args()?;
            return Ok(Expr::SuperCall(args, pos));
        }
        if self.eat(P::Dot)? {
            return match self.tok.tok {
                Tok::Ident(a, _) => {
                    self.next()?;
                    Ok(Expr::SuperMember(a))
                }
                _ => self.unexpected(),
            };
        }
        if self.eat(P::LBracket)? {
            let e = self.parse_expr_in()?;
            self.expect(P::RBracket)?;
            return Ok(Expr::SuperIndex(Box::new(e)));
        }
        self.err("'super' keyword unexpected here")
    }

    fn parse_new(&mut self) -> PResult<Expr> {
        self.enter()?;
        let r = self.parse_new_inner();
        self.depth -= 1;
        r
    }

    fn parse_new_inner(&mut self) -> PResult<Expr> {
        let pos = self.tok.start;
        self.next()?;
        if self.eat(P::Dot)? {
            if self.is_kw(atoms::TARGET) {
                if !self.fns.iter().any(|c| (c.is_function || c.allow_new_target) && !c.arrow) {
                    return self.err("new.target expression is not allowed here");
                }
                self.next()?;
                self.mark_lexical(Lex::NewTarget);
                return Ok(Expr::NewTarget);
            }
            return self.unexpected();
        }
        if self.is_kw(atoms::IMPORT) && matches!(self.peek()?.tok, Tok::P(P::LParen)) {
            return self.err("Cannot use new with import");
        }
        let base = if self.is_kw(atoms::NEW) {
            self.parse_new()?
        } else if self.is_kw(atoms::SUPER) {
            self.parse_super()?
        } else {
            self.parse_primary()?
        };
        let callee = self.parse_suffixes(base, false)?;
        let args = if self.is_p(P::LParen) { self.parse_args()? } else { Vec::new() };
        Ok(Expr::New { callee: Box::new(callee), args, pos })
    }

    fn parse_suffixes(&mut self, mut e: Expr, allow_call: bool) -> PResult<Expr> {
        let mut in_chain = false;
        loop {
            let pos = self.tok.start;
            match self.tok.tok {
                Tok::P(P::Dot) => {
                    self.next()?;
                    match self.tok.tok {
                        Tok::Ident(a, _) => {
                            // V8 points at the property name.
                            let pos = self.tok.start;
                            self.next()?;
                            e = Expr::Member { obj: Box::new(e), prop: a, optional: false, pos };
                        }
                        Tok::Private(a) => {
                            self.next()?;
                            e = Expr::PrivMember { obj: Box::new(e), name: a, optional: false };
                        }
                        _ => return self.unexpected(),
                    }
                }
                Tok::P(P::QDot) => {
                    if !allow_call {
                        return self.unexpected();
                    }
                    self.next()?;
                    in_chain = true;
                    match self.tok.tok {
                        Tok::Ident(a, _) => {
                            // V8 points at the property name.
                            let pos = self.tok.start;
                            self.next()?;
                            e = Expr::Member { obj: Box::new(e), prop: a, optional: true, pos };
                        }
                        Tok::Private(a) => {
                            self.next()?;
                            e = Expr::PrivMember { obj: Box::new(e), name: a, optional: true };
                        }
                        Tok::P(P::LBracket) => {
                            self.next()?;
                            let i = self.parse_expr_in()?;
                            self.expect(P::RBracket)?;
                            e = Expr::Index { obj: Box::new(e), index: Box::new(i), optional: true, pos };
                        }
                        Tok::P(P::LParen) => {
                            let args = self.parse_args()?;
                            e = Expr::Call { callee: Box::new(e), args, optional: true, pos };
                        }
                        _ => return self.unexpected(),
                    }
                }
                Tok::P(P::LBracket) => {
                    self.next()?;
                    let i = self.parse_expr_in()?;
                    self.expect(P::RBracket)?;
                    e = Expr::Index { obj: Box::new(e), index: Box::new(i), optional: false, pos };
                }
                Tok::P(P::LParen) if allow_call => {
                    let args = self.parse_args()?;
                    if matches!(e, Expr::Ident(a, _) if a == atoms::EVAL) {
                        self.mark_direct_eval();
                    }
                    e = Expr::Call { callee: Box::new(e), args, optional: false, pos };
                }
                Tok::Template { .. } => {
                    if in_chain {
                        return self.err("Invalid tagged template on optional chain");
                    }
                    let (cooked, raw, exprs) = self.parse_template(true)?;
                    e = Expr::TaggedTemplate { tag: Box::new(e), cooked, raw, exprs, pos };
                }
                _ => break,
            }
        }
        if in_chain {
            e = Expr::OptChain(Box::new(e));
        }
        Ok(e)
    }

    fn parse_primary(&mut self) -> PResult<Expr> {
        let pos = self.tok.start;
        match self.tok.tok.clone() {
            Tok::Num(n) => {
                if self.tok.octal && self.strict() {
                    return self.err("Octal literals are not allowed in strict mode.");
                }
                self.next()?;
                Ok(Expr::Num(n))
            }
            Tok::BigInt(b) => {
                self.next()?;
                Ok(Expr::BigInt(b))
            }
            Tok::Str(s, _) => {
                if self.tok.octal && self.strict() {
                    return self.err("Octal escape sequences are not allowed in strict mode.");
                }
                self.next()?;
                Ok(Expr::Str(s))
            }
            Tok::Template { .. } => {
                let (cooked, _, exprs) = self.parse_template(false)?;
                let quasis = cooked.into_iter().map(|c| c.unwrap_or_else(JsStr::empty)).collect();
                Ok(Expr::Template { quasis, exprs })
            }
            Tok::P(P::Slash) | Tok::P(P::SlashAssign) => {
                self.tok = self.lx.rescan_regex(self.tok.start, self.tok.nl)?;
                match self.tok.tok.clone() {
                    Tok::Regex(body, flags) => {
                        // Early error for invalid patterns and flags.
                        match crate::regex::Flags::parse(flags.as_slice()) {
                            None => return self.err("Invalid regular expression flags"),
                            Some(f) => {
                                if let Err(m) = crate::regex::Regex::new(body.as_slice(), f) {
                                    return self.err(&format!("Invalid regular expression: /{}/: {}", body, m));
                                }
                            }
                        }
                        self.next()?;
                        Ok(Expr::Regex(body, flags))
                    }
                    _ => self.unexpected(),
                }
            }
            Tok::P(P::LParen) => {
                self.next()?;
                let old_in = self.no_in;
                self.no_in = false;
                let r = self.parse_paren_rest();
                self.no_in = old_in;
                r
            }
            Tok::P(P::LBracket) => {
                self.next()?;
                let old_in = self.no_in;
                self.no_in = false;
                let mut items = Vec::new();
                while !self.is_p(P::RBracket) {
                    if self.eat(P::Comma)? {
                        items.push(None);
                        continue;
                    }
                    if self.eat(P::Ellipsis)? {
                        let e = self.parse_assign()?;
                        let trailing = if !self.is_p(P::RBracket) {
                            self.expect(P::Comma)?;
                            true
                        } else {
                            false
                        };
                        items.push(Some(Expr::Spread(Box::new(e), trailing)));
                        continue;
                    } else {
                        items.push(Some(self.parse_assign()?));
                    }
                    if !self.is_p(P::RBracket) {
                        self.expect(P::Comma)?;
                    }
                }
                self.no_in = old_in;
                self.next()?;
                Ok(Expr::Array(items))
            }
            Tok::P(P::LBrace) => self.parse_object(),
            Tok::Ident(a, esc) => {
                if !esc {
                    if a == atoms::THIS {
                        self.next()?;
                        self.mark_lexical(Lex::This);
                        return Ok(Expr::This);
                    }
                    if a == atoms::NULL {
                        self.next()?;
                        return Ok(Expr::Null);
                    }
                    if a == atoms::TRUE || a == atoms::FALSE {
                        self.next()?;
                        return Ok(Expr::Bool(a == atoms::TRUE));
                    }
                    if a == atoms::FUNCTION {
                        return Ok(Expr::Function(self.parse_function(true, false)?));
                    }
                    if a == atoms::CLASS {
                        return Ok(Expr::Class(Box::new(self.parse_class(true)?)));
                    }
                    if a == atoms::ASYNC {
                        let nx = self.peek()?;
                        if !nx.nl && matches!(nx.tok, Tok::Ident(b, false) if b == atoms::FUNCTION) {
                            self.next()?;
                            return Ok(Expr::Function(self.parse_function(true, true)?));
                        }
                    }
                    if a == atoms::IMPORT {
                        return self.parse_import_expr();
                    }
                }
                self.check_ident(a, esc)?;
                if a == atoms::ARGUMENTS {
                    self.mark_arguments()?;
                }
                self.next()?;
                Ok(Expr::Ident(a, pos))
            }
            _ => self.unexpected(),
        }
    }

    /// After `(`: parenthesised expression or arrow parameter list.
    fn parse_paren_rest(&mut self) -> PResult<Expr> {
        let mut items = Vec::new();
        let mut arrow_only = false;
        loop {
            if self.is_p(P::RParen) {
                // `()` or trailing comma: must be an arrow head.
                arrow_only = true;
                break;
            }
            if self.eat(P::Ellipsis)? {
                let pat = self.parse_binding_pattern()?;
                self.pending_rest = Some(pat);
                arrow_only = true;
                break;
            }
            items.push(self.parse_assign()?);
            if !self.eat(P::Comma)? {
                break;
            }
        }
        self.expect(P::RParen)?;
        if arrow_only && !self.is_p(P::Arrow) {
            return self.unexpected();
        }
        let inner = if items.len() == 1 && !arrow_only {
            match items.pop() {
                Some(e) => e,
                None => Expr::Seq(Vec::new()),
            }
        } else {
            Expr::Seq(items)
        };
        Ok(Expr::Paren(Box::new(inner)))
    }
}

/// A labelled statement whose (innermost) item is a function declaration.
fn is_labelled_fn(s: &Stmt) -> bool {
    let mut s = s;
    let mut labelled = false;
    while let Stmt::Labeled(_, b) = s {
        labelled = true;
        s = b;
    }
    labelled && matches!(s, Stmt::Func(_))
}

fn arrow_params_have_await(params: &[PatElem], rest: &Option<Pattern>, is_async: bool) -> bool {
    params.iter().any(|pe| pat_has_await(&pe.target, is_async) || pe.default.as_ref().is_some_and(|d| expr_has_await(d, is_async)))
        || rest.as_ref().is_some_and(|r| pat_has_await(r, is_async))
}

fn arrow_params_have_yield(params: &[PatElem], rest: &Option<Pattern>) -> bool {
    params.iter().any(|pe| pat_has_yield(&pe.target) || pe.default.as_ref().is_some_and(expr_has_yield))
        || rest.as_ref().is_some_and(pat_has_yield)
}

fn prop_name_has_yield(k: &PropName) -> bool {
    matches!(k, PropName::Computed(e) if expr_has_yield(e))
}

fn pat_has_yield(p: &Pattern) -> bool {
    match p {
        Pattern::Ident(..) => false,
        Pattern::Expr(e) => expr_has_yield(e),
        Pattern::Array { elems, rest } => {
            elems.iter().flatten().any(|pe| pat_has_yield(&pe.target) || pe.default.as_ref().is_some_and(expr_has_yield))
                || rest.as_deref().is_some_and(pat_has_yield)
        }
        Pattern::Object { props, rest } => {
            props.iter().any(|pp| prop_name_has_yield(&pp.key) || pat_has_yield(&pp.target) || pp.default.as_ref().is_some_and(expr_has_yield))
                || rest.as_deref().is_some_and(pat_has_yield)
        }
    }
}

fn expr_has_yield(e: &Expr) -> bool {
    match e {
        Expr::Yield(..) => true,
        Expr::Template { exprs, .. } | Expr::SuperCall(exprs, _) => exprs.iter().any(expr_has_yield),
        Expr::TaggedTemplate { tag, exprs, .. } => expr_has_yield(tag) || exprs.iter().any(expr_has_yield),
        Expr::Array(elems) => elems.iter().flatten().any(expr_has_yield),
        Expr::Object(props) => props.iter().any(|p| {
            prop_name_has_yield(&p.key)
                || expr_has_yield(&p.value)
                || matches!(&p.kind, PropKind::CoverInit(x) if expr_has_yield(x))
        }),
        Expr::Function(_) => false,
        Expr::Class(c) => {
            c.superclass.as_ref().is_some_and(|s| expr_has_yield(s))
                || c.members.iter().any(|m| prop_name_has_yield(&m.key))
        }
        Expr::Unary(_, x)
        | Expr::Update { target: x, .. }
        | Expr::Member { obj: x, .. }
        | Expr::PrivMember { obj: x, .. }
        | Expr::SuperIndex(x)
        | Expr::OptChain(x)
        | Expr::Spread(x, _)
        | Expr::PrivIn(_, x)
        | Expr::Paren(x)
        | Expr::Await(x) => expr_has_yield(x),
        Expr::Binary(_, a, b) | Expr::Logical(_, a, b) | Expr::Index { obj: a, index: b, .. } => {
            expr_has_yield(a) || expr_has_yield(b)
        }
        Expr::Assign { target, value, .. } => pat_has_yield(target) || expr_has_yield(value),
        Expr::Cond(a, b, c) => expr_has_yield(a) || expr_has_yield(b) || expr_has_yield(c),
        Expr::Call { callee, args, .. } | Expr::New { callee, args, .. } => {
            expr_has_yield(callee) || args.iter().any(expr_has_yield)
        }
        Expr::Seq(es) => es.iter().any(expr_has_yield),
        Expr::Import(a, b) | Expr::ImportSource(a, b) => expr_has_yield(a) || b.as_ref().is_some_and(|b| expr_has_yield(b)),
        Expr::Ident(..)
        | Expr::Num(_)
        | Expr::BigInt(_)
        | Expr::Str(_)
        | Expr::Bool(_)
        | Expr::Null
        | Expr::This
        | Expr::Regex(..)
        | Expr::SuperMember(_)
        | Expr::NewTarget
        | Expr::ImportMeta => false,
    }
}

fn prop_name_has_await(k: &PropName, forbid_ident: bool) -> bool {
    matches!(k, PropName::Computed(e) if expr_has_await(e, forbid_ident))
}

fn pat_has_await(p: &Pattern, forbid_ident: bool) -> bool {
    match p {
        Pattern::Ident(a, _) => forbid_ident && *a == atoms::AWAIT,
        Pattern::Expr(e) => expr_has_await(e, forbid_ident),
        Pattern::Array { elems, rest } => {
            elems.iter().flatten().any(|pe| pat_has_await(&pe.target, forbid_ident) || pe.default.as_ref().is_some_and(|d| expr_has_await(d, forbid_ident)))
                || rest.as_ref().is_some_and(|r| pat_has_await(r, forbid_ident))
        }
        Pattern::Object { props, rest } => {
            props.iter().any(|pp| prop_name_has_await(&pp.key, forbid_ident) || pat_has_await(&pp.target, forbid_ident) || pp.default.as_ref().is_some_and(|d| expr_has_await(d, forbid_ident)))
                || rest.as_ref().is_some_and(|r| pat_has_await(r, forbid_ident))
        }
    }
}

fn expr_has_await(e: &Expr, forbid_ident: bool) -> bool {
    match e {
        Expr::Await(_) => true,
        Expr::Ident(a, _) => forbid_ident && *a == atoms::AWAIT,
        Expr::Template { exprs, .. } | Expr::SuperCall(exprs, _) => exprs.iter().any(|x| expr_has_await(x, forbid_ident)),
        Expr::TaggedTemplate { tag, exprs, .. } => expr_has_await(tag, forbid_ident) || exprs.iter().any(|x| expr_has_await(x, forbid_ident)),
        Expr::Array(elems) => elems.iter().flatten().any(|x| expr_has_await(x, forbid_ident)),
        Expr::Object(props) => props.iter().any(|p| {
            prop_name_has_await(&p.key, forbid_ident)
                || expr_has_await(&p.value, forbid_ident)
                || matches!(&p.kind, PropKind::CoverInit(x) if expr_has_await(x, forbid_ident))
        }),
        Expr::Function(f) => {
            if forbid_ident && f.kind == FuncKind::Arrow {
                arrow_params_have_await(&f.params, &f.rest, true)
            } else {
                false
            }
        }
        Expr::Class(c) => {
            c.superclass.as_ref().is_some_and(|s| expr_has_await(s, forbid_ident))
                || c.members.iter().any(|m| prop_name_has_await(&m.key, forbid_ident))
        }
        Expr::Unary(_, x)
        | Expr::Update { target: x, .. }
        | Expr::Member { obj: x, .. }
        | Expr::PrivMember { obj: x, .. }
        | Expr::SuperIndex(x)
        | Expr::OptChain(x)
        | Expr::Spread(x, _)
        | Expr::PrivIn(_, x)
        | Expr::Paren(x) => expr_has_await(x, forbid_ident),
        Expr::Binary(_, a, b) | Expr::Logical(_, a, b) | Expr::Index { obj: a, index: b, .. } => {
            expr_has_await(a, forbid_ident) || expr_has_await(b, forbid_ident)
        }
        Expr::Assign { target, value, .. } => pat_has_await(target, forbid_ident) || expr_has_await(value, forbid_ident),
        Expr::Cond(a, b, c) => expr_has_await(a, forbid_ident) || expr_has_await(b, forbid_ident) || expr_has_await(c, forbid_ident),
        Expr::Call { callee, args, .. } | Expr::New { callee, args, .. } => {
            expr_has_await(callee, forbid_ident) || args.iter().any(|a| expr_has_await(a, forbid_ident))
        }
        Expr::Seq(es) => es.iter().any(|x| expr_has_await(x, forbid_ident)),
        Expr::Yield(x, _) => x.as_ref().is_some_and(|x| expr_has_await(x, forbid_ident)),
        Expr::Import(a, b) | Expr::ImportSource(a, b) => expr_has_await(a, forbid_ident) || b.as_ref().is_some_and(|b| expr_has_await(b, forbid_ident)),
        Expr::Num(_)
        | Expr::BigInt(_)
        | Expr::Str(_)
        | Expr::Bool(_)
        | Expr::Null
        | Expr::This
        | Expr::Regex(..)
        | Expr::SuperMember(_)
        | Expr::NewTarget
        | Expr::ImportMeta => false,
    }
}
