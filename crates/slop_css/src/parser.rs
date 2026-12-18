//! Parsing tokens into rules and declarations, CSS Syntax 3 section 5.

use crate::selector::{Namespaces, Selector, parse_selector_list_ns, parse_selector_list_strict_ns, scope_selector_layer};
use crate::tokenizer::{Token, tokenize};

#[derive(Debug, Clone, PartialEq)]
pub enum ComponentValue {
    Token(Token),
    /// A `{}`, `[]` or `()` block, keyed by its opening character.
    Block { open: char, values: Vec<ComponentValue> },
    Function { name: String, values: Vec<ComponentValue> },
}

impl ComponentValue {
    pub fn is_whitespace(&self) -> bool {
        matches!(self, ComponentValue::Token(Token::Whitespace))
    }

    pub fn ident(&self) -> Option<&str> {
        match self {
            ComponentValue::Token(Token::Ident(s)) => Some(s),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Declaration {
    /// Lower-cased, except custom properties (`--name`), which are case-sensitive.
    pub name: String,
    pub value: Vec<ComponentValue>,
    pub important: bool,
}

#[derive(Debug, Clone)]
pub struct StyleRule {
    pub selectors: Vec<Selector>,
    pub declarations: Vec<Declaration>,
    /// Inside `@starting-style` (CSS Transitions 2 §2.1): only applies to starting-style evaluation.
    pub starting_style: bool,
}

fn mark_starting_style(rules: &mut [Rule]) {
    for rule in rules {
        match rule {
            Rule::Style(sr) => sr.starting_style = true,
            Rule::Group(inner) | Rule::Media { rules: inner, .. } | Rule::Container { rules: inner, .. } | Rule::Layer { rules: Some(inner), .. } => {
                mark_starting_style(inner);
            }
            _ => {}
        }
    }
}

/// A parsed `@font-feature-values <family-name># { ... }` rule (CSS Fonts 4 §6.9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FontFeatureValuesRule {
    /// Family names from the prelude (in specified order).
    pub families: Vec<String>,
    /// Feature value blocks: `(block_kind, entries)` where `block_kind` is one of
    /// `"stylistic" | "styleset" | "character-variant" | "swash" | "ornaments" | "annotation"`
    /// and each entry is `(feature_value_name, values)` with case-preserved name.
    pub blocks: Vec<(String, Vec<(String, Vec<u32>)>)>,
}

#[derive(Debug, Clone)]
pub enum Rule {
    Style(StyleRule),
    Media { query: Vec<ComponentValue>, rules: Vec<Rule> },
    /// `@supports` (when it holds) and similar grouping rules whose contents always apply.
    Group(Vec<Rule>),
    /// `@layer a.b { ... }` (one name, or none for an anonymous layer) or the
    /// statement `@layer a, b;` (names only, no rules), which fixes their order.
    Layer { names: Vec<String>, rules: Option<Vec<Rule>> },
    /// `@keyframes name { from { ... } 50% { ... } to { ... } }`: each
    /// keyframe's offsets (0 to 1) and declarations.
    Keyframes { name: String, frames: Vec<(Vec<f32>, Vec<Declaration>)> },
    /// `@container [name] (min-width: 40em) { ... }`: rules that apply when
    /// a matching query container's size satisfies the query. `query` keeps
    /// the full prelude (including any container name and comma-separated queries).
    Container { query: Vec<ComponentValue>, rules: Vec<Rule> },
    /// `@font-face { ... }`: its descriptors.
    FontFace(Vec<Declaration>),
    /// `@import url(...) [layer | layer(<name>)] [supports(<cond>)] <media>;`
    Import {
        url: String,
        /// `None` = unlayered, `Some(None)` = anonymous `layer`, `Some(Some(name))` = `layer(<name>)`.
        layer: Option<Option<String>>,
        /// `None` = no `supports(...)`, `Some(b)` = evaluated supports condition.
        supports: Option<bool>,
        media: Vec<ComponentValue>,
    },
    /// `@property --name { syntax: ...; inherits: ...; initial-value: ... }`.
    Property { name: String, declarations: Vec<Declaration> },
    /// `@position-try --name { ... }` (CSS Anchor Positioning 1 §6.4).
    PositionTry { name: String, declarations: Vec<Declaration> },
    /// `@counter-style <name> { ... }` (CSS Counter Styles 3 §3).
    CounterStyle { name: String, declarations: Vec<Declaration> },
    /// `@font-palette-values --name { ... }` (CSS Fonts 4 §8.3), or
    /// `@font-feature-values <family-name># { ... }` (CSS Fonts 4 §6.9) when
    /// `feature_values` is `Some(_)`.
    FontPaletteValues {
        name: String,
        declarations: Vec<Declaration>,
        feature_values: Option<FontFeatureValuesRule>,
    },
}

#[derive(Debug, Clone, Default)]
pub struct Stylesheet {
    pub rules: Vec<Rule>,
}

pub fn parse_stylesheet(css: &str) -> Stylesheet {
    let mut p = Parser { toks: tokenize(css), i: 0, ns: Namespaces::default(), stage: 0 };
    Stylesheet { rules: p.rules(true, false) }
}

/// Parse the contents of a `style` attribute.
pub fn parse_declarations(css: &str) -> Vec<Declaration> {
    let mut p = Parser { toks: tokenize(css), i: 0, ns: Namespaces::default(), stage: 0 };
    p.declarations_in(false)
}

/// Parse the descriptor declarations inside an `@property` block (allowing
/// custom-property value syntax such as empty values or `{}` blocks for
/// `initial-value`).
pub fn parse_property_declarations(css: &str) -> Vec<Declaration> {
    let mut p = Parser { toks: tokenize(css), i: 0, ns: Namespaces::default(), stage: 0 };
    p.declarations_in(true)
}

/// Parse a list of CSS component values directly (CSS Syntax 3 §5.3.10),
/// without wrapping in a dummy rule block (so EOF closes open strings/blocks
/// as required by CSS Syntax 3 §4.3.5 and §5.4.8).
pub fn parse_component_values(css: &str) -> Vec<ComponentValue> {
    let mut p = Parser { toks: tokenize(css), i: 0, ns: Namespaces::default(), stage: 0 };
    let mut out = Vec::new();
    while let Some(v) = p.component_value() {
        out.push(v);
    }
    out
}

struct Parser {
    toks: Vec<Token>,
    i: usize,
    /// Prefixes declared so far with `@namespace`.
    ns: Namespaces,
    /// Where the top level is in the required rule order: 0 while `@import`
    /// is still allowed, 1 after an `@namespace`, 2 after any other rule.
    stage: u8,
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.toks.get(self.i)
    }

    fn bump(&mut self) -> Option<Token> {
        let t = self.toks.get(self.i).cloned();
        if t.is_some() {
            self.i += 1;
        }
        t
    }

    fn component_value(&mut self) -> Option<ComponentValue> {
        let t = self.bump()?;
        let close = match t {
            Token::LBrace => Token::RBrace,
            Token::LBracket => Token::RBracket,
            Token::LParen => Token::RParen,
            Token::Function(name) => {
                return Some(ComponentValue::Function { name: name.to_ascii_lowercase(), values: self.values_until(&Token::RParen) });
            }
            other => return Some(ComponentValue::Token(other)),
        };
        let open = match t {
            Token::LBrace => '{',
            Token::LBracket => '[',
            _ => '(',
        };
        Some(ComponentValue::Block { open, values: self.values_until(&close) })
    }

    /// Component values up to and including `close` (or the end of input).
    fn values_until(&mut self, close: &Token) -> Vec<ComponentValue> {
        let mut out = Vec::new();
        while let Some(t) = self.peek() {
            if t == close {
                self.i += 1;
                break;
            }
            match self.component_value() {
                Some(v) => out.push(v),
                None => break,
            }
        }
        out
    }

    fn skip_block(&mut self) {
        self.values_until(&Token::RBrace);
    }

    fn rules(&mut self, top_level: bool, nested: bool) -> Vec<Rule> {
        let mut rules = Vec::new();
        loop {
            match self.peek() {
                None => break,
                Some(Token::RBrace) if nested => {
                    self.i += 1;
                    break;
                }
                Some(Token::Whitespace) => self.i += 1,
                Some(Token::Cdo | Token::Cdc) if top_level => self.i += 1,
                Some(Token::AtKeyword(_)) => {
                    if let Some(rule) = self.at_rule(top_level) {
                        if top_level && !matches!(rule, Rule::Import { .. } | Rule::Layer { rules: None, .. }) {
                            self.stage = 2;
                        }
                        rules.push(rule);
                    }
                }
                Some(_) => {
                    let parsed = self.qualified_rule(nested);
                    if top_level && !parsed.is_empty() {
                        self.stage = 2;
                    }
                    rules.extend(parsed);
                }
            }
        }
        rules
    }

    fn at_rule(&mut self, top_level: bool) -> Option<Rule> {
        let Some(Token::AtKeyword(name)) = self.bump() else { return None };
        let name = name.to_ascii_lowercase();
        let mut prelude = Vec::new();
        loop {
            match self.peek() {
                None => return None,
                Some(Token::Semicolon) => {
                    self.i += 1;
                    // @import must come before all other rules but @charset
                    // and @layer statements; @namespace right after them.
                    return match name.as_str() {
                        "import" if top_level && self.stage == 0 => import_rule(prelude, &self.ns),
                        "namespace" if top_level && self.stage < 2 => {
                            if let Some((prefix, url)) = namespace_rule(&prelude) {
                                self.ns.declare(prefix, url);
                                self.stage = 1;
                            }
                            None
                        }
                        "layer" => parse_layer_statement_names(&prelude).map(|names| Rule::Layer { names, rules: None }),
                        _ => None,
                    };
                }
                Some(Token::RBrace) => return None, // leave it for the enclosing block
                Some(Token::LBrace) => {
                    self.i += 1;
                    break;
                }
                Some(_) => prelude.extend(self.component_value()),
            }
        }
        match name.as_str() {
            "media" => Some(Rule::Media { query: prelude, rules: self.rules(false, true) }),
            "container" => Some(Rule::Container { query: prelude, rules: self.rules(false, true) }),
            "layer" => {
                let inner = self.rules(false, true);
                parse_layer_block_name(&prelude).map(|names| Rule::Layer { names, rules: Some(inner) })
            }
            "supports" => {
                let rules = self.rules(false, true);
                supports(&prelude, &self.ns).then_some(Rule::Group(rules))
            }
            "scope" => self.scope_rule(&prelude, None, false).map(Rule::Group),
            // CSS Transitions 2 §2.1: `@starting-style { ... }` takes no prelude;
            // style rules inside are flagged `starting_style = true` while name-defining
            // rules (`@keyframes`, `@font-face`, `@layer`, ...) apply unconditionally.
            "starting-style" => {
                if prelude.iter().any(|v| !v.is_whitespace()) {
                    self.skip_block();
                    None
                } else {
                    let mut rules = self.rules(false, true);
                    mark_starting_style(&mut rules);
                    Some(Rule::Group(rules))
                }
            }
            "font-face" => Some(Rule::FontFace(self.declarations())),
            "keyframes" | "-webkit-keyframes" => {
                let name = prelude.iter().find_map(|v| match v {
                    ComponentValue::Token(Token::Ident(n) | Token::Str(n)) => Some(n.clone()),
                    _ => None,
                });
                let frames = self.keyframes();
                name.map(|name| Rule::Keyframes { name, frames })
            }
            "property" => {
                let name = prelude.iter().find_map(|v| v.ident().filter(|n| n.starts_with("--")).map(str::to_string));
                let declarations = self.declarations_in(true);
                name.map(|name| Rule::Property { name, declarations })
            }
            "position-try" => {
                let words: Vec<&ComponentValue> = prelude.iter().filter(|v| !v.is_whitespace()).collect();
                let name = match words.as_slice() {
                    [v] => v.ident().filter(|n| n.starts_with("--")).map(str::to_string),
                    _ => None,
                };
                let declarations = self.declarations();
                name.map(|name| Rule::PositionTry { name, declarations })
            }
            "counter-style" => {
                let words: Vec<&ComponentValue> = prelude.iter().filter(|v| !v.is_whitespace()).collect();
                let name = match words.as_slice() {
                    [v] => v.ident().filter(|n| is_valid_counter_style_rule_name(n)).map(str::to_string),
                    _ => None,
                };
                let declarations = self.declarations();
                name.map(|name| Rule::CounterStyle { name, declarations })
            }
            "font-palette-values" => {
                let words: Vec<&ComponentValue> = prelude.iter().filter(|v| !v.is_whitespace()).collect();
                let name = match words.as_slice() {
                    [v] => v.ident().filter(|n| n.starts_with("--")).map(str::to_string),
                    _ => None,
                };
                let declarations = self.declarations();
                name.map(|name| Rule::FontPaletteValues { name, declarations, feature_values: None })
            }
            "font-feature-values" => {
                let Some(families) = parse_font_feature_values_families(&prelude) else {
                    self.skip_block();
                    return None;
                };
                let blocks = self.font_feature_values_blocks();
                Some(Rule::FontPaletteValues {
                    name: String::new(),
                    declarations: Vec::new(),
                    feature_values: Some(FontFeatureValuesRule { families, blocks }),
                })
            }
            _ => {
                // @keyframes, @page, @container, ...
                self.skip_block();
                None
            }
        }
    }

    /// A style rule, followed by the rules nested in it (CSS Nesting).
    fn qualified_rule(&mut self, nested: bool) -> Vec<Rule> {
        let mut prelude = Vec::new();
        loop {
            match self.peek() {
                None => return Vec::new(),
                // Inside a block, a `}` ends the block, not this (invalid) rule.
                Some(Token::RBrace) if nested => return Vec::new(),
                Some(Token::LBrace) => {
                    self.i += 1;
                    break;
                }
                Some(_) => prelude.extend(self.component_value()),
            }
        }
        let (declarations, nested) = self.style_block(&prelude, None);
        // CSS Syntax 3 / CSSWG #9336: a qualified rule whose prelude looks like
        // a custom property declaration (`--foo: ...`) is invalid and ignored.
        if looks_like_custom_property(&prelude) {
            return Vec::new();
        }
        // An invalid selector drops the whole rule, nested ones too.
        let Ok(selectors) = parse_selector_list_ns(&prelude, &self.ns) else { return Vec::new() };
        let mut out = vec![Rule::Style(StyleRule { selectors, declarations, starting_style: false })];
        out.extend(nested);
        out
    }

    /// Whether the current position is `<ident> <ws>* ':' <ws>* '{'` (a
    /// declaration whose value starts with a `{}` block, which can never be a
    /// valid nested selector).
    fn colon_brace_declaration_ahead(&self) -> bool {
        if !matches!(self.toks.get(self.i), Some(Token::Ident(_))) {
            return false;
        }
        let mut j = self.i + 1;
        while matches!(self.toks.get(j), Some(Token::Whitespace)) {
            j += 1;
        }
        if !matches!(self.toks.get(j), Some(Token::Colon)) {
            return false;
        }
        j += 1;
        while matches!(self.toks.get(j), Some(Token::Whitespace)) {
            j += 1;
        }
        matches!(self.toks.get(j), Some(Token::LBrace))
    }

    /// Whether a nested rule (rather than a declaration) starts here: a `{`
    /// comes before the end of a declaration.
    fn rule_ahead(&self) -> bool {
        let mut depth = 0i32;
        for t in &self.toks[self.i..] {
            match t {
                Token::LParen | Token::LBracket | Token::Function(_) => depth += 1,
                Token::RParen | Token::RBracket => depth -= 1,
                Token::LBrace if depth <= 0 => return true,
                Token::Semicolon | Token::RBrace if depth <= 0 => return false,
                _ => {}
            }
        }
        false
    }

    /// The body of `@scope [(start)] [to (end)] { ... }` (the `{` already
    /// consumed), with `parent` the selector of the style rule it is nested
    /// in, if any. Returns its rules with `:scope` resolved, or `None` when
    /// the prelude is invalid.
    fn scope_rule(&mut self, prelude: &[ComponentValue], parent: Option<&[ComponentValue]>, in_scope: bool) -> Option<Vec<Rule>> {
        use ComponentValue as CV;
        let where_scope = vec![
            CV::Token(Token::Colon),
            CV::Function { name: "where".into(), values: vec![CV::Token(Token::Colon), CV::Token(Token::Ident("scope".into()))] },
        ];
        let items: Vec<&CV> = prelude.iter().filter(|v| !v.is_whitespace()).collect();
        let is_to = |v: &CV| v.ident().is_some_and(|w| w.eq_ignore_ascii_case("to"));
        let (start, end) = match items.as_slice() {
            [] => (None, None),
            [CV::Block { open: '(', values: s }] => (Some(s), None),
            [CV::Block { open: '(', values: s }, to, CV::Block { open: '(', values: e }] if is_to(to) => (Some(s), Some(e)),
            [to, CV::Block { open: '(', values: e }] if is_to(to) => (None, Some(e)),
            _ => {
                self.skip_block();
                return None;
            }
        };
        let has_pseudo = |list: &[Selector]| list.iter().any(|s| s.compounds.iter().any(|c| c.pseudo_element));
        let root: Option<Vec<Selector>> = match (start, parent) {
            (Some(s), Some(p)) => {
                if s.iter().all(|v| v.is_whitespace()) {
                    self.skip_block();
                    return None;
                }
                let nested = nest_selector(p, s, None);
                let Ok(parsed) = parse_selector_list_ns(&nested, &self.ns) else {
                    self.skip_block();
                    return None;
                };
                if has_pseudo(&parsed) {
                    self.skip_block();
                    return None;
                }
                Some(parsed)
            }
            (Some(s), None) => {
                if s.iter().all(|v| v.is_whitespace()) {
                    self.skip_block();
                    return None;
                }
                let parsed = if in_scope {
                    let nested = nest_selector(&where_scope, s, Some(&where_scope));
                    parse_selector_list_ns(&nested, &self.ns)
                } else {
                    parse_selector_list_ns(s, &self.ns)
                };
                let Ok(parsed) = parsed else {
                    self.skip_block();
                    return None;
                };
                if has_pseudo(&parsed) {
                    self.skip_block();
                    return None;
                }
                Some(parsed)
            }
            (None, Some(p)) => {
                let Ok(parsed) = parse_selector_list_ns(p, &self.ns) else {
                    self.skip_block();
                    return None;
                };
                Some(parsed)
            }
            (None, None) => None, // Implicit scope: owning `<style>`'s parent.
        };
        let limit: Option<Vec<Selector>> = match end {
            Some(e) => {
                if e.iter().all(|v| v.is_whitespace()) {
                    self.skip_block();
                    return None;
                }
                let rel = scope_end_selector(&where_scope, e);
                let Ok(parsed) = parse_selector_list_ns(&rel, &self.ns) else {
                    self.skip_block();
                    return None;
                };
                if has_pseudo(&parsed) {
                    self.skip_block();
                    return None;
                }
                Some(parsed)
            }
            None => None,
        };
        // Inside `@scope`, `&` represents `:where(:scope)` (0 specificity per
        // CSS Cascade 6 / CSSWG #9740), matching the scoping root without adding
        // `<scope-start>` specificity.
        let scope_amp = where_scope.clone();
        let (decls, mut rules) = self.style_block(&where_scope, Some(&scope_amp));
        if !decls.is_empty() {
            let selectors = parse_selector_list_ns(&where_scope, &self.ns).ok()?;
            rules.insert(0, Rule::Style(StyleRule { selectors, declarations: decls, starting_style: false }));
        }
        fn rewrite(rules: &mut [Rule], root: &Option<Vec<Selector>>, limit: &Option<Vec<Selector>>) {
            for rule in rules {
                match rule {
                    Rule::Style(s) => s.selectors.iter_mut().for_each(|sel| scope_selector_layer(sel, root.clone(), limit.clone(), false)),
                    Rule::Media { rules, .. } | Rule::Group(rules) | Rule::Container { rules, .. } | Rule::Layer { rules: Some(rules), .. } => rewrite(rules, root, limit),
                    _ => {}
                }
            }
        }
        rewrite(&mut rules, &root, &limit);
        Some(rules)
    }

    /// The inside of a style rule whose selector is `parent`, up to its
    /// closing `}`: its declarations, and its nested rules flattened into
    /// rules of their own. In the body of an `@scope` (`scope_amp.is_some()`),
    /// `&` expands to `scope_amp`, leading combinators prepend `parent`
    /// (`:where(:scope)`), and plain selectors stay bare.
    fn style_block(&mut self, parent: &[ComponentValue], scope_amp: Option<&[ComponentValue]>) -> (Vec<Declaration>, Vec<Rule>) {
        let mut declarations = Vec::new();
        let mut trailing_decls = Vec::new();
        let mut rules = Vec::new();
        let flush_trailing = |trailing: &mut Vec<Declaration>, rules: &mut Vec<Rule>, ns: &Namespaces| {
            if !trailing.is_empty() {
                if let Ok(selectors) = parse_selector_list_ns(parent, ns) {
                    rules.push(Rule::Style(StyleRule { selectors, declarations: std::mem::take(trailing), starting_style: false }));
                } else {
                    trailing.clear();
                }
            }
        };
        loop {
            match self.peek() {
                None => break,
                Some(Token::RBrace) => {
                    self.i += 1;
                    break;
                }
                Some(Token::Whitespace | Token::Semicolon) => self.i += 1,
                Some(Token::AtKeyword(name)) => {
                    flush_trailing(&mut trailing_decls, &mut rules, &self.ns);
                    let name = name.to_ascii_lowercase();
                    self.i += 1;
                    let mut prelude = Vec::new();
                    let mut has_block = false;
                    loop {
                        match self.peek() {
                            None | Some(Token::RBrace) => break,
                            Some(Token::Semicolon) => {
                                self.i += 1;
                                break;
                            }
                            Some(Token::LBrace) => {
                                self.i += 1;
                                has_block = true;
                                break;
                            }
                            Some(_) => prelude.extend(self.component_value()),
                        }
                    }
                    if !has_block {
                        if name == "layer" {
                            if let Some(names) = parse_layer_statement_names(&prelude) {
                                rules.push(Rule::Layer { names, rules: None });
                            }
                        }
                        continue;
                    }
                    if name == "scope" {
                        let in_scope = scope_amp.is_some();
                        let enclosing = if in_scope { None } else { Some(parent) };
                        if let Some(scoped) = self.scope_rule(&prelude, enclosing, in_scope) {
                            rules.push(Rule::Group(scoped));
                        }
                        continue;
                    }
                    // Name-defining at-rules inside `@scope` or nested blocks
                    // (CSS Cascade 6 §2.5: unaffected by enclosing `@scope`).
                    match name.as_str() {
                        "font-face" => {
                            rules.push(Rule::FontFace(self.declarations()));
                            continue;
                        }
                        "keyframes" | "-webkit-keyframes" => {
                            let kf_name = prelude.iter().find_map(|v| match v {
                                ComponentValue::Token(Token::Ident(n) | Token::Str(n)) => Some(n.clone()),
                                _ => None,
                            });
                            let frames = self.keyframes();
                            if let Some(kf_name) = kf_name {
                                rules.push(Rule::Keyframes { name: kf_name, frames });
                            }
                            continue;
                        }
                        "property" => {
                            let prop_name = prelude.iter().find_map(|v| v.ident().filter(|n| n.starts_with("--")).map(str::to_string));
                            let declarations = self.declarations_in(true);
                            if let Some(prop_name) = prop_name {
                                rules.push(Rule::Property { name: prop_name, declarations });
                            }
                            continue;
                        }
                        "position-try" => {
                            let words: Vec<&ComponentValue> = prelude.iter().filter(|v| !v.is_whitespace()).collect();
                            let try_name = match words.as_slice() {
                                [v] => v.ident().filter(|n| n.starts_with("--")).map(str::to_string),
                                _ => None,
                            };
                            let declarations = self.declarations();
                            if let Some(try_name) = try_name {
                                rules.push(Rule::PositionTry { name: try_name, declarations });
                            }
                            continue;
                        }
                        "counter-style" => {
                            let words: Vec<&ComponentValue> = prelude.iter().filter(|v| !v.is_whitespace()).collect();
                            let cs_name = match words.as_slice() {
                                [v] => v.ident().filter(|n| is_valid_counter_style_rule_name(n)).map(str::to_string),
                                _ => None,
                            };
                            let declarations = self.declarations();
                            if let Some(cs_name) = cs_name {
                                rules.push(Rule::CounterStyle { name: cs_name, declarations });
                            }
                            continue;
                        }
                        "font-palette-values" => {
                            let words: Vec<&ComponentValue> = prelude.iter().filter(|v| !v.is_whitespace()).collect();
                            let fp_name = match words.as_slice() {
                                [v] => v.ident().filter(|n| n.starts_with("--")).map(str::to_string),
                                _ => None,
                            };
                            let declarations = self.declarations();
                            if let Some(fp_name) = fp_name {
                                rules.push(Rule::FontPaletteValues { name: fp_name, declarations, feature_values: None });
                            }
                            continue;
                        }
                        _ => {}
                    }
                    // A conditional group inside a style rule holds
                    // declarations for the same elements, and more rules.
                    let (decls, nested) = self.style_block(parent, scope_amp);
                    let mut inner = Vec::new();
                    if !decls.is_empty() {
                        if let Ok(selectors) = parse_selector_list_ns(parent, &self.ns) {
                            inner.push(Rule::Style(StyleRule { selectors, declarations: decls, starting_style: false }));
                        }
                    }
                    inner.extend(nested);
                    match name.as_str() {
                        "media" => rules.push(Rule::Media { query: prelude, rules: inner }),
                        "supports" if supports(&prelude, &self.ns) => rules.push(Rule::Group(inner)),
                        "layer" => {
                            if let Some(names) = parse_layer_block_name(&prelude) {
                                rules.push(Rule::Layer { names, rules: Some(inner) });
                            }
                        }
                        "container" => rules.push(Rule::Container { query: prelude, rules: inner }),
                        "starting-style" if prelude.iter().all(|v| v.is_whitespace()) => {
                            mark_starting_style(&mut inner);
                            rules.push(Rule::Group(inner));
                        }
                        _ => {}
                    }
                }
                // `--x: { ... }` is a declaration, not a nested rule.
                Some(Token::Ident(n)) if n.starts_with("--") && self.toks[self.i + 1..].iter().find(|t| **t != Token::Whitespace) == Some(&Token::Colon) => {
                    let values = self.values_until_semicolon();
                    if let Some(d) = build_declaration(values) {
                        if rules.is_empty() { declarations.push(d); } else { trailing_decls.push(d); }
                    }
                }
                // `prop: { ... }` cannot be a nested selector; parse as a declaration
                // so whole-value `{ var(--x) }` succeeds and invalid `{ var(--x) } A;`
                // consumes to `;` without corrupting following declarations.
                Some(Token::Ident(_)) if self.colon_brace_declaration_ahead() => {
                    let values = self.values_until_semicolon();
                    if let Some(d) = build_declaration(values) {
                        if rules.is_empty() { declarations.push(d); } else { trailing_decls.push(d); }
                    }
                }
                Some(_) if self.rule_ahead() => {
                    flush_trailing(&mut trailing_decls, &mut rules, &self.ns);
                    let mut prelude = Vec::new();
                    while let Some(t) = self.peek() {
                        if *t == Token::LBrace {
                            self.i += 1;
                            break;
                        }
                        prelude.extend(self.component_value());
                    }
                    let selector = nest_selector(parent, &prelude, scope_amp);
                    // Each comma-separated part of a nested selector gets its
                    // own copy of `:is(parent)`, so `a{,{,{,{...` doubles the
                    // selector at every level (found by fuzz_css: 50 bytes
                    // took 4 GB). Past a size no real style sheet reaches,
                    // drop the rule and everything nested in it.
                    if values_size(&selector) > MAX_NESTED_SELECTOR {
                        self.skip_block();
                        continue;
                    }
                    let (decls, nested) = self.style_block(&selector, None);
                    if let Ok(selectors) = parse_selector_list_ns(&selector, &self.ns) {
                        rules.push(Rule::Style(StyleRule { selectors, declarations: decls, starting_style: false }));
                    }
                    rules.extend(nested);
                }
                Some(Token::Ident(_)) => {
                    let values = self.values_until_semicolon();
                    if let Some(d) = build_declaration(values) {
                        if rules.is_empty() { declarations.push(d); } else { trailing_decls.push(d); }
                    }
                }
                Some(_) => {
                    self.values_until_semicolon();
                }
            }
        }
        flush_trailing(&mut trailing_decls, &mut rules, &self.ns);
        (declarations, rules)
    }

    /// The keyframes inside `@keyframes { ... }`, up to its closing brace.
    fn keyframes(&mut self) -> Vec<(Vec<f32>, Vec<Declaration>)> {
        let mut out = Vec::new();
        loop {
            // `<keyframe-selector>#`: from, to or a percentage in 0..=100%;
            // a keyframe whose selector list is invalid is dropped.
            let mut offsets = Vec::new();
            let mut valid = true;
            let mut want_offset = true;
            loop {
                match self.peek() {
                    None => return out,
                    Some(Token::RBrace) => {
                        self.i += 1;
                        return out;
                    }
                    Some(Token::LBrace) => {
                        self.i += 1;
                        break;
                    }
                    _ => {}
                }
                let offset = match self.component_value() {
                    Some(ComponentValue::Token(Token::Whitespace)) => continue,
                    Some(ComponentValue::Token(Token::Comma)) => {
                        valid &= !want_offset;
                        want_offset = true;
                        continue;
                    }
                    Some(ComponentValue::Token(Token::Ident(w))) if w.eq_ignore_ascii_case("from") => Some(0.0),
                    Some(ComponentValue::Token(Token::Ident(w))) if w.eq_ignore_ascii_case("to") => Some(1.0),
                    Some(ComponentValue::Token(Token::Percentage(p))) if (0.0..=100.0).contains(&p) => Some(p / 100.0),
                    _ => None,
                };
                match offset {
                    Some(o) if want_offset => offsets.push(o),
                    _ => valid = false,
                }
                want_offset = false;
            }
            let declarations = self.declarations();
            if valid && !want_offset {
                out.push((offsets, declarations));
            }
        }
    }

    /// Parse the inner `@stylistic` / `@styleset` / `@character-variant` /
    /// `@swash` / `@ornaments` / `@annotation` blocks of `@font-feature-values`.
    fn font_feature_values_blocks(&mut self) -> Vec<(String, Vec<(String, Vec<u32>)>)> {
        let mut blocks = Vec::new();
        loop {
            match self.peek() {
                None => return blocks,
                Some(Token::RBrace) => {
                    self.i += 1;
                    return blocks;
                }
                Some(Token::Whitespace | Token::Semicolon) => {
                    self.i += 1;
                }
                Some(Token::AtKeyword(_)) => {
                    let Some(Token::AtKeyword(raw_kind)) = self.bump() else { continue };
                    let kind = raw_kind.to_ascii_lowercase();
                    let mut has_prelude = false;
                    loop {
                        match self.peek() {
                            None => return blocks,
                            Some(Token::RBrace) => return blocks,
                            Some(Token::Semicolon) => {
                                self.i += 1;
                                has_prelude = true;
                                break;
                            }
                            Some(Token::LBrace) => {
                                self.i += 1;
                                break;
                            }
                            _ => {
                                if let Some(cv) = self.component_value() {
                                    if !cv.is_whitespace() {
                                        has_prelude = true;
                                    }
                                }
                            }
                        }
                    }
                    let valid_kind = matches!(
                        kind.as_str(),
                        "stylistic" | "styleset" | "character-variant" | "swash" | "ornaments" | "annotation"
                    );
                    if has_prelude || !valid_kind {
                        if !has_prelude || matches!(self.toks.get(self.i.saturating_sub(1)), Some(Token::LBrace)) {
                            self.skip_block();
                        }
                        continue;
                    }
                    let entries = self.font_feature_value_entries(&kind);
                    blocks.push((kind, entries));
                }
                Some(Token::LBrace) => {
                    self.i += 1;
                    self.skip_block();
                }
                Some(_) => {
                    // Ignore non-at-rule declarations (such as `font-display: swap;`) inside `@font-feature-values`.
                    while let Some(t) = self.peek() {
                        match t {
                            Token::Semicolon => {
                                self.i += 1;
                                break;
                            }
                            Token::RBrace => break,
                            Token::LBrace => {
                                self.i += 1;
                                self.skip_block();
                                break;
                            }
                            _ => {
                                self.component_value();
                            }
                        }
                    }
                }
            }
        }
    }

    fn font_feature_value_entries(&mut self, kind: &str) -> Vec<(String, Vec<u32>)> {
        let mut entries = Vec::new();
        loop {
            match self.peek() {
                None => return entries,
                Some(Token::RBrace) => {
                    self.i += 1;
                    return entries;
                }
                Some(Token::Whitespace | Token::Semicolon) => {
                    self.i += 1;
                }
                Some(Token::Ident(_)) => {
                    let Some(Token::Ident(alias)) = self.bump() else { continue };
                    while matches!(self.peek(), Some(Token::Whitespace)) {
                        self.i += 1;
                    }
                    if !matches!(self.peek(), Some(Token::Colon)) {
                        // Invalid declaration: skip to `;` or `}`.
                        while let Some(t) = self.peek() {
                            match t {
                                Token::Semicolon => {
                                    self.i += 1;
                                    break;
                                }
                                Token::RBrace => break,
                                _ => {
                                    self.component_value();
                                }
                            }
                        }
                        continue;
                    }
                    self.i += 1; // consume ':'
                    let mut vals = Vec::new();
                    let mut valid = !matches!(
                        alias.to_ascii_lowercase().as_str(),
                        "initial" | "inherit" | "unset" | "revert" | "revert-layer" | "default"
                    );
                    loop {
                        match self.peek() {
                            None | Some(Token::RBrace) => break,
                            Some(Token::Semicolon) => {
                                self.i += 1;
                                break;
                            }
                            _ => match self.component_value() {
                                Some(ComponentValue::Token(Token::Whitespace)) => {}
                                Some(ComponentValue::Token(Token::Number(n, true))) if n >= 0.0 && n <= u32::MAX as f32 => {
                                    vals.push(n as u32);
                                }
                                _ => valid = false,
                            },
                        }
                    }
                    let count_ok = match kind {
                        "styleset" => !vals.is_empty(),
                        "character-variant" => vals.len() == 1 || vals.len() == 2,
                        _ => vals.len() == 1,
                    };
                    if valid && count_ok {
                        entries.push((alias, vals));
                    }
                }
                Some(_) => {
                    while let Some(t) = self.peek() {
                        match t {
                            Token::Semicolon => {
                                self.i += 1;
                                break;
                            }
                            Token::RBrace => break,
                            Token::LBrace => {
                                self.i += 1;
                                self.skip_block();
                                break;
                            }
                            _ => {
                                self.component_value();
                            }
                        }
                    }
                }
            }
        }
    }

    /// Declarations up to a closing `}` (consumed) or the end of input.
    fn declarations(&mut self) -> Vec<Declaration> {
        self.declarations_in(false)
    }

    fn declarations_in(&mut self, in_property: bool) -> Vec<Declaration> {
        let mut out = Vec::new();
        loop {
            match self.peek() {
                None => break,
                Some(Token::RBrace) => {
                    self.i += 1;
                    break;
                }
                Some(Token::Whitespace | Token::Semicolon) => self.i += 1,
                Some(Token::AtKeyword(_)) => {
                    self.at_rule(false);
                }
                Some(Token::Ident(_)) => {
                    let values = self.values_until_semicolon();
                    if let Some(d) = build_declaration_in(values, in_property) {
                        out.push(d);
                    }
                }
                Some(_) => {
                    // Not a declaration (e.g. a nested rule): skip it.
                    self.values_until_semicolon();
                }
            }
        }
        out
    }

    /// Component values up to a `;` (consumed) or `}` (not consumed).
    fn values_until_semicolon(&mut self) -> Vec<ComponentValue> {
        let mut out = Vec::new();
        loop {
            match self.peek() {
                None | Some(Token::RBrace) => break,
                Some(Token::Semicolon) => {
                    self.i += 1;
                    break;
                }
                Some(_) => out.extend(self.component_value()),
            }
        }
        out
    }
}

/// Make a `<scope-end>` selector list relative to `:scope` (CSS Cascade 6 §2.5.1).
fn scope_end_selector(where_scope: &[ComponentValue], end: &[ComponentValue]) -> Vec<ComponentValue> {
    fn mentions_scope(values: &[ComponentValue]) -> bool {
        values.windows(2).any(|w| w[0] == ComponentValue::Token(Token::Colon) && w[1].ident().is_some_and(|n| n.eq_ignore_ascii_case("scope")))
            || values.iter().any(|v| matches!(v, ComponentValue::Function { values, .. } if mentions_scope(values)))
    }
    fn replace_amp(values: &[ComponentValue], with: &[ComponentValue], found: &mut bool) -> Vec<ComponentValue> {
        let mut out = Vec::with_capacity(values.len());
        for v in values {
            match v {
                ComponentValue::Token(Token::Delim('&')) => {
                    *found = true;
                    out.extend(with.iter().cloned());
                }
                ComponentValue::Function { name, values } => out.push(ComponentValue::Function { name: name.clone(), values: replace_amp(values, with, found) }),
                other => out.push(other.clone()),
            }
        }
        out
    }
    let mut out = Vec::new();
    for (i, part) in end.split(|v| *v == ComponentValue::Token(Token::Comma)).enumerate() {
        if i > 0 {
            out.push(ComponentValue::Token(Token::Comma));
        }
        let mut found = false;
        let replaced = replace_amp(part, where_scope, &mut found);
        if !found && !mentions_scope(part) {
            out.extend(where_scope.iter().cloned());
            out.push(ComponentValue::Token(Token::Whitespace));
        }
        out.extend(replaced);
    }
    out
}

/// Largest expanded selector (in component values, counted through
/// functions and blocks) a nested style rule may have. Five levels of three
/// comma-separated selectors each come to a few thousand.
const MAX_NESTED_SELECTOR: usize = 50_000;

/// Component values in `values`, counting the insides of functions and blocks.
fn values_size(values: &[ComponentValue]) -> usize {
    values.iter().map(|v| match v {
        ComponentValue::Function { values, .. } | ComponentValue::Block { values, .. } => 1 + values_size(values),
        _ => 1,
    }).sum()
}

/// A nested rule's selector made absolute: `&` stands for the parent
/// (as `:is(parent)`), and a selector without one is a descendant of it.
/// When `scope_amp` is `Some(amp_rep)` (direct child of `@scope`), `&` stands
/// for `amp_rep` (`:is(<scope-start>):where(:scope)` or `:where(:scope)`),
/// leading combinators (`>`, `+`, `~`) get `parent` (`:where(:scope)`)
/// prepended, and plain selectors stay bare (scope membership is enforced by
/// `ScopeLayer`).
fn nest_selector(parent: &[ComponentValue], child: &[ComponentValue], scope_amp: Option<&[ComponentValue]>) -> Vec<ComponentValue> {
    let owned_rep: Vec<ComponentValue>;
    let replacement: &[ComponentValue] = match scope_amp {
        Some(rep) => rep,
        None => {
            owned_rep = vec![ComponentValue::Token(Token::Colon), ComponentValue::Function { name: "is".into(), values: parent.to_vec() }];
            &owned_rep
        }
    };
    fn replace(values: &[ComponentValue], with: &[ComponentValue], found: &mut bool) -> Vec<ComponentValue> {
        let mut out = Vec::with_capacity(values.len());
        for v in values {
            match v {
                ComponentValue::Token(Token::Delim('&')) => {
                    *found = true;
                    out.extend(with.iter().cloned());
                }
                ComponentValue::Function { name, values } => out.push(ComponentValue::Function { name: name.clone(), values: replace(values, with, found) }),
                other => out.push(other.clone()),
            }
        }
        out
    }
    let mut out = Vec::new();
    for (i, part) in child.split(|v| *v == ComponentValue::Token(Token::Comma)).enumerate() {
        if i > 0 {
            out.push(ComponentValue::Token(Token::Comma));
        }
        let mut found = false;
        let replaced = replace(part, replacement, &mut found);
        let leading_comb = part.iter().find(|v| !v.is_whitespace()).is_some_and(|v| matches!(v, ComponentValue::Token(Token::Delim('>' | '+' | '~'))));
        if scope_amp.is_some() {
            if leading_comb {
                out.extend(parent.iter().cloned());
                out.push(ComponentValue::Token(Token::Whitespace));
            }
        } else if !found || leading_comb {
            out.extend(replacement.iter().cloned());
            out.push(ComponentValue::Token(Token::Whitespace));
        }
        out.extend(replaced);
    }
    out
}

/// `a.b, c` in `@layer a.b, c`: dotted names, as written.
fn is_valid_counter_style_rule_name(name: &str) -> bool {
    !name.is_empty()
        && !matches!(
            name.to_ascii_lowercase().as_str(),
            "none"
                | "initial"
                | "inherit"
                | "unset"
                | "revert"
                | "revert-layer"
                | "default"
                | "decimal"
                | "disc"
                | "square"
                | "circle"
                | "disclosure-open"
                | "disclosure-closed"
        )
}

fn parse_font_feature_values_families(prelude: &[ComponentValue]) -> Option<Vec<String>> {
    let mut families = Vec::new();
    for part in prelude.split(|v| matches!(v, ComponentValue::Token(Token::Comma))) {
        let items: Vec<&ComponentValue> = part.iter().filter(|v| !v.is_whitespace()).collect();
        if items.is_empty() {
            return None;
        }
        if items.len() == 1 {
            if let ComponentValue::Token(Token::Str(s)) = items[0] {
                families.push(s.clone());
                continue;
            }
            if let ComponentValue::Token(Token::Ident(w)) = items[0] {
                if matches!(
                    w.to_ascii_lowercase().as_str(),
                    "initial"
                        | "inherit"
                        | "unset"
                        | "revert"
                        | "revert-layer"
                        | "default"
                        | "serif"
                        | "sans-serif"
                        | "cursive"
                        | "fantasy"
                        | "monospace"
                        | "system-ui"
                        | "ui-serif"
                        | "ui-sans-serif"
                        | "ui-monospace"
                        | "ui-rounded"
                        | "math"
                        | "emoji"
                        | "fangsong"
                        | "-webkit-body"
                ) {
                    return None;
                }
                families.push(w.clone());
                continue;
            }
            return None;
        }
        let mut words = Vec::with_capacity(items.len());
        for item in items {
            if let ComponentValue::Token(Token::Ident(w)) = item {
                words.push(w.as_str());
            } else {
                return None;
            }
        }
        families.push(words.join(" "));
    }
    (!families.is_empty()).then_some(families)
}

fn is_valid_layer_ident(name: &str) -> bool {
    !name.is_empty()
        && !matches!(
            name.to_ascii_lowercase().as_str(),
            "initial" | "inherit" | "unset" | "revert" | "revert-layer"
        )
}

/// Parse a single `<layer-name> = <ident> [ '.' <ident> ]*` (CSS Cascade 5 §6.4.2).
/// Rejects CSS-wide keywords, empty segments (`a..b`, `.a`, `a.`), whitespace
/// around `.`, and any unexpected tokens.
fn parse_layer_name(tokens: &[ComponentValue]) -> Option<String> {
    let start = tokens.iter().position(|v| !v.is_whitespace())?;
    let end = tokens.iter().rposition(|v| !v.is_whitespace())?;
    let slice = &tokens[start..=end];
    let mut name = String::new();
    let mut expect_ident = true;
    for v in slice {
        if expect_ident {
            let seg = v.ident()?;
            if !is_valid_layer_ident(seg) {
                return None;
            }
            name.push_str(seg);
            expect_ident = false;
        } else {
            if *v != ComponentValue::Token(Token::Delim('.')) {
                return None;
            }
            name.push('.');
            expect_ident = true;
        }
    }
    if expect_ident { None } else { Some(name) }
}

/// Parse `<layer-name>#` for `@layer a, b;` statements. Must contain at least one valid name.
fn parse_layer_statement_names(prelude: &[ComponentValue]) -> Option<Vec<String>> {
    let mut names = Vec::new();
    for part in prelude.split(|v| *v == ComponentValue::Token(Token::Comma)) {
        names.push(parse_layer_name(part)?);
    }
    (!names.is_empty()).then_some(names)
}

/// Parse `<layer-name>?` for `@layer [name] { ... }` blocks (0 or 1 valid name, never comma-separated).
fn parse_layer_block_name(prelude: &[ComponentValue]) -> Option<Vec<String>> {
    if prelude.iter().all(|v| v.is_whitespace()) {
        return Some(Vec::new());
    }
    parse_layer_name(prelude).map(|n| vec![n])
}

/// `@namespace svg url(http://www.w3.org/2000/svg);` / `@namespace "...";`:
/// the prefix (none for the default namespace) and the URL.
fn namespace_rule(prelude: &[ComponentValue]) -> Option<(Option<String>, String)> {
    let items: Vec<&ComponentValue> = prelude.iter().filter(|v| !v.is_whitespace()).collect();
    let url = |v: &ComponentValue| match v {
        ComponentValue::Token(Token::Str(s) | Token::Url(s)) => Some(s.clone()),
        ComponentValue::Function { name, values } if name == "url" => match values.iter().filter(|v| !v.is_whitespace()).collect::<Vec<_>>().as_slice() {
            [ComponentValue::Token(Token::Str(s))] => Some(s.clone()),
            _ => None,
        },
        _ => None,
    };
    match items.as_slice() {
        [u] => Some((None, url(u)?)),
        [ComponentValue::Token(Token::Ident(p)), u] => Some((Some(p.clone()), url(u)?)),
        _ => None,
    }
}

/// `@import [ <url> | <string> ] [ layer | layer(<layer-name>) ]? [ supports( [ <supports-condition> | <declaration> ] ) ]? <media-query-list>? ;`
fn import_rule(prelude: Vec<ComponentValue>, ns: &Namespaces) -> Option<Rule> {
    let mut i = 0;
    while prelude.get(i).is_some_and(ComponentValue::is_whitespace) {
        i += 1;
    }
    let url = match prelude.get(i)? {
        ComponentValue::Token(Token::Str(s)) | ComponentValue::Token(Token::Url(s)) => s.clone(),
        ComponentValue::Function { name, values } if name.eq_ignore_ascii_case("url") => {
            let items: Vec<&ComponentValue> = values.iter().filter(|v| !v.is_whitespace()).collect();
            match items.as_slice() {
                [ComponentValue::Token(Token::Str(s))] => s.clone(),
                _ => return None,
            }
        }
        _ => return None,
    };
    i += 1;
    while prelude.get(i).is_some_and(ComponentValue::is_whitespace) {
        i += 1;
    }
    let layer = match prelude.get(i) {
        Some(v) if v.ident().is_some_and(|w| w.eq_ignore_ascii_case("layer")) => {
            i += 1;
            Some(None)
        }
        Some(ComponentValue::Function { name, values }) if name.eq_ignore_ascii_case("layer") => {
            let name = parse_layer_name(values)?;
            i += 1;
            Some(Some(name))
        }
        _ => None,
    };
    while prelude.get(i).is_some_and(ComponentValue::is_whitespace) {
        i += 1;
    }
    let supports_val = match prelude.get(i) {
        Some(ComponentValue::Function { name, values }) if name.eq_ignore_ascii_case("supports") => {
            let holds = if let Some(b) = supports_condition(values, ns) {
                b
            } else {
                let inner: Vec<&ComponentValue> = values.iter().filter(|v| !v.is_whitespace()).collect();
                if matches!(inner.as_slice(), [ComponentValue::Token(Token::Ident(_)), ComponentValue::Token(Token::Colon), ..]) {
                    supports_declaration(values)
                } else {
                    return None;
                }
            };
            i += 1;
            Some(holds)
        }
        _ => None,
    };
    let mut media = prelude[i..].to_vec();
    trim_whitespace(&mut media);
    Some(Rule::Import { url, layer, supports: supports_val, media })
}

/// Whether `text` contains any of `chars` outside strings and comments
/// (and, when `top_level` is true, only outside `()`, `[]`, `{}`).
fn has_unquoted_char(text: &str, chars: &[char], top_level: bool) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut quote: Option<u8> = None;
    let mut depth = 0i32;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        if b == b'\\' {
            i += 2;
            continue;
        }
        if b == b'"' || b == b'\'' {
            quote = Some(b);
            i += 1;
            continue;
        }
        if (!top_level || depth == 0) && chars.contains(&(b as char)) {
            return true;
        }
        match b {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = (depth - 1).max(0),
            _ => {}
        }
        i += 1;
    }
    false
}

