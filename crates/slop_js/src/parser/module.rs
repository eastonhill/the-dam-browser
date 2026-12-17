//! Module syntax (§16.2): import and export declarations, `import()` and
//! `import.meta`. The declarations produce no code of their own (except
//! `export default`); they fill in the parser's [`ModuleInfo`].

use super::{PResult, Parser, pat_names};
use crate::ast::*;
use crate::interner::{atoms, is_reserved};
use crate::lexer::{P, Tok};
use crate::value::{Atom, JsStr};

/// No lone surrogates (IsStringWellFormedUnicode).
fn is_well_formed(units: &[u16]) -> bool {
    let mut i = 0;
    while i < units.len() {
        match units[i] {
            0xD800..=0xDBFF if matches!(units.get(i + 1), Some(0xDC00..=0xDFFF)) => i += 2,
            0xD800..=0xDFFF => return false,
            _ => i += 1,
        }
    }
    true
}

impl<'a> Parser<'a> {
    /// Early errors of a whole module (§16.2.1.1): each name exported once.
    pub(super) fn check_module(&self) -> PResult<()> {
        let Some(m) = &self.module else { return Ok(()) };
        let mut names: Vec<(Atom, Pos)> = m.exports.iter().map(|e| (e.0, e.2)).collect();
        names.extend(m.reexports.iter().filter_map(|r| r.export.map(|e| (e, 0))));
        for (i, (n, pos)) in names.iter().enumerate() {
            if names[..i].iter().any(|(m, _)| m == n) {
                return self.err_at(&format!("Duplicate export of '{}'", self.lx.interner.atom_string(*n)), *pos);
            }
        }
        Ok(())
    }

    /// A `ModuleItem`: an import or export declaration, or a statement.
    pub(super) fn parse_module_item(&mut self) -> PResult<Stmt> {
        if self.is_kw(atoms::IMPORT) {
            let nx = self.peek()?;
            if !matches!(nx.tok, Tok::P(P::LParen) | Tok::P(P::Dot)) {
                self.parse_import_decl()?;
                return Ok(Stmt::Empty);
            }
        }
        if self.is_kw(atoms::EXPORT) {
            return self.parse_export_decl();
        }
        self.parse_stmt()
    }

    /// Top-level `await` makes the module body asynchronous.
    pub(super) fn note_await(&mut self) {
        if self.fns.len() == 1 {
            if let Some(m) = &mut self.module {
                m.has_await = true;
            }
        }
    }

    fn module_info(&mut self) -> &mut ModuleInfo {
        self.module.get_or_insert_with(ModuleInfo::default)
    }

    /// Index of a module specifier in the request list (deduplicated).
    fn add_request(&mut self, spec: JsStr, eval_phase: bool) -> u32 {
        let m = self.module_info();
        match m.requests.iter().position(|r| *r == spec) {
            Some(i) => {
                if eval_phase {
                    m.eval_requests[i] = true;
                }
                i as u32
            }
            None => {
                m.requests.push(spec);
                m.eval_requests.push(eval_phase);
                m.requests.len() as u32 - 1
            }
        }
    }

    /// `"specifier"`, plus an optional `with { ... }` / `assert { ... }`
    /// attribute list, which is skipped (only JavaScript modules exist here).
    fn parse_module_specifier(&mut self, eval_phase: bool) -> PResult<u32> {
        let spec = match &self.tok.tok {
            Tok::Str(s, _) => s.clone(),
            _ => return self.unexpected(),
        };
        self.next()?;
        let assert = self.lx.interner.intern_str("assert");
        if (self.is_kw(atoms::WITH) || (self.is_kw(assert) && !self.tok.nl)) && matches!(self.peek()?.tok, Tok::P(P::LBrace)) {
            self.next()?;
            self.next()?;
            while !self.eat(P::RBrace)? {
                if matches!(self.tok.tok, Tok::Eof) {
                    return self.unexpected();
                }
                self.next()?;
            }
        }
        Ok(self.add_request(spec, eval_phase))
    }

    /// `ModuleExportName`: any identifier name (reserved words included) or a
    /// string literal. The flag tells which.
    fn parse_export_name(&mut self) -> PResult<(Atom, bool)> {
        let r = match &self.tok.tok {
            Tok::Ident(a, _) => (*a, false),
            Tok::Str(s, _) => {
                let s = s.clone();
                if !is_well_formed(s.as_slice()) {
                    return self.err("An export name cannot include a lone surrogate");
                }
                (self.lx.interner.intern(&s), true)
            }
            _ => return self.unexpected(),
        };
        self.next()?;
        Ok(r)
    }

    /// The local name in an import clause.
    fn import_binding(&mut self) -> PResult<(Atom, Pos)> {
        let (a, pos) = self.binding_ident()?;
        if a == atoms::AWAIT || a == atoms::EVAL || a == atoms::ARGUMENTS {
            return self.err_at("Unexpected reserved word in import", pos);
        }
        Ok((a, pos))
    }