/// `CSS.supports(conditionText)`: true when the text is a supports
/// condition that holds, or a declaration we support (CSS Conditional 3
/// §8.1 tries the text as it is, then wrapped in parentheses).
pub fn supports_text(text: &str) -> bool {
    if has_unquoted_char(text, &['{', '}', ';'], false) {
        return false;
    }
    let holds = |cond: &str| matches!(parse_stylesheet(&format!("@supports {cond} {{a{{}}}}")).rules.as_slice(), [Rule::Group(_)]);
    holds(text) || holds(&format!("({text})"))
}

/// `CSS.supports(property, value)` (CSS Conditional 3 §8.1).
pub fn supports_property(property: &str, value: &str) -> bool {
    let prop = property.trim();
    if prop.is_empty() || prop.contains(|c: char| c.is_ascii_whitespace() || matches!(c, '(' | ')' | ':' | ';' | '{' | '}')) {
        return false;
    }
    if has_unquoted_char(value, &[';'], true) {
        return false;
    }
    let decls = parse_declarations(&format!("{prop}: {value}"));
    let [decl] = decls.as_slice() else { return false };
    if !decl.name.eq_ignore_ascii_case(prop) {
        return false;
    }
    if decl.name.starts_with("--") {
        return true;
    }
    if decl.important {
        return false;
    }
    if let Some(valid) = declaration_valid(&decl.name, &decl.value) {
        return valid;
    }
    supports_text(&format!("({prop}: {value})"))
}

/// Evaluate an `@supports` condition (CSS Conditional 3-5). A prelude that
/// does not follow the grammar (such as `and` and `or` mixed without
/// parentheses) makes the rule fail.
fn supports(cond: &[ComponentValue], ns: &Namespaces) -> bool {
    supports_condition(cond, ns).unwrap_or(false)
}

/// `not <in-parens> | <in-parens> [and <in-parens>]* | <in-parens> [or <in-parens>]*`;
/// `None` when it does not parse.
fn supports_condition(cond: &[ComponentValue], ns: &Namespaces) -> Option<bool> {
    let items: Vec<&ComponentValue> = cond.iter().filter(|v| !v.is_whitespace()).collect();
    let keyword = |v: &ComponentValue, w: &str| v.ident().is_some_and(|i| i.eq_ignore_ascii_case(w));
    match items.as_slice() {
        [] => None,
        [not, rest] if keyword(not, "not") => Some(!supports_in_parens(rest, ns)?),
        [first, rest @ ..] => {
            let mut result = supports_in_parens(first, ns)?;
            let mut op = None;
            for pair in rest.chunks(2) {
                let [word, operand] = pair else { return None };
                let and = if keyword(word, "and") {
                    true
                } else if keyword(word, "or") {
                    false
                } else {
                    return None;
                };
                if op.is_some_and(|o| o != and) {
                    return None;
                }
                op = Some(and);
                let v = supports_in_parens(operand, ns)?;
                result = if and { result && v } else { result || v };
            }
            Some(result)
        }
    }
}