    /// After `import` at the top level of a module.
    fn parse_import_decl(&mut self) -> PResult<()> {
        self.next()?;
        // `import "m";` only runs the module.
        if let Tok::Str(..) = self.tok.tok {
            self.parse_module_specifier(true)?;
            return self.semi();
        }
        // `import source Ident from "m";` (TC39 Source Phase Imports).
        // Contextual keyword `source` followed (with no line terminator) by a
        // binding identifier and `from` — must not break `import source from "x"`.
        let source_atom = self.lx.interner.intern_str("source");
        if matches!(self.tok.tok, Tok::Ident(a, false) if a == source_atom) {
            let s = self.snapshot();
            self.next()?;
            if !self.tok.nl && matches!(self.tok.tok, Tok::Ident(..)) {
                let is_from_kw = self.is_kw(atoms::FROM);
                if !is_from_kw || matches!(self.peek()?.tok, Tok::Ident(b, false) if b == atoms::FROM) {
                    let (local, pos) = self.import_binding()?;
                    self.expect_kw(atoms::FROM)?;
                    let request = self.parse_module_specifier(false)?;
                    self.semi()?;
                    self.module_info().imports.push(ImportEntry {
                        request,
                        name: None,
                        local,
                        pos,
                        phase: ImportPhase::Source,
                    });
                    return Ok(());
                }
            }
            self.restore(s);
        }
        let mut entries: Vec<(Option<Atom>, Atom, Pos)> = Vec::new();
        if let Tok::Ident(..) = self.tok.tok {
            let (local, pos) = self.import_binding()?;
            entries.push((Some(atoms::DEFAULT), local, pos));
            if !self.eat(P::Comma)? {
                return self.finish_import(entries);
            }
        }
        if self.eat(P::Star)? {
            self.expect_kw(atoms::AS)?;
            let (local, pos) = self.import_binding()?;
            entries.push((None, local, pos));
        } else if self.eat(P::LBrace)? {
            while !self.eat(P::RBrace)? {
                let pos = self.tok.start;
                let (name, is_str) = self.parse_export_name()?;
                let (local, lpos) = if self.eat_kw(atoms::AS)? {
                    self.import_binding()?
                } else {
                    if is_str || is_reserved(name) {
                        return self.err_at("Unexpected token in import specifier", pos);
                    }
                    self.check_ident(name, false)?;
                    if name == atoms::AWAIT || name == atoms::EVAL || name == atoms::ARGUMENTS {
                        return self.err_at("Unexpected reserved word in import", pos);
                    }
                    (name, pos)
                };
                entries.push((Some(name), local, lpos));
                if !self.is_p(P::RBrace) {
                    self.expect(P::Comma)?;
                }
            }
        } else {
            return self.unexpected();
        }
        self.finish_import(entries)
    }

    /// `from "m";` ending an import declaration with bindings.
    fn finish_import(&mut self, entries: Vec<(Option<Atom>, Atom, Pos)>) -> PResult<()> {
        self.expect_kw(atoms::FROM)?;
        let request = self.parse_module_specifier(true)?;
        self.semi()?;
        let m = self.module_info();
        for (name, local, pos) in entries {
            m.imports.push(ImportEntry { request, name, local, pos, phase: ImportPhase::Evaluation });
        }
        Ok(())
    }

    fn add_export(&mut self, export: Atom, local: Atom, pos: Pos) {
        self.module_info().exports.push((export, local, pos));
    }

    /// Records the export of every name a declaration binds.
    fn export_declared(&mut self, stmt: &Stmt, pos: Pos) {
        let mut names = Vec::new();
        match stmt {
            Stmt::VarDecl(_, decls, _) => {
                for (p, _) in decls {
                    pat_names(p, &mut names);
                }
            }
            Stmt::Func(f) => names.extend(f.name),
            Stmt::Class(c) => names.extend(c.name),
            _ => {}
        }
        for n in names {
            self.add_export(n, n, pos);
        }
    }

    /// After `export` at the top level of a module.
    fn parse_export_decl(&mut self) -> PResult<Stmt> {
        let pos = self.tok.start;
        self.next()?;
        // export * from "m";  export * as ns from "m";
        if self.eat(P::Star)? {
            let export = if self.eat_kw(atoms::AS)? { Some(self.parse_export_name()?.0) } else { None };
            self.expect_kw(atoms::FROM)?;
            let request = self.parse_module_specifier(true)?;
            self.semi()?;
            self.module_info().reexports.push(ReExport { export, request, import: None });
            return Ok(Stmt::Empty);
        }
        // export { a, b as c } [from "m"];
        if self.eat(P::LBrace)? {
            return self.parse_export_list();
        }
        if self.eat_kw(atoms::DEFAULT)? {
            return self.parse_export_default(pos);
        }
        // export var/let/const/function/class
        let declaration = [atoms::VAR, atoms::LET, atoms::CONST, atoms::FUNCTION, atoms::CLASS, atoms::ASYNC].iter().any(|k| self.is_kw(*k));
        if !declaration {
            return self.unexpected();
        }
        let stmt = self.parse_stmt()?;
        if !matches!(stmt, Stmt::VarDecl(..) | Stmt::Func(_) | Stmt::Class(_)) {
            return self.err_at("Unexpected token 'export'", pos);
        }
        self.export_declared(&stmt, pos);
        Ok(stmt)
    }