/// `( <condition> ) | ( <declaration> ) | <feature function> | <general-enclosed>`.
/// General-enclosed (anything else in parentheses, or an unknown function) is false.
fn supports_in_parens(v: &ComponentValue, ns: &Namespaces) -> Option<bool> {
    let non_ws = |values: &[ComponentValue]| values.iter().filter(|v| !v.is_whitespace()).cloned().collect::<Vec<_>>();
    match v {
        ComponentValue::Block { open: '(', values } => {
            if let Some(r) = supports_condition(values, ns) {
                return Some(r);
            }
            let inner = non_ws(values);
            Some(matches!(inner.as_slice(), [ComponentValue::Token(Token::Ident(_)), ComponentValue::Token(Token::Colon), ..]) && supports_declaration(values))
        }
        ComponentValue::Function { name, values } => Some(match name.as_str() {
            // One complex selector, not a list; unforgiving per CSS Conditional 4 §3.
            "selector" => !values.contains(&ComponentValue::Token(Token::Comma)) && parse_selector_list_strict_ns(values, ns).is_ok(),
            // What slop_font can load and use.
            "font-format" => matches!(non_ws(values).as_slice(), [ComponentValue::Token(Token::Ident(f))]
                if matches!(f.to_ascii_lowercase().as_str(), "truetype" | "opentype" | "woff" | "woff2" | "collection")),
            "font-tech" => matches!(non_ws(values).as_slice(), [ComponentValue::Token(Token::Ident(t))]
                if matches!(t.to_ascii_lowercase().as_str(),
                    "features-opentype" | "variations" | "palettes"
                        | "color-colrv0" | "color-colrv1" | "color-cbdt" | "color-sbix")),
            // CSS Conditional 5: the at-rules this parser understands.
            "at-rule" => matches!(non_ws(values).as_slice(), [ComponentValue::Token(Token::AtKeyword(k))]
                if matches!(k.to_ascii_lowercase().as_str(),
                    "media" | "supports" | "layer" | "container" | "keyframes" | "font-face" | "font-palette-values"
                        | "property" | "position-try" | "import" | "counter-style"
                        | "namespace" | "scope" | "starting-style" | "view-transition" | "charset")),
            _ => false,
        }),
        _ => None,
    }
}

/// Properties and values a page might feature-test for that we do not have.
/// Checks a declaration's value against its property's grammar.
pub type DeclarationValidator = fn(name: &str, value: &[ComponentValue]) -> bool;

static VALIDATOR: std::sync::OnceLock<DeclarationValidator> = std::sync::OnceLock::new();

/// Install the property grammars `@supports` and `CSS.supports` check
/// declarations against (the style system has them; once per process).
/// Without one, any declaration of a property not known to be missing holds.
pub fn set_declaration_validator(validator: DeclarationValidator) {
    let _ = VALIDATOR.set(validator);
}

/// Whether a declaration's value is valid, by the installed grammars.
pub fn declaration_valid(name: &str, value: &[ComponentValue]) -> Option<bool> {
    VALIDATOR.get().map(|v| v(name, value))
}

fn supports_declaration(values: &[ComponentValue]) -> bool {
    // It must be a declaration at all: a value, unless a custom property.
    let Some(decl) = build_declaration(values.iter().skip_while(|v| v.is_whitespace()).cloned().collect()) else { return false };
    if decl.name.starts_with("--") {
        return true;
    }
    if let Some(valid) = declaration_valid(&decl.name, &decl.value) {
        return valid;
    }
    let mut name = String::new();
    let mut text = String::new();
    for v in values {
        match v {
            ComponentValue::Token(Token::Ident(i)) if name.is_empty() => name = i.to_ascii_lowercase(),
            ComponentValue::Token(Token::Ident(i)) => text.push_str(&i.to_ascii_lowercase()),
            ComponentValue::Function { name: f, .. } => text.push_str(f),
            _ => {}
        }
    }
    let unsupported_property = name.starts_with("-ms-") || name.starts_with("-moz-") || matches!(
        name.as_str(),
        "scroll-timeline" | "animation-timeline"
            | "anchor-name" | "view-transition-name" | "writing-mode" | "shape-outside"
    );
    // Subgrid is laid out, but only as a track list (CSS Grid 2 §9).
    let subgrid_ok = matches!(name.as_str(), "grid-template-columns" | "grid-template-rows" | "grid-template" | "grid");
    let unsupported_value = ["masonry", "anchor"].iter().any(|w| text.contains(w)) || (text.contains("subgrid") && !subgrid_ok);
    !(unsupported_property || unsupported_value)
}