    /// After `export {`.
    fn parse_export_list(&mut self) -> PResult<Stmt> {
        let mut specs: Vec<(Atom, bool, Atom, Pos)> = Vec::new();
        while !self.eat(P::RBrace)? {
            let pos = self.tok.start;
            let (local, is_str) = self.parse_export_name()?;
            let export = if self.eat_kw(atoms::AS)? { self.parse_export_name()?.0 } else { local };
            specs.push((local, is_str, export, pos));
            if !self.is_p(P::RBrace) {
                self.expect(P::Comma)?;
            }
        }
        if self.eat_kw(atoms::FROM)? {
            let request = self.parse_module_specifier(true)?;
            self.semi()?;
            for (import, _, export, _) in specs {
                self.module_info().reexports.push(ReExport { export: Some(export), request, import: Some(import) });
            }
            return Ok(Stmt::Empty);
        }
        self.semi()?;
        for (local, is_str, export, pos) in specs {
            // Without `from`, the names refer to local bindings.
            if is_str || is_reserved(local) {
                return self.err_at("A string literal or reserved word cannot be exported without 'from'", pos);
            }
            self.add_export(export, local, pos);
        }
        Ok(Stmt::Empty)
    }

    /// After `export default`.
    fn parse_export_default(&mut self, pos: Pos) -> PResult<Stmt> {
        let async_fn = self.is_kw(atoms::ASYNC) && {
            let nx = self.peek()?;
            !nx.nl && matches!(nx.tok, Tok::Ident(b, false) if b == atoms::FUNCTION)
        };
        if self.is_kw(atoms::FUNCTION) || async_fn {
            if async_fn {
                self.next()?;
            }
            // A name makes it an ordinary hoisted declaration that is also exported.
            let s = self.snapshot();
            self.next()?;
            self.eat(P::Star)?;
            let named = matches!(self.tok.tok, Tok::Ident(..));
            self.restore(s);
            let f = self.parse_function(!named, async_fn)?;
            return Ok(match f.name {
                Some(n) => {
                    self.add_export(atoms::DEFAULT, n, pos);
                    Stmt::Func(f)
                }
                None => {
                    self.add_export(atoms::DEFAULT, atoms::STAR_DEFAULT, pos);
                    Stmt::ExportDefaultFunc(f)
                }
            });
        }
        if self.is_kw(atoms::CLASS) {
            let s = self.snapshot();
            self.next()?;
            let named = matches!(self.tok.tok, Tok::Ident(a, _) if a != atoms::EXTENDS);
            self.restore(s);
            let c = self.parse_class(!named)?;
            return Ok(match c.name {
                Some(n) => {
                    self.add_export(atoms::DEFAULT, n, pos);
                    Stmt::Class(Box::new(c))
                }
                None => {
                    self.add_export(atoms::DEFAULT, atoms::STAR_DEFAULT, pos);
                    Stmt::ExportDefault(Expr::Class(Box::new(c)), pos)
                }
            });
        }
        let e = self.parse_assign_in()?;
        self.semi()?;
        self.add_export(atoms::DEFAULT, atoms::STAR_DEFAULT, pos);
        Ok(Stmt::ExportDefault(e, pos))
    }

    /// At `import` in an expression: `import(specifier [, options])`,
    /// `import.source(specifier [, options])`, or `import.meta`.
    pub(super) fn parse_import_expr(&mut self) -> PResult<Expr> {
        self.next()?;
        if self.eat(P::Dot)? {
            if self.is_kw(atoms::META) {
                if self.module.is_none() {
                    return self.err("Cannot use 'import.meta' outside a module");
                }
                self.next()?;
                return Ok(Expr::ImportMeta);
            }
            let source_atom = self.lx.interner.intern_str("source");
            if matches!(self.tok.tok, Tok::Ident(a, false) if a == source_atom) {
                self.next()?;
                if !self.is_p(P::LParen) {
                    return self.unexpected();
                }
                self.next()?;
                let old_in = self.no_in;
                self.no_in = false;
                let r = self.parse_import_args(true);
                self.no_in = old_in;
                return r;
            }
            return self.unexpected();
        }
        if !self.is_p(P::LParen) {
            return self.unexpected();
        }
        self.next()?;
        let old_in = self.no_in;
        self.no_in = false;
        let r = self.parse_import_args(false);
        self.no_in = old_in;
        r
    }

    /// `specifier [, options] [,] )`.
    fn parse_import_args(&mut self, source: bool) -> PResult<Expr> {
        let spec = self.parse_assign()?;
        if let Expr::Str(s) = &spec {
            self.dynamic_imports.push(s.clone());
        }
        let mut options = None;
        if self.eat(P::Comma)? && !self.is_p(P::RParen) {
            options = Some(Box::new(self.parse_assign()?));
            self.eat(P::Comma)?;
        }
        self.expect(P::RParen)?;
        Ok(if source {
            Expr::ImportSource(Box::new(spec), options)
        } else {
            Expr::Import(Box::new(spec), options)
        })
    }
}