/// Whether a qualified rule's prelude starts with `<dashed-ident> <ws>* ':'`,
/// which is ambiguous with a custom property declaration (CSS Syntax 3 / CSSWG #9336).
fn looks_like_custom_property(prelude: &[ComponentValue]) -> bool {
    let mut it = prelude.iter().skip_while(|v| v.is_whitespace());
    let Some(ComponentValue::Token(Token::Ident(name))) = it.next() else { return false };
    if !name.starts_with("--") {
        return false;
    }
    matches!(it.find(|v| !v.is_whitespace()), Some(ComponentValue::Token(Token::Colon)))
}

/// Validate CSS Syntax 3 `<declaration-value>` and CSS Variables 1 `var()`
/// syntax (`var( <custom-property-name> [ , <declaration-value>? ]? )`).
/// Top-level `;`, `!`, bad strings/URLs, unmatched closing delimiters, and
/// malformed `var()` calls are rejected. For non-custom properties, a `{}`
/// block is valid only when it is the whole value (and contains a substitution
/// function) or whole `var()` argument/fallback.
pub fn valid_declaration_value(values: &[ComponentValue], custom: bool) -> bool {
    fn contains_substitution_fn(values: &[ComponentValue]) -> bool {
        values.iter().any(|v| match v {
            ComponentValue::Function { name, values } => {
                matches!(name.to_ascii_lowercase().as_str(), "var" | "env" | "attr" | "if")
                    || contains_substitution_fn(values)
            }
            ComponentValue::Block { values, .. } => contains_substitution_fn(values),
            _ => false,
        })
    }
    fn has_bad_tokens(values: &[ComponentValue], top_level: bool) -> bool {
        values.iter().any(|v| match v {
            ComponentValue::Token(Token::BadString | Token::BadUrl) => true,
            ComponentValue::Token(Token::RParen | Token::RBracket | Token::RBrace) => true,
            ComponentValue::Token(Token::Semicolon | Token::Delim('!')) if top_level => true,
            ComponentValue::Function { name, values } if name.eq_ignore_ascii_case("var") => {
                !valid_var_args(values, false)
            }
            ComponentValue::Block { values, .. } | ComponentValue::Function { values, .. } => {
                has_bad_tokens(values, false)
            }
            _ => false,
        })
    }
    fn valid_var_args(args: &[ComponentValue], custom_prop: bool) -> bool {
        let mut parts = args.splitn(2, |v| *v == ComponentValue::Token(Token::Comma));
        let Some(first) = parts.next() else { return false };
        // CSS Variables 2 `#funcdef-var`: the name argument is any non-empty
        // `<declaration-value>` (a `{}` block is valid only as the whole non-empty
        // argument, e.g. `var({--x})` is valid while `var({})` and `var(--x {--y})` are not).
        let non_ws_first: Vec<&ComponentValue> = first.iter().filter(|v| !v.is_whitespace()).collect();
        if non_ws_first.is_empty() {
            return false;
        }
        if let [ComponentValue::Block { open: '{', values: inner }] = non_ws_first.as_slice() {
            if !inner.iter().any(|v| !v.is_whitespace()) {
                return false;
            }
        }
        if !valid_decl_inner(first, false, true) {
            return false;
        }
        if let Some(fallback) = parts.next() {
            if !valid_decl_inner(fallback, custom_prop, true) {
                return false;
            }
        }
        true
    }
    fn valid_decl_inner(values: &[ComponentValue], custom: bool, allow_plain_whole_brace: bool) -> bool {
        let mut non_ws_count = 0usize;
        let mut has_brace = false;
        let mut brace_has_sub = false;
        for v in values {
            if v.is_whitespace() {
                continue;
            }
            non_ws_count += 1;
            match v {
                ComponentValue::Token(Token::BadString | Token::BadUrl | Token::Semicolon | Token::Delim('!') | Token::RParen | Token::RBracket | Token::RBrace) => {
                    return false;
                }
                ComponentValue::Block { open: '{', values: inner } => {
                    has_brace = true;
                    if has_bad_tokens(inner, false) {
                        return false;
                    }
                    // Still validate any nested `var()` inside the block.
                    if !check_nested_vars(inner, custom) {
                        return false;
                    }
                    if contains_substitution_fn(inner) {
                        brace_has_sub = true;
                    }
                }
                ComponentValue::Block { values: inner, .. } => {
                    if has_bad_tokens(inner, false) || !check_nested_vars(inner, custom) {
                        return false;
                    }
                }
                ComponentValue::Function { name, values: inner } if name.eq_ignore_ascii_case("var") => {
                    if !valid_var_args(inner, custom) {
                        return false;
                    }
                }
                ComponentValue::Function { values: inner, .. } => {
                    if has_bad_tokens(inner, false) || !check_nested_vars(inner, custom) {
                        return false;
                    }
                }
                _ => {}
            }
        }
        if !custom && has_brace && (non_ws_count > 1 || (!allow_plain_whole_brace && !brace_has_sub)) {
            return false;
        }
        true
    }
    fn check_nested_vars(values: &[ComponentValue], custom: bool) -> bool {
        for v in values {
            match v {
                ComponentValue::Function { name, values: inner } if name.eq_ignore_ascii_case("var") => {
                    if !valid_var_args(inner, custom) {
                        return false;
                    }
                }
                ComponentValue::Function { values: inner, .. } | ComponentValue::Block { values: inner, .. } => {
                    if !check_nested_vars(inner, custom) {
                        return false;
                    }
                }
                _ => {}
            }
        }
        true
    }
    valid_decl_inner(values, custom, false)
}

fn build_declaration(values: Vec<ComponentValue>) -> Option<Declaration> {
    build_declaration_in(values, false)
}

fn build_declaration_in(values: Vec<ComponentValue>, in_property: bool) -> Option<Declaration> {
    let mut it = values.into_iter();
    let name = match it.next()? {
        ComponentValue::Token(Token::Ident(n)) => n,
        _ => return None,
    };
    let mut rest: Vec<ComponentValue> = it.skip_while(|v| v.is_whitespace()).collect();
    if rest.first() != Some(&ComponentValue::Token(Token::Colon)) {
        return None;
    }
    rest.remove(0);
    trim_whitespace(&mut rest);

    let mut important = false;
    let n = rest.len();
    if n >= 2 {
        let last = rest[n - 1].ident().is_some_and(|s| s.eq_ignore_ascii_case("important"));
        let bang_at = (0..n - 1).rev().find(|&i| !rest[i].is_whitespace());
        if last {
            if let Some(b) = bang_at {
                if rest[b] == ComponentValue::Token(Token::Delim('!')) {
                    important = true;
                    rest.truncate(b);
                    trim_whitespace(&mut rest);
                }
            }
        }
    }
    // `--` alone is a reserved property name (CSS Variables 1 §2).
    if name == "--" {
        return None;
    }
    let name = if name.starts_with("--") { name } else { name.to_ascii_lowercase() };
    let custom = name.starts_with("--") || (in_property && name == "initial-value");
    if rest.is_empty() && !custom {
        return None;
    }
    if !valid_declaration_value(&rest, custom) {
        return None;
    }
    Some(Declaration { name, value: rest, important })
}

pub fn trim_whitespace(values: &mut Vec<ComponentValue>) {
    while values.last().is_some_and(ComponentValue::is_whitespace) {
        values.pop();
    }
    let lead = values.iter().take_while(|v| v.is_whitespace()).count();
    values.drain(..lead);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_selector_lists_do_not_blow_up() {
        // fuzz_css found `{,` repeated: every level doubled the expanded
        // selector (24 levels ran out of 6 GB). Now it is cut off, fast.
        let t = std::time::Instant::now();
        let deep = format!("a{}{}", "{b,c".repeat(40), "}".repeat(40));
        let _ = parse_stylesheet(&deep);
        let _ = parse_stylesheet(&"{,".repeat(60));
        assert!(t.elapsed() < std::time::Duration::from_secs(2), "took {:?}", t.elapsed());
        // Ordinary nesting still works: three levels of two selectors.
        let sheet = parse_stylesheet("a, b { color: red; c, d { color: blue; e, f { color: green } } }");
        let n = sheet.rules.iter().filter(|r| matches!(r, Rule::Style(_))).count();
        assert_eq!(n, 3);
    }

    #[test]
    fn rules_and_declarations() {
        let sheet = parse_stylesheet(
            "@charset 'utf-8'; @import url(x.css);\n\
             p, .a > b { color: red !important; margin : 0 auto; bogus }\n\
             @media (max-width: 600px) { div { display: none } }\n\
             @font-face { font-family: X }\n\
             p::before { content: 'x' }\n\
             :unknown-pseudo { color: blue }\n\
             a { b: c }",
        );
        assert!(matches!(&sheet.rules[0], Rule::Import { url, .. } if url == "x.css"));
        assert!(matches!(&sheet.rules[3], Rule::FontFace(d) if d[0].name == "font-family"));
        let sheet = Stylesheet { rules: sheet.rules.into_iter().filter(|r| !matches!(r, Rule::Import { .. } | Rule::FontFace(_))).collect() };
        assert_eq!(sheet.rules.len(), 4);
        let Rule::Style(r) = &sheet.rules[0] else { panic!() };
        assert_eq!(r.selectors.len(), 2);
        assert_eq!(r.declarations.len(), 2);
        assert_eq!(r.declarations[0].name, "color");
        assert!(r.declarations[0].important);
        assert!(!r.declarations[1].important);
        assert!(matches!(&sheet.rules[1], Rule::Media { rules, .. } if rules.len() == 1));
        assert!(matches!(&sheet.rules[2], Rule::Style(_))); // ::before parses, it just never matches
        assert!(matches!(&sheet.rules[3], Rule::Style(r) if r.declarations[0].name == "b"));
    }

    #[test]
    fn supports_and_import() {
        let sheet = parse_stylesheet(
            "@import 'a.css' screen and (min-width: 5px);\n\
             @supports (display: grid) and (not (display: subgrid)) { a { color: red } }\n\
             @supports (writing-mode: vertical-rl) { b { color: red } }\n\
             @supports not (display: grid) { c { color: red } }",
        );
        assert_eq!(sheet.rules.len(), 2);
        assert!(matches!(&sheet.rules[0], Rule::Import { url, media, .. } if url == "a.css" && !media.is_empty()));
        assert!(matches!(&sheet.rules[1], Rule::Group(r) if r.len() == 1));
    }

    /// For each style rule of `css` (flattening groups), the ids of the
    /// elements of `html` it matches, and its first selector's specificity.
    fn matched(css: &str, html: &str) -> Vec<(Vec<String>, (u32, u32, u32))> {
        fn flat(rules: Vec<Rule>, out: &mut Vec<StyleRule>) {
            for r in rules {
                match r {
                    Rule::Style(s) => out.push(s),
                    Rule::Group(r) | Rule::Media { rules: r, .. } => flat(r, out),
                    _ => {}
                }
            }
        }
        let doc = slop_html::parse(html);
        let mut styles = Vec::new();
        flat(parse_stylesheet(css).rules, &mut styles);
        styles
            .iter()
            .map(|s| {
                let ids = doc
                    .descendants(slop_html::Document::ROOT)
                    .filter(|&n| s.selectors.iter().any(|sel| crate::selector::matches(sel, &doc, n)))
                    .filter_map(|n| doc.element(n).unwrap().attr("id").map(str::to_string))
                    .collect();
                (ids, s.selectors[0].specificity)
            })
            .collect()
    }

    #[test]
    fn scope_rule() {
        let html = "<div id=c1 class=card><p id=p1><img id=i1></p><div id=x class=content><img id=i2></div></div>\
                    <img id=i3><div id=c2 class=card><img id=i4></div>";
        let ids = |css: &str| matched(css, html).into_iter().map(|r| r.0).collect::<Vec<_>>();
        // Implicitly relative selectors, `:scope`, `&`, a leading combinator.
        assert_eq!(
            ids("@scope (.card) { img { a: b } :scope { a: b } & > p { a: b } > div img { a: b } :scope img { a: b } }"),
            [vec!["i1", "i2", "i4"], vec!["c1", "c2"], vec!["p1"], vec!["i2"], vec!["i1", "i2", "i4"]]
        );
        // A scope limit excludes the limit element (`x`) and what is inside it;
        // `div` without `:scope` only matches strict descendants of `.card`.
        assert_eq!(ids("@scope (.card) to (.content) { img { a: b } div { a: b } }"), [vec!["i1", "i4"], vec![]]);
        assert_eq!(ids("@scope (.card) to (:scope > p) { img { a: b } }"), [vec!["i2", "i4"]]);
        // Bare declarations apply to the root, with zero specificity.
        let r = matched("@scope (#c2) { color: red; img { a: b } }", html);
        assert_eq!(r[0], (vec!["c2".to_string()], (0, 0, 0)));
        assert_eq!(r[1].0, ["i4"]);
        assert_eq!(r[1].1, (0, 0, 1));
        assert_eq!(matched("@scope (.card) { :scope img { a: b } }", html)[0].1, (0, 1, 1));
        // Nested in a style rule, conditional rules inside, a bad prelude.
        assert_eq!(ids(".card { @scope (p) { img { a: b } } }"), [vec!["c1", "c2"], vec!["i1"]]);
        assert_eq!(ids("@scope (.card) { @media (min-width: 1px) { img { a: b } } }"), [vec!["i1", "i2", "i4"]]);
        assert!(ids("@scope .card { img { a: b } } i { a: b }").len() == 1);
        // No start: the root element.
        assert_eq!(ids("@scope to (.card) { img { a: b } }"), [vec!["i3"]]);
        // :scope and & outside @scope: the root element.
        let doc = slop_html::parse("<p id=p>");
        let p = doc.descendants(slop_html::Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.name == "p")).unwrap();
        let s = crate::selector::parse_selector(":scope p").unwrap();
        assert!(crate::selector::matches(&s[0], &doc, p));
        assert!(crate::selector::matches(&crate::selector::parse_selector("& p").unwrap()[0], &doc, p));
        let body = doc.parent(p).unwrap();
        let s = crate::selector::parse_selector(":scope > p").unwrap();
        assert!(!crate::selector::matches(&s[0], &doc, p));
        assert!(crate::selector::matches_in_scope(&s[0], &doc, p, body));
    }

    #[test]
    fn css_supports_from_script() {
        assert!(supports_text("(--a: 0)"));
        assert!(supports_text("display: grid"));
        assert!(supports_text("selector(a > b)"));
        assert!(!supports_text("selector(a, b)"));
        assert!(!supports_text("(display: flex"));
        assert!(!supports_text("a { b: c }"));
        assert!(supports_property("--x", "1"));
        assert!(supports_property("display", "flex"));
        assert!(!supports_property("display: flex", "x"));
        assert!(!supports_text("subgrid-thing: subgrid"));
    }

    #[test]
    fn supports_conditions() {
        let holds = |cond: &str| matches!(parse_stylesheet(&format!("@supports {cond} {{ a {{ b: c }} }}")).rules.as_slice(), [Rule::Group(_)]);
        assert!(holds("(display: grid)"));
        assert!(holds("(display:grid) and (color: red)"));
        assert!(holds("((display: grid) or (foo-bar: x)) and (not (display: subgrid))"));
        assert!(holds("not (writing-mode: vertical-rl)"));
        assert!(holds("(backdrop-filter: blur(2px)) and (filter: drop-shadow(1px 1px red)) and (mask-image: none)"));
        assert!(holds("(--custom: )"));
        assert!(!holds("(display:)"));
        assert!(holds("(DISPLAY: grid) AND (color: red)"));
        // `and` and `or` mixed without parentheses: invalid.
        assert!(!holds("(a: b) and (c: d) or (e: f)"));
        assert!(!holds("(display: grid) and"));
        assert!(!holds("display: grid"));
        // General-enclosed is false, also under `not` only when well formed.
        assert!(!holds("(unknown thing)"));
        assert!(holds("not (unknown thing)"));
        assert!(!holds("foo(bar)"));
        assert!(!holds("not(display: grid)"));
        // Feature functions.
        assert!(holds("selector(a > b:has(+ c))"));
        assert!(!holds("selector(a, b)"));
        assert!(!holds("selector(:foo)"));
        assert!(holds("font-format(woff2)"));
        assert!(!holds("font-format(embedded-opentype)"));
        assert!(holds("font-tech(features-opentype)"));
        assert!(holds("font-tech(color-COLRv1)"));
        assert!(!holds("font-tech(color-SVG)"));
        assert!(holds("at-rule(@scope)"));
        assert!(!holds("at-rule(@page)"));
        assert!(!holds("(display: grid) or font-tech(variations) or selector(::nope("));
        // Nested in a style rule.
        let sheet = parse_stylesheet("a { @supports (not (display: grid)) { color: red } }");
        assert_eq!(sheet.rules.len(), 1);
    }

    #[test]
    fn error_recovery() {
        let names = |css: &str| -> Vec<String> {
            fn walk(rules: &[Rule], out: &mut Vec<String>) {
                for r in rules {
                    match r {
                        Rule::Style(s) => out.push(format!("{}:{}", s.selectors.len(), s.declarations.iter().map(|d| d.name.as_str()).collect::<Vec<_>>().join(","))),
                        Rule::Media { rules, .. } => {
                            out.push("media".into());
                            walk(rules, out);
                            out.push("end".into());
                        }
                        Rule::Keyframes { frames, .. } => out.push(format!("kf{}", frames.len())),
                        _ => {}
                    }
                }
            }
            let mut out = Vec::new();
            walk(&parse_stylesheet(css).rules, &mut out);
            out
        };
        // A stray `}`-ended rule inside a block does not swallow what follows the block.
        assert_eq!(names("@media all { a { x: y } b } c { z: w }"), ["media", "1:x", "end", "1:z"]);
        // Custom properties may hold `{}` blocks; other properties may not.
        let sheet = parse_stylesheet("a { --x: { b: c }; color: red; d: { e }; f: g }");
        let Rule::Style(r) = &sheet.rules[0] else { panic!() };
        assert_eq!(r.declarations.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), ["--x", "color", "f"]);
        assert_eq!(sheet.rules.len(), 1);
        // Bad strings and bad URLs make a declaration invalid.
        let d = parse_declarations("a: 'x\n; b: url(a b); c: d");
        assert_eq!(d.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), ["c"]);
        // Keyframes with an invalid selector are dropped.
        assert_eq!(names("@keyframes k { from { a: b } 50 { a: b } foo, to { a: b } 10%, 20% { a: b } }"), ["kf2"]);
        // @import after a style rule is ignored, before one it counts.
        assert!(matches!(parse_stylesheet("@layer a; @import 'x.css';").rules.as_slice(), [Rule::Layer { .. }, Rule::Import { .. }]));
        assert!(matches!(parse_stylesheet("p {} @import 'x.css';").rules.as_slice(), [Rule::Style(_)]));
        // Unclosed blocks at the end of input are closed.
        assert_eq!(names("@media all { a { x: y"), ["media", "1:x", "end"]);
    }

    #[test]
    fn starting_style_rules_are_flagged() {
        let sheet = parse_stylesheet("@starting-style { p { opacity: 0 } } a { b: c } div { @starting-style { opacity: 0 } color: red }");
        assert_eq!(sheet.rules.len(), 5);
        assert!(matches!(&sheet.rules[0], Rule::Group(g) if matches!(g.as_slice(), [Rule::Style(r)] if r.starting_style && r.declarations[0].name == "opacity")));
        assert!(matches!(&sheet.rules[1], Rule::Style(r) if !r.starting_style && r.declarations[0].name == "b"));
        assert!(matches!(&sheet.rules[3], Rule::Group(g) if matches!(g.as_slice(), [Rule::Style(r)] if r.starting_style && r.declarations[0].name == "opacity")));
        assert!(matches!(&sheet.rules[4], Rule::Style(r) if !r.starting_style && r.declarations[0].name == "color"));
        // Invalid prelude is dropped.
        assert!(parse_stylesheet("@starting-style div { p { color: red } }").rules.is_empty());
    }

    #[test]
    fn style_attribute_and_custom_properties() {
        let d = parse_declarations("COLOR: Blue; --Main-Color: #333 ; ;width:calc(100% - 2px)");
        assert_eq!(d.len(), 3);
        assert_eq!(d[0].name, "color");
        assert_eq!(d[1].name, "--Main-Color");
        assert!(matches!(&d[2].value[0], ComponentValue::Function { name, .. } if name == "calc"));
    }

    #[test]
    fn custom_property_rule_ambiguity() {
        // Top-level rule that looks like a custom property declaration is ignored.
        let s1 = parse_stylesheet(".a { } --x:hover { } .b { }");
        assert_eq!(s1.rules.len(), 2);
        let s2 = parse_stylesheet(".a { } --x:hover { ] } .b { }");
        assert_eq!(s2.rules.len(), 2);
        // Nested invalid custom property consumes to end of block (drops .b too).
        let s4 = parse_stylesheet("div { .a { } --x:hover { ] } .b { } }");
        // div rule + nested .a rule; no --x declaration and no .b rule.
        assert_eq!(s4.rules.len(), 2);
    }

    #[test]
    fn var_with_blocks() {
        // Whole-value `{ var(--x) }` is valid on a standard property.
        let s = parse_stylesheet(".a { color: rgb(2, 2, 2); color: { var(--x) }; background-color: rgb(1, 1, 1); }");
        let Rule::Style(r) = &s.rules[0] else { panic!() };
        assert_eq!(r.declarations.len(), 3);
        assert_eq!(r.declarations[1].name, "color");
        assert!(matches!(&r.declarations[1].value[0], ComponentValue::Block { open: '{', .. }));
        // `{ var(--x) } A;` is invalid on a standard property, and does not corrupt following declarations.
        let s2 = parse_stylesheet(".a { color: rgb(2, 2, 2); color: { var(--x) } A; background-color: rgb(1, 1, 1); }");
        let Rule::Style(r2) = &s2.rules[0] else { panic!() };
        assert_eq!(r2.declarations.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), ["color", "background-color"]);
        // Custom properties accept `{ var(--x) } A;`.
        let s3 = parse_stylesheet(".a { --y: { var(--x) } A; }");
        let Rule::Style(r3) = &s3.rules[0] else { panic!() };
        assert_eq!(r3.declarations.len(), 1);
        assert_eq!(r3.declarations[0].name, "--y");
    }

    #[test]
    fn layer_validation_and_import_clauses() {
        // Valid @layer statements and blocks.
        assert!(matches!(parse_stylesheet("@layer a.b, c, default, --x;").rules.as_slice(),
            [Rule::Layer { names, rules: None }] if names == &["a.b", "c", "default", "--x"]));
        assert!(matches!(parse_stylesheet("@layer { a { color: red } }").rules.as_slice(),
            [Rule::Layer { names, rules: Some(_) }] if names.is_empty()));
        assert!(matches!(parse_stylesheet("@layer a.b { a { color: red } }").rules.as_slice(),
            [Rule::Layer { names, rules: Some(_) }] if names == &["a.b"]));

        // Invalid @layer rules are dropped.
        for bad in [
            "@layer;",
            "@layer initial;",
            "@layer inherit;",
            "@layer unset;",
            "@layer revert;",
            "@layer revert-layer;",
            "@layer a.initial;",
            "@layer a..b;",
            "@layer .a;",
            "@layer a.;",
            "@layer a . b;",
            "@layer a b;",
            "@layer a,;",
            "@layer ,a;",
            "@layer a, b { p { color: red } }",
            "@layer initial { p { color: red } }",
            "@layer a..b { p { color: red } }",
        ] {
            assert!(parse_stylesheet(bad).rules.is_empty(), "expected invalid: {bad}");
        }

        // @import with layer, layer(<name>), supports(<cond> | <decl>), and media.
        let s = parse_stylesheet(
            "@import 'a.css' layer;\n\
             @import url('b.css') layer(foo.bar) supports(display: flex) screen;\n\
             @import 'c.css' supports(not (display: grid));\n\
             @import 'd.css' layer(initial);\n\
             @import 'e.css' layer();\n\
             @import 'f.css' supports();",
        );
        assert_eq!(s.rules.len(), 3);
        assert!(matches!(&s.rules[0], Rule::Import { url, layer: Some(None), supports: None, media } if url == "a.css" && media.is_empty()));
        assert!(matches!(&s.rules[1], Rule::Import { url, layer: Some(Some(l)), supports: Some(true), media } if url == "b.css" && l == "foo.bar" && !media.is_empty()));
        assert!(matches!(&s.rules[2], Rule::Import { url, layer: None, supports: Some(false), media } if url == "c.css" && media.is_empty()));
    }

    #[test]
    fn scope_amp_specificity_and_forgiving() {
        let html = "<div id=c1 class=card><p id=p1></p></div>";
        // Per CSSWG #9740 (`scope-specificity.html`), `&` inside `@scope (#c1)`
        // expands to `:where(:scope)` with `(0, 0, 0)` specificity.
        let r = matched("@scope (#c1) { & { color: red } & > p { color: blue } > p { color: green } }", html);
        assert_eq!(r[0], (vec!["c1".to_string()], (0, 0, 0)));
        assert_eq!(r[1], (vec!["p1".to_string()], (0, 0, 1)));
        assert_eq!(r[2], (vec!["p1".to_string()], (0, 0, 1)));
        // Strict `<scope-start>` rejects invalid selectors and empty `@scope ()`.
        let r2 = matched("@scope (.card, :not-a-real-pseudo) { p { color: red } }", html);
        assert!(r2.is_empty());
        let r3 = matched("@scope () { p { color: red } }", html);
        assert!(r3.is_empty());
    }
}
