//! Selectors Level 4 (a practical subset): parsing, specificity and matching.

use crate::parser::ComponentValue;
use crate::tokenizer::Token;
use slop_html::{Document, ElementData, Namespace, NodeData, NodeId, SlotAssignmentMode};

pub const XHTML_NS: &str = "http://www.w3.org/1999/xhtml";
pub const SVG_NS: &str = "http://www.w3.org/2000/svg";
pub const MATHML_NS: &str = "http://www.w3.org/1998/Math/MathML";
pub const XLINK_NS: &str = "http://www.w3.org/1999/xlink";
pub const XML_NS: &str = "http://www.w3.org/XML/1998/namespace";
pub const XMLNS_NS: &str = "http://www.w3.org/2000/xmlns/";

/// The namespaces a style sheet declares with `@namespace` (CSS Namespaces 3).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Namespaces {
    /// The default namespace URL (`@namespace url(...)`), if any.
    pub default: Option<String>,
    /// Prefix to URL. A prefix declared twice keeps its last URL.
    pub prefixes: Vec<(String, String)>,
}

impl Namespaces {
    /// The URL a prefix is bound to. Prefixes are case-sensitive.
    pub fn url(&self, prefix: &str) -> Option<&str> {
        self.prefixes.iter().rev().find(|(p, _)| p == prefix).map(|(_, u)| u.as_str())
    }

    /// Declare `prefix` (or the default namespace, for `None`).
    pub fn declare(&mut self, prefix: Option<String>, url: String) {
        match prefix {
            Some(p) => self.prefixes.push((p, url)),
            None => self.default = Some(url),
        }
    }
}

static NO_NAMESPACES: Namespaces = Namespaces { default: None, prefixes: Vec::new() };

/// The element namespace a URL names; `None` for any other URL (or the
/// empty "no namespace"), which no element in a `slop_html` document has.
fn element_ns(url: &str) -> Option<Namespace> {
    match url {
        XHTML_NS => Some(Namespace::Html),
        SVG_NS => Some(Namespace::Svg),
        MATHML_NS => Some(Namespace::MathMl),
        _ => None,
    }
}

/// Selector parsing context: the declared namespaces, and whether we are
/// inside a pseudo-class argument (where the default namespace only applies
/// to explicit type and universal selectors).
#[derive(Clone, Copy)]
struct Ctx<'a> {
    ns: &'a Namespaces,
    nested: bool,
    in_has: bool,
    forgiving: bool,
    in_host: bool,
    after_part: bool,
}

impl<'a> Ctx<'a> {
    fn nested(self) -> Ctx<'a> {
        Ctx { nested: true, ..self }
    }
    fn in_has(self) -> Ctx<'a> {
        Ctx { nested: true, in_has: true, ..self }
    }
    fn in_host(self) -> Ctx<'a> {
        Ctx { nested: true, in_host: true, ..self }
    }
    fn after_part(self) -> Ctx<'a> {
        Ctx { after_part: true, ..self }
    }
}

/// The namespace part of an attribute selector.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum AttrNamespace {
    /// `[name]` or `[|name]`: an attribute in no namespace.
    #[default]
    None,
    /// `[*|name]`: in any namespace (or none).
    Any,
    /// `[xlink|href]`: a namespaced attribute, by the prefix the HTML parser
    /// keeps on it (`xlink`, `xml` or `xmlns`).
    Prefixed(String),
    /// A prefix bound to a namespace no attribute here can be in.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Combinator {
    Descendant,
    Child,
    NextSibling,
    SubsequentSibling,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttrOp {
    Equals,
    Includes,
    DashMatch,
    Prefix,
    Suffix,
    Substring,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AttrSelector {
    /// Local name, lower case.
    pub name: String,
    /// Original case local name (for XML / foreign elements per Selectors 4 §6.3).
    pub raw_name: String,
    pub namespace: AttrNamespace,
    pub op: Option<(AttrOp, String)>,
    pub case_insensitive: bool,
    /// The `s` flag: compare case-sensitively even for HTML attributes whose
    /// values are otherwise compared case-insensitively (`type`, `lang`, ...).
    pub case_sensitive: bool,
    /// Precomputed `html_case_insensitive(&name)`.
    html_ci: bool,
    /// Precomputed lower-cased value when case-insensitive matching may apply.
    want_lower: Option<String>,
}

impl AttrSelector {
    /// Whether an attribute with value `value` (or absent when `None`) matches
    /// this selector's operator/value condition.
    pub fn matches_value(&self, value: Option<&str>, is_html: bool) -> bool {
        let Some(value) = value else {
            return false;
        };
        match &self.op {
            None => true,
            Some((op, want)) => {
                let ci = self.case_insensitive || (!self.case_sensitive && is_html && self.html_ci);
                if ci {
                    if value.is_ascii() && want.is_ascii() {
                        attr_value_matches_ascii_ci(*op, value, want)
                    } else {
                        attr_value_matches(*op, &value.to_lowercase(), self.want_lower.as_deref().unwrap_or(want))
                    }
                } else {
                    attr_value_matches(*op, value, want)
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum PseudoClass {
    Root,
    Empty,
    Link,
    FirstChild,
    LastChild,
    OnlyChild,
    FirstOfType,
    LastOfType,
    OnlyOfType,
    /// (a, b, of_type, from_end)
    Nth(i32, i32, bool, bool),
    /// `:nth-child(An+B of S)` / `:nth-last-child(An+B of S)`: (a, b, from_end, S).
    NthOf(i32, i32, bool, Vec<Selector>),
    /// `:lang(...)`: language ranges, lower case.
    Lang(Vec<String>),
    /// `:dir(ltr)` (`Some(false)`), `:dir(rtl)` (`Some(true)`), or unknown ident (`None`).
    Dir(Option<bool>),
    /// `:heading` (`None`) or `:heading(1, 2, ...)` (`Some(levels)`).
    Heading(Option<Vec<i32>>),
    PlaceholderShown,
    Required,
    Optional,
    ReadOnly,
    ReadWrite,
    Default,
    Indeterminate,
    /// `:open`: a `<details>` or `<dialog>` with the `open` attribute.
    Open,
    /// `:popover-open`: a popover that is showing.
    PopoverOpen,
    /// `:modal`: a dialog shown with `showModal()` (Selectors 4 section 13.4).
    Modal,
    /// Dynamic user-action and display-state pseudo-classes.
    Hover,
    Active,
    Focus,
    FocusWithin,
    FocusVisible,
    Fullscreen,
    Target,
    TargetWithin,
    /// CSS Overflow 5 scroll-marker target state pseudo-classes.
    TargetCurrent,
    TargetBefore,
    TargetAfter,
    Checked,
    /// `:valid` / `:invalid` (constraint validation, see [`crate::validity`]).
    Valid,
    Invalid,
    /// `:user-valid` / `:user-invalid` (Selectors 4 §14.3.7).
    UserValid,
    UserInvalid,
    /// Media state pseudo-classes (Selectors 4 §11).
    Playing,
    Paused,
    Seeking,
    Muted,
    /// WebVTT time-dimensional pseudo-classes (WebVTT §8.2).
    Past,
    Future,
    /// Custom element state (`:state(<ident>)`).
    State(String),
    /// `:active-view-transition` (CSS View Transitions 2): the root element
    /// of a document with an active view transition.
    ActiveViewTransition,
    /// `:active-view-transition-type(<ident>#)`: the same, when the
    /// transition has one of these types.
    ActiveViewTransitionType(Vec<String>),
    /// `:in-range` / `:out-of-range`.
    InRange,
    OutOfRange,
    Disabled,
    Enabled,
    Not(Vec<Selector>),
    Is(Vec<Selector>),
    /// Like `:is` but with zero specificity.
    Where(Vec<Selector>),
    /// `:has(...)`: relative selectors, each with the combinator that relates
    /// it to the element (descendant when none is written).
    Has(Vec<(Combinator, Selector)>),
    /// `:defined`: every element except custom elements whose name
    /// `customElements.define()` has not been given yet.
    Defined,
    /// `:host` and `:host(...)`: a shadow host (matching the list, if given).
    /// Style rules only reach a host from inside its own shadow tree.
    Host(Vec<Selector>),
    /// `:host-context(...)`: a shadow host with an inclusive ancestor matching the compound.
    HostContext(Vec<Selector>),
    /// `:scope` with no `@scope` around it: the element given to
    /// [`matches_in_scope`], else the root element. Specificity (0,1,0).
    Scope,
    /// Top-level `&` outside a nested rule: matches like `:scope` with
    /// specificity (0,0,0) (CSS Nesting 1 §2.1).
    NestingScope,
    /// `:scope` inside `@scope (root)`: an element the root selectors match.
    ScopeRoot(Vec<Selector>),
    /// Added to the subject of every rule in `@scope (root) to (limit)`:
    /// the element is inside a scoping root with no limit element between
    /// them (a limit element is itself out of scope). No specificity.
    ScopeLimit(Vec<Selector>, Vec<Selector>),
    /// `:has-slotted` / `:has-slotted(<selector>)` (CSS Scoping / Selectors).
    HasSlotted(Option<Vec<Selector>>),
    /// Dynamic states a static page is never in (`:hover`, `:focus`, ...).
    Never,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Compound {
    pub tag: Option<String>,
    /// Original case type selector name (for XML documents per Selectors 4 §5.1).
    pub raw_tag: Option<String>,
    /// A namespace constraint from `ns|E`, `|E` or the default namespace:
    /// `None` matches any namespace, `Some(None)` matches nothing (no
    /// namespace, or one no element here can have), `Some(Some(ns))` only `ns`.
    pub namespace: Option<Option<Namespace>>,
    pub ids: Vec<String>,
    pub classes: Vec<String>,
    /// Class prefix selectors (`.foo-*`), storing the dash-terminated prefix.
    pub class_prefixes: Vec<String>,
    pub attrs: Vec<AttrSelector>,
    pub pseudo_classes: Vec<PseudoClass>,
    /// A pseudo-element is present (`::before`, `::marker`, ...). Such a
    /// compound never matches an element through [`matches`].
    pub pseudo_element: bool,
    /// The pseudo-element's name ("before", "after", ...), lower case.
    pub pseudo_name: Option<String>,
    /// Custom highlight name for `::highlight(<ident>)`.
    pub highlight_name: Option<String>,
    /// True for universal highlight selector `::highlight(*)`.
    pub highlight_universal: bool,
    /// Name selector for `::view-transition-*(<pt-name-and-class-selector>)`.
    pub vt_name: Option<String>,
    /// True if `*` was written in `::view-transition-*(*)` or `::view-transition-*(*.cls)`.
    pub vt_universal: bool,
    /// Class selectors in `::view-transition-*(foo.a.b)` or `::view-transition-*(.a.b)`.
    pub vt_classes: Vec<String>,
    /// True when `:only-child` follows a functional `::view-transition-*()` pseudo-element.
    pub vt_only_child: bool,
    /// Direction argument for `::scroll-button(<dir>)` (`up`, `down`, `left`,
    /// `right`, `block-start`, `block-end`, `inline-start`, `inline-end`, or `*`).
    pub scroll_button_dir: Option<String>,
    /// Part names for `::part(a b ...)`.
    pub part_names: Vec<String>,
    /// Pseudo-classes written after `::part(...)` (matched against the part element).
    pub part_pseudo_classes: Vec<PseudoClass>,
    /// Compound selector inside `::slotted(<compound>)` (CSS Scoping 1 §3.2.3).
    pub slotted_compound: Option<Box<Compound>>,
    /// Precomputed: whether `pseudo_classes` contains `PseudoClass::Host(_)`.
    has_host: bool,
    /// Whether an explicit `*` universal selector was written.
    has_universal: bool,
    /// Whether an explicit `*|` any-namespace prefix was written.
    explicit_any_ns: bool,
}

impl Compound {
    /// `::part(...)`, or a pseudo-element matched as one: `::cue`, `::cue(...)`
    /// and `::cue-region` (see the parser).
    pub fn is_part_like(&self) -> bool {
        !self.part_names.is_empty() && matches!(self.pseudo_name.as_deref(), Some("part" | "cue" | "cue-region"))
    }

    /// Whether this compound selector can match a featureless shadow host
    /// (Selectors 4 §3.7: `:host`, `:host()`, `:host-context()`, or `:is()` /
    /// `:where()` / double-negated `:not()` containing them).
    pub fn can_match_featureless_host(&self) -> bool {
        if self.tag.is_some()
            || self.has_universal
            || !self.ids.is_empty()
            || !self.classes.is_empty()
            || !self.class_prefixes.is_empty()
            || !self.attrs.is_empty()
        {
            return false;
        }
        self.pseudo_classes.iter().any(pseudo_can_match_featureless_host)
    }
}

fn pseudo_can_match_featureless_host(p: &PseudoClass) -> bool {
    match p {
        PseudoClass::Host(_) | PseudoClass::HostContext(_) => true,
        PseudoClass::Is(list) | PseudoClass::Where(list) => {
            list.iter().any(|s| s.compounds.len() == 1 && s.compounds[0].can_match_featureless_host())
        }
        PseudoClass::Not(list) => {
            list.iter().any(|s| {
                s.compounds.len() == 1
                    && s.compounds[0]
                        .pseudo_classes
                        .iter()
                        .any(|inner| matches!(inner, PseudoClass::Not(inner_list) if inner_list.iter().any(|is| is.compounds.len() == 1 && is.compounds[0].can_match_featureless_host())))
            })
        }
        _ => false,
    }
}

/// One `@scope [(root)] [to (limit)]` condition attached to a selector
/// (CSS Cascade 6 §2.5). Stored outermost-first on [`Selector::scopes`].
#[derive(Debug, Clone, PartialEq)]
pub struct ScopeLayer {
    /// `None` means an implicit scope (rooted at the owning `<style>`'s parent).
    pub root: Option<Vec<Selector>>,
    /// Optional `to (<scope-end>)` limit selectors (evaluated relative to `:scope`).
    pub limit: Option<Vec<Selector>>,
    /// Whether the selector references `:scope` or `&` explicitly (allowing it
    /// to match the scoping root itself, `hops == 0`, instead of only strict
    /// descendants `hops >= 1`).
    pub uses_scope_pseudo: bool,
    /// Whether `root` itself references `:scope` or `&` (relative to an outer `@scope`).
    pub root_uses_scope: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Selector {
    /// Left to right.
    pub compounds: Vec<Compound>,
    /// `combinators[i]` sits between `compounds[i]` and `compounds[i + 1]`.
    pub combinators: Vec<Combinator>,
    pub specificity: (u32, u32, u32),
    /// Hashes of the tags, ids and classes some ancestor of the subject must
    /// have, for [`AncestorFilter::may_match`].
    pub ancestor_hashes: Vec<u32>,
    /// Precomputed [`Self::uses_sibling_info`].
    uses_sibling: bool,
    /// Enclosing `@scope` rules, outermost first (empty for unscoped selectors).
    pub scopes: Vec<ScopeLayer>,
}

impl Selector {
    /// The rightmost compound, used to index rules.
    #[inline]
    pub fn subject(&self) -> &Compound {
        self.compounds.last().expect("a selector has at least one compound")
    }

    /// Whether matching this selector can consult sibling indices (positional
    /// pseudo-classes like `:nth-child()`/`:first-child` or sibling combinators
    /// `+`/`~`), which benefit from [`with_sibling_cache`].
    #[inline]
    pub fn uses_sibling_info(&self) -> bool {
        self.uses_sibling
    }
}

fn compute_uses_sibling_info(compounds: &[Compound], combinators: &[Combinator]) -> bool {
    if combinators.iter().any(|c| matches!(c, Combinator::NextSibling | Combinator::SubsequentSibling)) {
        return true;
    }
    compounds.iter().any(compound_uses_sibling_info)
}

fn compound_uses_sibling_info(c: &Compound) -> bool {
    c.pseudo_classes.iter().any(|p| match p {
        PseudoClass::FirstChild
        | PseudoClass::LastChild
        | PseudoClass::OnlyChild
        | PseudoClass::FirstOfType
        | PseudoClass::LastOfType
        | PseudoClass::OnlyOfType
        | PseudoClass::Nth(..)
        | PseudoClass::NthOf(..) => true,
        PseudoClass::Not(list)
        | PseudoClass::Is(list)
        | PseudoClass::Where(list)
        | PseudoClass::Host(list)
        | PseudoClass::HostContext(list)
        | PseudoClass::ScopeRoot(list) => {
            list.iter().any(Selector::uses_sibling_info)
        }
        PseudoClass::ScopeLimit(a, b) => a.iter().any(Selector::uses_sibling_info) || b.iter().any(Selector::uses_sibling_info),
        PseudoClass::Has(list) => list.iter().any(|(comb, sel)| matches!(comb, Combinator::NextSibling | Combinator::SubsequentSibling) || sel.uses_sibling_info()),
        _ => false,
    })
}

type Result<T> = std::result::Result<T, ()>;

pub fn parse_selector_list(values: &[ComponentValue]) -> Result<Vec<Selector>> {
    parse_selector_list_ns(values, &NO_NAMESPACES)
}

/// Like [`parse_selector_list`], resolving namespace prefixes with `ns`.
pub fn parse_selector_list_ns(values: &[ComponentValue], ns: &Namespaces) -> Result<Vec<Selector>> {
    list(values, Ctx { ns, nested: false, in_has: false, forgiving: true, in_host: false, after_part: false })
}

/// Unforgiving selector parsing for `CSS.supports("selector(...)")` / `@supports selector(...)`.
pub fn parse_selector_list_strict_ns(values: &[ComponentValue], ns: &Namespaces) -> Result<Vec<Selector>> {
    list(values, Ctx { ns, nested: false, in_has: false, forgiving: false, in_host: false, after_part: false })
}

/// Forgiving selector list parsing (dropping invalid selectors and pseudo-elements),
/// used by `@scope (<scope-start>) to (<scope-end>)` (CSS Cascade 6 §2.5).
pub fn parse_forgiving_selector_list_ns(values: &[ComponentValue], ns: &Namespaces) -> Result<Vec<Selector>> {
    forgiving(values, Ctx { ns, nested: false, in_has: false, forgiving: true, in_host: false, after_part: false })
}

fn list(values: &[ComponentValue], cx: Ctx) -> Result<Vec<Selector>> {
    let mut out = Vec::new();
    for part in values.split(|v| *v == ComponentValue::Token(Token::Comma)) {
        out.push(parse_complex(part, cx)?);
    }
    Ok(out)
}

const PARSE_CACHE_SIZE: usize = 128;

struct ParseCacheSlot {
    text: String,
    result: Result<Vec<Selector>>,
}

thread_local! {
    static PARSE_CACHE: std::cell::RefCell<Vec<Option<ParseCacheSlot>>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[inline]
fn is_simple_ascii_ident(s: &str) -> bool {
    let bytes = s.as_bytes();
    let Some(&first) = bytes.first() else { return false };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes[1..].iter().all(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Fast path for trivial single-compound ASCII selectors (`tag`, `.class`,
/// `#id`, `tag.class`), avoiding stylesheet tokenization and parsing.
fn parse_simple_selector(text: &str) -> Option<Vec<Selector>> {
    let s = text.trim_matches(|c: char| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0C'));
    if s.is_empty() || !s.is_ascii() {
        return None;
    }
    let bytes = s.as_bytes();
    let (compound, specificity) = if bytes[0] == b'#' {
        let id = &s[1..];
        if !is_simple_ascii_ident(id) {
            return None;
        }
        (Compound { ids: vec![id.to_string()], ..Compound::default() }, (1, 0, 0))
    } else if bytes[0] == b'.' {
        let cls = &s[1..];
        if !is_simple_ascii_ident(cls) {
            return None;
        }
        (Compound { classes: vec![cls.to_string()], ..Compound::default() }, (0, 1, 0))
    } else if let Some(dot) = bytes.iter().position(|&b| b == b'.') {
        let tag = &s[..dot];
        let cls = &s[dot + 1..];
        if !is_simple_ascii_ident(tag) || !is_simple_ascii_ident(cls) {
            return None;
        }
        (
            Compound { tag: Some(tag.to_ascii_lowercase()), raw_tag: Some(tag.to_string()), classes: vec![cls.to_string()], ..Compound::default() },
            (0, 1, 1),
        )
    } else if is_simple_ascii_ident(s) {
        (Compound { tag: Some(s.to_ascii_lowercase()), raw_tag: Some(s.to_string()), ..Compound::default() }, (0, 0, 1))
    } else {
        return None;
    };
    Some(vec![Selector {
        compounds: vec![compound],
        combinators: Vec::new(),
        specificity,
        ancestor_hashes: Vec::new(),
        uses_sibling: false,
        scopes: Vec::new(),
    }])
}

/// Parse a selector from text (handy for tests and `querySelector`-style uses).
pub fn parse_selector(text: &str) -> Result<Vec<Selector>> {
    let slot_idx = (hash_key(b's', text) as usize) & (PARSE_CACHE_SIZE - 1);
    if let Some(hit) = PARSE_CACHE.with(|c| {
        let cache = c.borrow();
        cache.get(slot_idx).and_then(|s| s.as_ref()).filter(|s| s.text == text).map(|s| s.result.clone())
    }) {
        return hit;
    }
    let result = if let Some(simple) = parse_simple_selector(text) {
        Ok(simple)
    } else {
        let values = crate::parser::parse_component_values(text);
        parse_selector_list(&values)
    };
    PARSE_CACHE.with(|c| {
        let mut cache = c.borrow_mut();
        if cache.is_empty() {
            cache.resize_with(PARSE_CACHE_SIZE, || None);
        }
        cache[slot_idx] = Some(ParseCacheSlot { text: text.to_string(), result: result.clone() });
    });
    result
}

fn parse_complex(values: &[ComponentValue], cx: Ctx) -> Result<Selector> {
    let mut i = 0;
    let skip_ws = |i: &mut usize| {
        let start = *i;
        while values.get(*i).is_some_and(ComponentValue::is_whitespace) {
            *i += 1;
        }
        *i > start
    };
    skip_ws(&mut i);
    let mut compounds = vec![parse_compound(values, &mut i, cx)?];
    let mut combinators = Vec::new();
    loop {
        let had_ws = skip_ws(&mut i);
        let Some(v) = values.get(i) else { break };
        let comb = match v {
            ComponentValue::Token(Token::Delim('>')) => Some(Combinator::Child),
            ComponentValue::Token(Token::Delim('+')) => Some(Combinator::NextSibling),
            ComponentValue::Token(Token::Delim('~')) => Some(Combinator::SubsequentSibling),
            _ => None,
        };
        let comb = match comb {
            Some(c) => {
                i += 1;
                skip_ws(&mut i);
                c
            }
            None if had_ws => Combinator::Descendant,
            None => return Err(()),
        };
        combinators.push(comb);
        if compounds.last().is_some_and(|c| c.pseudo_element) {
            return Err(());
        }
        compounds.push(parse_compound(values, &mut i, cx)?);
    }
    // Selectors 4 §5.1 / CSS Namespaces: inside `:is()`/`:where()`/`:not()`,
    // default namespace is omitted only on the subject compound (when no explicit
    // type/universal selector is present), NOT on non-subject compounds.
    if cx.nested && compounds.len() > 1 {
        if let Some(def_ns) = cx.ns.default.as_deref() {
            let ns_val = Some(element_ns(def_ns));
            let non_subject = compounds.len() - 1;
            for c in &mut compounds[..non_subject] {
                if c.namespace.is_none() && !c.explicit_any_ns && !c.pseudo_classes.contains(&PseudoClass::Scope) {
                    c.namespace = ns_val;
                }
            }
        }
    }
    let specificity = compounds.iter().fold((0, 0, 0), |acc, c| {
        let s = compound_specificity(c);
        (acc.0 + s.0, acc.1 + s.1, acc.2 + s.2)
    });
    let ancestor_hashes = ancestor_hashes(&compounds, &combinators);
    let uses_sibling = compute_uses_sibling_info(&compounds, &combinators);
    Ok(Selector { compounds, combinators, specificity, ancestor_hashes, uses_sibling, scopes: Vec::new() })
}

fn compound_specificity(c: &Compound) -> (u32, u32, u32) {
    let is_vt_func = matches!(
        c.pseudo_name.as_deref(),
        Some(
            "view-transition-group"
                | "view-transition-image-pair"
                | "view-transition-old"
                | "view-transition-new"
                | "view-transition-group-children"
        )
    );
    let pe_spec = (c.pseudo_element && !c.highlight_universal && (!is_vt_func || c.vt_name.is_some())) as u32;
    let mut s = (
        c.ids.len() as u32,
        (c.classes.len() + c.class_prefixes.len() + c.attrs.len() + c.vt_classes.len() + c.vt_only_child as usize) as u32,
        c.tag.is_some() as u32 + pe_spec,
    );
    for p in c.pseudo_classes.iter().chain(c.part_pseudo_classes.iter()) {
        match p {
            PseudoClass::Where(_) | PseudoClass::ScopeLimit(..) | PseudoClass::NestingScope => {}
            PseudoClass::Has(list) => {
                let max = list.iter().map(|r| r.1.specificity).max().unwrap_or((0, 0, 0));
                s = (s.0 + max.0, s.1 + max.1, s.2 + max.2);
            }
            PseudoClass::Not(list) | PseudoClass::Is(list) | PseudoClass::Host(list) | PseudoClass::HostContext(list) | PseudoClass::NthOf(_, _, _, list) => {
                s.1 += matches!(p, PseudoClass::Host(_) | PseudoClass::HostContext(_) | PseudoClass::NthOf(..)) as u32;
                let max = list.iter().map(|s| s.specificity).max().unwrap_or((0, 0, 0));
                s = (s.0 + max.0, s.1 + max.1, s.2 + max.2);
            }
            _ => s.1 += 1,
        }
    }
    if let Some(sub) = &c.slotted_compound {
        let ss = compound_specificity(sub);
        s = (s.0 + ss.0, s.1 + ss.1, s.2 + ss.2);
    }
    s
}

fn parse_compound(values: &[ComponentValue], i: &mut usize, cx: Ctx) -> Result<Compound> {
    use ComponentValue as CV;
    let mut c = Compound::default();
    let mut any = false;
    let bar = |j: usize| matches!(values.get(j), Some(CV::Token(Token::Delim('|'))));
    let type_at = |j: usize| matches!(values.get(j), Some(CV::Token(Token::Ident(_) | Token::Delim('*'))));
    // The namespace prefix: `ns|`, `*|` or `|` (no namespace).
    // `None`: none written; `Some(None)`: any; `Some(Some(p))`: `p` ("" for none).
    let mut prefix: Option<Option<&str>> = None;
    let mut amp = false;
    match values.get(*i) {
        Some(CV::Token(Token::Ident(p))) if bar(*i + 1) && type_at(*i + 2) => {
            prefix = Some(Some(p));
            *i += 2;
        }
        Some(CV::Token(Token::Delim('*'))) if bar(*i + 1) && type_at(*i + 2) => {
            prefix = Some(None);
            *i += 2;
        }
        Some(CV::Token(Token::Delim('|'))) if type_at(*i + 1) => {
            prefix = Some(Some(""));
            *i += 1;
        }
        _ => {}
    }
    match values.get(*i) {
        Some(CV::Token(Token::Ident(name))) => {
            c.tag = Some(name.to_ascii_lowercase());
            c.raw_tag = Some(name.clone());
            *i += 1;
            any = true;
        }
        Some(CV::Token(Token::Delim('*'))) => {
            c.has_universal = true;
            *i += 1;
            any = true;
        }
        // `&` with no parent rule to stand for means `:scope` with zero specificity (CSS Nesting).
        Some(CV::Token(Token::Delim('&'))) if prefix.is_none() => {
            *i += 1;
            c.pseudo_classes.push(PseudoClass::NestingScope);
            any = true;
            amp = true;
        }
        _ => {}
    }
    // A `|` that does not start a valid prefix (`a|`, `||`).
    if bar(*i) {
        return Err(());
    }
    c.namespace = match prefix {
        Some(None) => {
            c.explicit_any_ns = true;
            None
        }
        Some(Some("")) => Some(None),
        // An undeclared prefix makes the selector invalid.
        Some(Some(p)) => Some(element_ns(cx.ns.url(p).ok_or(())?)),
        None if !amp && (!cx.nested || any) => cx.ns.default.as_deref().map(element_ns),
        None => None,
    };
    loop {
        match values.get(*i) {
            Some(CV::Token(Token::Delim('&'))) if !c.pseudo_element => {
                c.pseudo_classes.push(PseudoClass::NestingScope);
                *i += 1;
            }
            Some(CV::Token(Token::Hash(id, true))) if !c.pseudo_element => {
                c.ids.push(id.clone());
                *i += 1;
            }
            Some(CV::Token(Token::Delim('.'))) if !c.pseudo_element => match values.get(*i + 1) {
                Some(CV::Token(Token::Ident(class))) => {
                    if class.ends_with('-') && matches!(values.get(*i + 2), Some(CV::Token(Token::Delim('*')))) {
                        c.class_prefixes.push(class.clone());
                        *i += 3;
                    } else {
                        c.classes.push(class.clone());
                        *i += 2;
                    }
                }
                _ => return Err(()),
            },
            Some(CV::Block { open: '[', values: inner }) if !c.pseudo_element => {
                c.attrs.push(parse_attr(inner, cx)?);
                *i += 1;
            }
            Some(CV::Token(Token::Colon)) => {
                *i += 1;
                let element = matches!(values.get(*i), Some(CV::Token(Token::Colon)));
                if element {
                    *i += 1;
                }
                let (name, args) = match values.get(*i) {
                    Some(CV::Token(Token::Ident(n))) => (n.to_ascii_lowercase(), None),
                    Some(CV::Function { name, values }) => (name.clone(), Some(values.as_slice())),
                    _ => return Err(()),
                };
                *i += 1;
                if element || matches!(name.as_str(), "before" | "after" | "first-line" | "first-letter") {
                    let known_pe = matches!(
                        name.as_str(),
                        "before"
                            | "after"
                            | "first-line"
                            | "first-letter"
                            | "marker"
                            | "placeholder"
                            | "selection"
                            | "backdrop"
                            | "file-selector-button"
                            | "cue"
                            | "cue-region"
                            | "part"
                            | "slotted"
                            | "target-text"
                            | "spelling-error"
                            | "grammar-error"
                            | "highlight"
                            | "details-content"
                            | "search-text"
                            | "view-transition"
                            | "view-transition-group"
                            | "view-transition-image-pair"
                            | "view-transition-old"
                            | "view-transition-new"
                            | "view-transition-group-children"
                            | "column"
                            | "scroll-marker"
                            | "scroll-marker-group"
                            | "scroll-button"
                    ) || (name.starts_with("-webkit-") && args.is_none());
                    if !known_pe {
                        return Err(());
                    }
                    // Validate functional pseudo-elements (`::slotted(<compound>)`, `::part(<ident>+)`).
                    if name == "slotted" {
                        let inner = args.ok_or(())?;
                        let mut k = 0;
                        while inner.get(k).is_some_and(CV::is_whitespace) {
                            k += 1;
                        }
                        let sub = parse_compound(inner, &mut k, cx.nested())?;
                        if sub.pseudo_element {
                            return Err(());
                        }
                        while inner.get(k).is_some_and(CV::is_whitespace) {
                            k += 1;
                        }
                        if k != inner.len() {
                            return Err(());
                        }
                        c.slotted_compound = Some(Box::new(sub));
                    } else if name == "part" {
                        let inner = args.ok_or(())?;
                        let toks: Vec<&CV> = inner.iter().filter(|v| !v.is_whitespace()).collect();
                        if toks.is_empty() || !toks.iter().all(|v| matches!(v, CV::Token(Token::Ident(_)))) {
                            return Err(());
                        }
                        for v in toks {
                            if let CV::Token(Token::Ident(p)) = v {
                                c.part_names.push(p.clone());
                            }
                        }
                    } else if name == "cue" || name == "cue-region" {
                        // WebVTT 8.2: `::cue` styles a cue as a whole, `::cue(selector)` the
                        // nodes of its text that match. Cues are drawn from a video's shadow
                        // tree (texttrack.js), whose elements are its parts: `cue` (the cue
                        // background box), `cue-node` (the nodes of the cue text) and
                        // `cue-region` (a region, `::cue-region(#id)`).
                        match args {
                            None => c.part_names.push(name.clone()),
                            Some(inner) => {
                                let items = list(inner, cx.nested())?;
                                if items.is_empty() || items.iter().any(|s| s.compounds.iter().any(|c| c.pseudo_element)) {
                                    return Err(());
                                }
                                c.part_names.push(if name == "cue" { "cue-node".into() } else { name.clone() });
                                c.part_pseudo_classes.push(PseudoClass::Is(items));
                            }
                        }
                    } else if name == "highlight" {
                        // CSS Custom Highlight API 1 / CSS Pseudo 4:
                        // `::highlight(<custom-ident>)` or universal `::highlight(*)`.
                        let inner = args.ok_or(())?;
                        let toks: Vec<&CV> = inner.iter().filter(|v| !v.is_whitespace()).collect();
                        match toks.as_slice() {
                            [CV::Token(Token::Ident(h))]
                                if !matches!(
                                    h.to_ascii_lowercase().as_str(),
                                    "initial" | "inherit" | "unset" | "revert" | "revert-layer" | "default"
                                ) =>
                            {
                                c.highlight_name = Some(h.clone());
                            }
                            [CV::Token(Token::Delim('*'))] => c.highlight_universal = true,
                            _ => return Err(()),
                        }
                    } else if matches!(
                        name.as_str(),
                        "view-transition-group"
                            | "view-transition-image-pair"
                            | "view-transition-old"
                            | "view-transition-new"
                            | "view-transition-group-children"
                    ) {
                        // CSS View Transitions 1 & 2: `<pt-name-and-class-selector>`
                        // = `* | <pt-name-selector> <pt-class-selector>? | <pt-class-selector>`
                        let inner = args.ok_or(())?;
                        let mut lo = 0usize;
                        let mut hi = inner.len();
                        while lo < hi && inner[lo].is_whitespace() {
                            lo += 1;
                        }
                        while hi > lo && inner[hi - 1].is_whitespace() {
                            hi -= 1;
                        }
                        let slice = &inner[lo..hi];
                        if slice.is_empty() {
                            return Err(());
                        }
                        let is_custom_ident = |s: &str| {
                            !matches!(
                                s.to_ascii_lowercase().as_str(),
                                "initial" | "inherit" | "unset" | "revert" | "revert-layer" | "default"
                            )
                        };
                        let mut k = 0usize;
                        match slice.get(k) {
                            Some(CV::Token(Token::Delim('*'))) => {
                                c.vt_universal = true;
                                k += 1;
                            }
                            Some(CV::Token(Token::Ident(id))) if is_custom_ident(id) => {
                                c.vt_name = Some(id.clone());
                                k += 1;
                            }
                            Some(CV::Token(Token::Delim('.'))) => {}
                            _ => return Err(()),
                        }
                        while k < slice.len() {
                            match (slice.get(k), slice.get(k + 1)) {
                                (Some(CV::Token(Token::Delim('.'))), Some(CV::Token(Token::Ident(cls))))
                                    if is_custom_ident(cls) =>
                                {
                                    c.vt_classes.push(cls.clone());
                                    k += 2;
                                }
                                _ => return Err(()),
                            }
                        }
                        if c.vt_name.is_none() && !c.vt_universal && c.vt_classes.is_empty() {
                            return Err(());
                        }
                    } else if name == "scroll-button" {
                        // CSS Overflow 5 §3.1: `::scroll-button( * | up | down | left | right |
                        // block-start | block-end | inline-start | inline-end )` (case-insensitive).
                        let inner = args.ok_or(())?;
                        let toks: Vec<&CV> = inner.iter().filter(|v| !v.is_whitespace()).collect();
                        match toks.as_slice() {
                            [CV::Token(Token::Delim('*'))] => {
                                c.scroll_button_dir = Some("*".into());
                            }
                            [CV::Token(Token::Ident(d))] => {
                                let lower = d.to_ascii_lowercase();
                                if matches!(
                                    lower.as_str(),
                                    "up" | "down" | "left" | "right" | "block-start" | "block-end" | "inline-start" | "inline-end"
                                ) {
                                    c.scroll_button_dir = Some(lower);
                                } else {
                                    return Err(());
                                }
                            }
                            _ => return Err(()),
                        }
                    } else if matches!(name.as_str(), "before" | "after" | "first-line" | "first-letter" | "marker" | "placeholder" | "selection" | "backdrop" | "file-selector-button" | "target-text" | "spelling-error" | "grammar-error" | "details-content" | "search-text" | "view-transition" | "column" | "scroll-marker" | "scroll-marker-group") && args.is_some() {
                        return Err(());
                    }
                    let chained_details = c.pseudo_element
                        && c.pseudo_name.as_deref() == Some("details-content")
                        && matches!(name.as_str(), "before" | "after" | "first-line" | "first-letter");
                    let chained_marker = c.pseudo_element
                        && matches!(c.pseudo_name.as_deref(), Some("before" | "after"))
                        && name == "marker";
                    let chained_col_scroll_marker = c.pseudo_element
                        && c.pseudo_name.as_deref() == Some("column")
                        && name == "scroll-marker";
                    if c.pseudo_element {
                        let allow_chain = (matches!(c.pseudo_name.as_deref(), Some("part" | "slotted"))
                            && !matches!(name.as_str(), "part" | "slotted"))
                            || chained_details
                            || chained_marker
                            || chained_col_scroll_marker;
                        if !allow_chain {
                            return Err(());
                        }
                    }
                    c.pseudo_element = true;
                    c.pseudo_name = Some(if chained_details {
                        format!("details-content::{name}")
                    } else if chained_marker {
                        format!("{}::marker", c.pseudo_name.as_deref().unwrap_or("before"))
                    } else if chained_col_scroll_marker {
                        "column::scroll-marker".into()
                    } else {
                        name
                    });
                } else {
                    if c.pseudo_element
                        && matches!(
                            c.pseudo_name.as_deref(),
                            Some("slotted" | "highlight" | "selection" | "target-text" | "spelling-error" | "grammar-error" | "first-line" | "first-letter" | "marker" | "backdrop" | "view-transition")
                        )
                    {
                        return Err(());
                    }
                    if c.pseudo_element
                        && matches!(
                            c.pseudo_name.as_deref(),
                            Some(
                                "view-transition-group"
                                    | "view-transition-image-pair"
                                    | "view-transition-old"
                                    | "view-transition-new"
                                    | "view-transition-group-children"
                            )
                        )
                    {
                        if name == "only-child" && args.is_none() {
                            c.vt_only_child = true;
                            any = true;
                            continue;
                        }
                        return Err(());
                    }
                    let is_after_part = c.pseudo_element && c.pseudo_name.as_deref() == Some("part");
                    let is_after_scroll_pseudo = c.pseudo_element
                        && matches!(
                            c.pseudo_name.as_deref(),
                            Some("scroll-marker" | "column::scroll-marker" | "scroll-marker-group" | "scroll-button")
                        );
                    if c.pseudo_element && !is_after_part && name == "state" {
                        return Err(());
                    }
                    let pc_cx = if is_after_part { cx.after_part() } else { cx };
                    let pc = parse_pseudo_class(&name, args, pc_cx)?;
                    if is_after_part || is_after_scroll_pseudo {
                        c.part_pseudo_classes.push(pc);
                    } else {
                        if matches!(pc, PseudoClass::Host(_) | PseudoClass::HostContext(_)) {
                            c.has_host = true;
                        }
                        c.pseudo_classes.push(pc);
                    }
                }
            }
            _ => break,
        }
        any = true;
    }
    if any { Ok(c) } else { Err(()) }
}

fn parse_attr(inner: &[ComponentValue], cx: Ctx) -> Result<AttrSelector> {
    use ComponentValue as CV;
    // Keep original indices so we can reject whitespace around `|` in `<wq-name>`
    // and between operator characters (`~=`, `|=`, `^=`, `$=`, `*=`).
    let toks: Vec<(usize, &ComponentValue)> = inner.iter().enumerate().filter(|(_, v)| !v.is_whitespace()).collect();
    let adjacent = |a: usize, b: usize| toks[a].0 + 1 == toks[b].0;
    let bar = |j: usize| matches!(toks.get(j), Some((_, CV::Token(Token::Delim('|')))));
    let ident_raw = |j: usize| match toks.get(j) {
        Some((_, CV::Token(Token::Ident(n)))) => Some(n.clone()),
        _ => None,
    };
    // `[name]`, `[|name]`, `[*|name]` or `[prefix|name]` (but `[a|=b]` is a dash match).
    let (namespace, raw_name, skip) = match toks.first() {
        Some((_, CV::Token(Token::Ident(p)))) if bar(1) && ident_raw(2).is_some() => {
            if !adjacent(0, 1) || !adjacent(1, 2) {
                return Err(());
            }
            let ns = match cx.ns.url(p).ok_or(())? {
                XLINK_NS => AttrNamespace::Prefixed("xlink".into()),
                XML_NS => AttrNamespace::Prefixed("xml".into()),
                XMLNS_NS => AttrNamespace::Prefixed("xmlns".into()),
                _ => AttrNamespace::Unknown,
            };
            (ns, ident_raw(2).unwrap(), 2)
        }
        Some((_, CV::Token(Token::Delim('*')))) if bar(1) && ident_raw(2).is_some() => {
            if !adjacent(0, 1) || !adjacent(1, 2) {
                return Err(());
            }
            (AttrNamespace::Any, ident_raw(2).unwrap(), 2)
        }
        Some((_, CV::Token(Token::Delim('|')))) if ident_raw(1).is_some() => {
            if !adjacent(0, 1) {
                return Err(());
            }
            (AttrNamespace::None, ident_raw(1).unwrap(), 1)
        }
        Some((_, CV::Token(Token::Ident(n)))) => (AttrNamespace::None, n.clone(), 0),
        _ => return Err(()),
    };
    let name = raw_name.to_ascii_lowercase();
    let toks = &toks[skip..];
    let html_ci = html_case_insensitive(&name);
    if toks.len() == 1 {
        return Ok(AttrSelector { name, raw_name, namespace, op: None, case_insensitive: false, case_sensitive: false, html_ci, want_lower: None });
    }
    let (op, rest) = match (toks.get(1), toks.get(2)) {
        (Some((_, CV::Token(Token::Delim('=')))), _) => (AttrOp::Equals, 2),
        (Some((i1, CV::Token(Token::Delim(d)))), Some((i2, CV::Token(Token::Delim('='))))) => {
            if i1 + 1 != *i2 {
                return Err(());
            }
            let op = match d {
                '~' => AttrOp::Includes,
                '|' => AttrOp::DashMatch,
                '^' => AttrOp::Prefix,
                '$' => AttrOp::Suffix,
                '*' => AttrOp::Substring,
                _ => return Err(()),
            };
            (op, 3)
        }
        _ => return Err(()),
    };
    let value = match toks.get(rest) {
        Some((_, CV::Token(Token::Ident(v) | Token::Str(v)))) => v.clone(),
        Some((_, CV::Token(Token::Number(n, _)))) => n.to_string(),
        _ => return Err(()),
    };
    let flag = toks.get(rest + 1).and_then(|(_, v)| v.ident()).map(str::to_ascii_lowercase);
    if toks.len() > rest + 1 + flag.is_some() as usize {
        return Err(());
    }
    let (case_insensitive, case_sensitive) = match flag.as_deref() {
        None => (false, false),
        Some("s") => (false, true),
        Some("i") => (true, false),
        _ => return Err(()),
    };
    let want_lower = (case_insensitive || (!case_sensitive && html_ci)).then(|| value.to_lowercase());
    Ok(AttrSelector { name, raw_name, namespace, op: Some((op, value)), case_insensitive, case_sensitive, html_ci, want_lower })
}

fn parse_pseudo_class(name: &str, args: Option<&[ComponentValue]>, cx: Ctx) -> Result<PseudoClass> {
    use PseudoClass::*;
    let cx = cx.nested();
    if let Some(args) = args {
        return Ok(match name {
            "not" => {
                let items = list(args, cx)?;
                if items.iter().any(|s| s.compounds.iter().any(|c| c.pseudo_element)) {
                    return Err(());
                }
                if cx.in_host && items.iter().any(|s| s.compounds.len() != 1) {
                    return Err(());
                }
                Not(items)
            }
            // :is() and :where() take forgiving lists: invalid parts are dropped.
            "is" | "matches" | "-webkit-any" => Is(forgiving(args, cx)?),
            "where" => Where(forgiving(args, cx)?),
            "has" => {
                if cx.in_has || cx.after_part {
                    return Err(());
                }
                Has(parse_relative_list(args, cx.in_has())?)
            }
            "has-slotted" => {
                let items = list(args, cx)?;
                if items.is_empty()
                    || items.iter().any(|s| {
                        s.compounds.iter().any(|c| c.pseudo_element)
                            || s.combinators.iter().any(|comb| matches!(comb, Combinator::Descendant | Combinator::Child))
                    })
                {
                    return Err(());
                }
                HasSlotted(Some(items))
            }
            "host" => {
                let items = list(args, cx.in_host())?;
                // `:host(<compound-selector>)` takes a single compound selector (CSS Scoping 1 §3.1.1).
                if items.len() != 1 || items[0].compounds.len() != 1 || items[0].compounds[0].pseudo_element {
                    return Err(());
                }
                Host(items)
            }
            "host-context" => {
                let items = list(args, cx.in_host())?;
                if items.len() != 1 || items[0].compounds.len() != 1 || items[0].compounds[0].pseudo_element {
                    return Err(());
                }
                HostContext(items)
            }
            "active-view-transition-type" => {
                let mut types = Vec::new();
                for part in args.split(|v| *v == ComponentValue::Token(Token::Comma)) {
                    let toks: Vec<&ComponentValue> = part.iter().filter(|v| !v.is_whitespace()).collect();
                    match toks.as_slice() {
                        [ComponentValue::Token(Token::Ident(t))] => types.push(t.clone()),
                        _ => return Err(()),
                    }
                }
                ActiveViewTransitionType(types)
            }
            "state" => {
                let toks: Vec<&ComponentValue> = args.iter().filter(|v| !v.is_whitespace()).collect();
                match toks.as_slice() {
                    [ComponentValue::Token(Token::Ident(s))] => State(s.clone()),
                    _ => return Err(()),
                }
            }
            "heading" => {
                let mut levels = Vec::new();
                for part in args.split(|v| *v == ComponentValue::Token(Token::Comma)) {
                    let toks: Vec<&ComponentValue> = part.iter().filter(|v| !v.is_whitespace()).collect();
                    match toks.as_slice() {
                        [ComponentValue::Token(Token::Number(n, true))] => {
                            levels.push(f64::from(*n).clamp(i32::MIN as f64, i32::MAX as f64) as i32);
                        }
                        _ => return Err(()),
                    }
                }
                if levels.is_empty() {
                    return Err(());
                }
                Heading(Some(levels))
            }
            "nth-child" | "nth-last-child" | "nth-of-type" | "nth-last-of-type" => {
                // `An+B of <selector list>`, for the -child forms only.
                let of = args.iter().position(|v| v.ident().is_some_and(|w| w.eq_ignore_ascii_case("of")));
                match of {
                    Some(at) if !name.ends_with("of-type") => {
                        let (a, b) = parse_nth(&args[..at])?;
                        let of = list(&args[at + 1..], cx)?;
                        NthOf(a, b, name.contains("last"), of)
                    }
                    Some(_) => return Err(()),
                    None => {
                        let (a, b) = parse_nth(args)?;
                        Nth(a, b, name.ends_with("of-type"), name.contains("last"))
                    }
                }
            }
            "lang" => {
                let mut ranges = Vec::new();
                for part in args.split(|v| *v == ComponentValue::Token(Token::Comma)) {
                    let items: Vec<&ComponentValue> = part.iter().filter(|v| !v.is_whitespace()).collect();
                    match items.as_slice() {
                        [ComponentValue::Token(Token::Ident(r) | Token::Str(r))] => ranges.push(r.to_ascii_lowercase()),
                        _ => return Err(()),
                    }
                }
                Lang(ranges)
            }
            "dir" => {
                let toks: Vec<&ComponentValue> = args.iter().filter(|v| !v.is_whitespace()).collect();
                match toks.as_slice() {
                    [ComponentValue::Token(Token::Ident(d))] => match d.to_ascii_lowercase().as_str() {
                        "ltr" => Dir(Some(false)),
                        "rtl" => Dir(Some(true)),
                        _ => Dir(None),
                    },
                    _ => return Err(()),
                }
            }
            _ => return Err(()),
        });
    }
    Ok(match name {
        "root" => Root,
        "host" => Host(Vec::new()),
        "has-slotted" => HasSlotted(None),
        "heading" => Heading(None),
        "empty" => Empty,
        "link" | "any-link" => Link,
        "first-child" => FirstChild,
        "last-child" => LastChild,
        "only-child" => OnlyChild,
        "first-of-type" => FirstOfType,
        "last-of-type" => LastOfType,
        "only-of-type" => OnlyOfType,
        "checked" => Checked,
        "defined" => Defined,
        "disabled" => Disabled,
        "enabled" => Enabled,
        "placeholder-shown" => PlaceholderShown,
        "valid" => Valid,
        "invalid" => Invalid,
        "in-range" => InRange,
        "out-of-range" => OutOfRange,
        "required" => Required,
        "optional" => Optional,
        "read-only" => ReadOnly,
        "read-write" => ReadWrite,
        "default" => Default,
        "indeterminate" => Indeterminate,
        "open" => Open,
        "popover-open" => PopoverOpen,
        "modal" => Modal,
        "hover" => Hover,
        "active" => Active,
        "focus" => Focus,
        "focus-within" => FocusWithin,
        "focus-visible" => FocusVisible,
        "fullscreen" => Fullscreen,
        "active-view-transition" => ActiveViewTransition,
        "scope" => Scope,
        "target" => Target,
        "target-within" => TargetWithin,
        "target-current" => TargetCurrent,
        "target-before" => TargetBefore,
        "target-after" => TargetAfter,
        "user-valid" => UserValid,
        "user-invalid" => UserInvalid,
        "playing" => Playing,
        "paused" => Paused,
        "seeking" => Seeking,
        "muted" => Muted,
        "past" => Past,
        "future" => Future,
        "visited"
        | "autofill" | "-webkit-autofill"
        | "blank" | "current" | "local-link" | "picture-in-picture" | "volume-locked"
        | "stalled" | "buffering" => Never,
        _ => return Err(()),
    })
}

fn has_bad_token(values: &[ComponentValue]) -> bool {
    values.iter().any(|v| match v {
        ComponentValue::Token(Token::BadString | Token::BadUrl | Token::RParen | Token::RBracket | Token::RBrace) => true,
        ComponentValue::Block { values, .. } | ComponentValue::Function { values, .. } => has_bad_token(values),
        _ => false,
    })
}

fn parse_forgiving_item(part: &[ComponentValue], cx: Ctx) -> Result<Selector> {
    let sel = parse_complex(part, cx)?;
    if sel.compounds.iter().any(|c| c.pseudo_element) {
        return Err(());
    }
    if cx.in_host && sel.compounds.len() != 1 {
        return Err(());
    }
    if cx.after_part {
        if sel.compounds.len() != 1 {
            return Err(());
        }
        let c = &sel.compounds[0];
        if c.tag.is_some() || c.has_universal || !c.ids.is_empty() || !c.classes.is_empty() || !c.class_prefixes.is_empty() || !c.attrs.is_empty() {
            return Err(());
        }
    }
    Ok(sel)
}

fn forgiving(args: &[ComponentValue], cx: Ctx) -> Result<Vec<Selector>> {
    if has_bad_token(args) {
        return Err(());
    }
    if !cx.forgiving {
        let mut out = Vec::new();
        for part in args.split(|v| *v == ComponentValue::Token(Token::Comma)) {
            out.push(parse_forgiving_item(part, cx)?);
        }
        return Ok(out);
    }
    Ok(args.split(|v| *v == ComponentValue::Token(Token::Comma)).filter_map(|part| parse_forgiving_item(part, cx).ok()).collect())
}

/// `:has()` arguments: relative selectors such as `> img`, `+ p`, `.x`.
fn parse_relative_list(args: &[ComponentValue], cx: Ctx) -> Result<Vec<(Combinator, Selector)>> {
    let mut out = Vec::new();
    for part in args.split(|v| *v == ComponentValue::Token(Token::Comma)) {
        let mut i = 0;
        while part.get(i).is_some_and(ComponentValue::is_whitespace) {
            i += 1;
        }
        let combinator = match part.get(i) {
            Some(ComponentValue::Token(Token::Delim('>'))) => Combinator::Child,
            Some(ComponentValue::Token(Token::Delim('+'))) => Combinator::NextSibling,
            Some(ComponentValue::Token(Token::Delim('~'))) => Combinator::SubsequentSibling,
            _ => Combinator::Descendant,
        };
        if combinator != Combinator::Descendant {
            i += 1;
        }
        // Nested :has() is not allowed.
        let sel = parse_complex(&part[i..], cx)?;
        if sel.compounds.iter().any(|c| c.pseudo_classes.iter().any(|p| matches!(p, PseudoClass::Has(_)))) {
            return Err(());
        }
        out.push((combinator, sel));
    }
    if out.is_empty() { Err(()) } else { Ok(out) }
}

/// `An+B` microsyntax: "odd", "even", "3", "2n+1", "-n+3".
fn parse_nth(args: &[ComponentValue]) -> Result<(i32, i32)> {
    let mut s = String::new();
    let mut prev_ws = true;
    let mut prev_sign_delim = false;
    let mut prev_dash_ident = false;
    let mut prev_num = false;
    for v in args {
        match v {
            ComponentValue::Token(Token::Whitespace) => {
                prev_ws = true;
            }
            ComponentValue::Token(Token::Ident(x)) => {
                if prev_num {
                    return Err(());
                }
                if prev_sign_delim && (prev_ws || !matches!(s.as_str(), "+" | "-") || !x.starts_with(['n', 'N'])) {
                    return Err(());
                }
                prev_dash_ident = x.ends_with('-');
                prev_sign_delim = false;
                prev_num = false;
                prev_ws = false;
                s.push_str(x);
            }
            ComponentValue::Token(Token::Number(n, true)) => {
                if prev_num {
                    return Err(());
                }
                if prev_sign_delim && (*n < 0.0 || !prev_ws) {
                    return Err(());
                }
                if prev_dash_ident && !prev_ws {
                    return Err(());
                }
                let clamped = f64::from(*n).clamp(i32::MIN as f64, i32::MAX as f64) as i32;
                let needs_plus = clamped >= 0 && !s.is_empty() && !s.ends_with(['+', '-']);
                if needs_plus {
                    s.push('+');
                }
                s.push_str(&clamped.to_string());
                prev_sign_delim = false;
                prev_dash_ident = false;
                prev_num = true;
                prev_ws = false;
            }
            ComponentValue::Token(Token::Dimension(n, unit)) => {
                if prev_sign_delim || prev_num || n.fract() != 0.0 {
                    return Err(());
                }
                let clamped = f64::from(*n).clamp(i32::MIN as f64, i32::MAX as f64) as i32;
                s.push_str(&format!("{clamped}{unit}"));
                prev_dash_ident = unit.ends_with('-');
                prev_sign_delim = false;
                prev_num = false;
                prev_ws = false;
            }
            ComponentValue::Token(Token::Delim(c @ ('+' | '-'))) => {
                if prev_sign_delim || prev_dash_ident {
                    return Err(());
                }
                s.push(*c);
                prev_sign_delim = true;
                prev_dash_ident = false;
                prev_num = false;
                prev_ws = false;
            }
            _ => return Err(()),
        }
    }
    let s = s.to_ascii_lowercase();
    match s.as_str() {
        "odd" => return Ok((2, 1)),
        "even" => return Ok((2, 0)),
        _ => {}
    }
    let num = |t: &str| -> Result<i32> {
        let v = t.parse::<i64>().map_err(|_| ())?;
        Ok(v.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32)
    };
    match s.split_once('n') {
        Some((a, b)) => {
            let a = match a {
                "" | "+" => 1,
                "-" => -1,
                a => num(a)?,
            };
            let b = if b.is_empty() { 0 } else { num(b.trim_start_matches('+'))? };
            Ok((a, b))
        }
        None => Ok((0, num(s.trim_start_matches('+'))?)),
    }
}

// ----- Matching ---------------------------------------------------------------------------

/// The parent element; from the top of a shadow tree, its host (which
/// `:host` compounds match).
fn parent_element(doc: &Document, el: NodeId) -> Option<NodeId> {
    if CUE_ROOT.get() == Some(el) {
        return None;
    }
    let p = doc.parent(el)?;
    let p = if doc.is_shadow_root(p) { doc.parent(p)? } else { p };
    doc.element(p).map(|_| p)
}

/// The nodes before and after `el` among its parent's children (any kind;
/// filter with `doc.element`), without allocating.
fn siblings_around(doc: &Document, el: NodeId) -> (&[NodeId], &[NodeId]) {
    match doc.parent(el) {
        Some(p) => {
            let kids = doc.children(p);
            match kids.iter().position(|&c| c == el) {
                Some(pos) => (&kids[..pos], &kids[pos + 1..]),
                None => (&[], &[]),
            }
        }
        None => (&[], &[]),
    }
}

/// Where an element sits among its parent's element children: what
/// `:nth-child()`, `:last-of-type` and sibling combinators ask.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct SiblingInfo {
    /// Its index in the parent's `children` (elements and other nodes).
    child_pos: u32,
    /// 0-based among the element siblings, and their number.
    index: u32,
    total: u32,
    /// 0-based among the siblings with the same name, and their number.
    type_index: u32,
    type_total: u32,
}

/// Positions of every element child of `parent`, in one pass, reusing `found`.
fn sibling_infos_into(
    doc: &Document,
    parent: NodeId,
    info_out: &mut [SiblingInfo],
    found: &mut Vec<(NodeId, SiblingInfo, usize)>,
) {
    let children = doc.children(parent);
    found.clear();
    type TypeKey<'a> = (Namespace, Option<&'a str>, &'a str);
    let mut small_names: [(TypeKey<'_>, u32); 16] = [((Namespace::Html, None, ""), 0); 16];
    let mut small_len: usize = 0;
    let mut overflow_names: Vec<(TypeKey<'_>, u32)> = Vec::new();
    for (pos, &c) in children.iter().enumerate() {
        let Some(e) = doc.element(c) else { continue };
        let key: TypeKey<'_> = (e.namespace, doc.namespaces.get(&c).map(String::as_str), e.name.as_str());
        let (slot, type_index) = if let Some(s) = small_names[..small_len].iter().position(|(k, _)| *k == key) {
            let ti = small_names[s].1;
            small_names[s].1 = ti + 1;
            (s, ti)
        } else if small_len < small_names.len() {
            let s = small_len;
            small_names[s] = (key, 1);
            small_len += 1;
            (s, 0)
        } else if let Some(s) = overflow_names.iter().position(|(k, _)| *k == key) {
            let ti = overflow_names[s].1;
            overflow_names[s].1 = ti + 1;
            (small_names.len() + s, ti)
        } else {
            let s = small_names.len() + overflow_names.len();
            overflow_names.push((key, 1));
            (s, 0)
        };
        let info = SiblingInfo { child_pos: pos as u32, index: found.len() as u32, total: 0, type_index, type_total: 0 };
        found.push((c, info, slot));
    }
    let total = found.len() as u32;
    for &(c, mut info, slot) in found.iter() {
        info.total = total;
        info.type_total = if slot < small_names.len() {
            small_names[slot].1
        } else {
            overflow_names[slot - small_names.len()].1
        };
        info_out[c] = info;
    }
}

/// [`SiblingInfo`] for one element, without a cache: one scan of its siblings.
fn sibling_info_uncached(doc: &Document, el: NodeId) -> SiblingInfo {
    let Some(p) = doc.parent(el) else { return SiblingInfo { total: 1, type_total: 1, ..SiblingInfo::default() } };
    let target = doc.element(el).map(|e| (e.namespace, doc.namespaces.get(&el).map(String::as_str), e.name.as_str()));
    let mut info = SiblingInfo::default();
    for (pos, &c) in doc.children(p).iter().enumerate() {
        let Some(e) = doc.element(c) else { continue };
        let same = target == Some((e.namespace, doc.namespaces.get(&c).map(String::as_str), e.name.as_str()));
        if c == el {
            info.child_pos = pos as u32;
            info.index = info.total;
            info.type_index = info.type_total;
        }
        info.total += 1;
        if same {
            info.type_total += 1;
        }
    }
    info
}

/// Sibling positions for the whole document, filled in parent by parent as
/// matching asks for them. Reused across `with_sibling_cache` calls via a
/// generation counter so setup is O(1) without allocating or zeroing `info`.
struct SiblingCache {
    doc: *const Document,
    nodes: usize,
    epoch: u32,
    info: Vec<SiblingInfo>,
    /// Epoch at which a parent's children were populated into `info`.
    done_epoch: Vec<u32>,
    scratch_found: Vec<(NodeId, SiblingInfo, usize)>,
}

impl SiblingCache {
    fn reset(&mut self, doc: *const Document, n: usize) {
        self.doc = doc;
        self.nodes = n;
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.done_epoch.fill(0);
            self.epoch = 1;
        }
        if self.info.len() < n {
            self.info.resize(n, SiblingInfo::default());
            self.done_epoch.resize(n, 0);
        }
    }
}

thread_local! {
    static SIBLING_CACHE: std::cell::RefCell<Option<SiblingCache>> = const { std::cell::RefCell::new(None) };
    static SIBLING_POOL: std::cell::RefCell<Vec<SiblingCache>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Run `f` (which matches selectors against `doc`) with sibling positions
/// cached. `doc` must not change while `f` runs; the style engine calls this
/// around a restyle, where the document is borrowed immutably throughout.
struct HasCache {
    doc: *const Document,
    nodes: usize,
    entries: std::collections::HashMap<(usize, usize, NodeId, bool), bool>,
}

thread_local! {
    static HAS_CACHE: std::cell::RefCell<Option<HasCache>> = const { std::cell::RefCell::new(None) };
    static HAS_POOL: std::cell::RefCell<Vec<HasCache>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Cache `:has(...)` evaluations across a single read-only styling pass on
/// `doc`. Because `doc` and the prepared selectors are immutable for the
/// duration of `f`, repeated `:has(...)` checks on ancestors such as `<html>`
/// or `<body>` avoid re-walking the DOM subtree for every candidate element.
pub fn with_has_cache<R>(doc: &Document, f: impl FnOnce() -> R) -> R {
    let n = doc.nodes.len();
    let mut fresh = HAS_POOL.with(|p| p.borrow_mut().pop()).unwrap_or_else(|| HasCache {
        doc: std::ptr::null(),
        nodes: 0,
        entries: std::collections::HashMap::new(),
    });
    fresh.doc = doc as *const Document;
    fresh.nodes = n;
    fresh.entries.clear();
    let previous = HAS_CACHE.with(|c| c.borrow_mut().replace(fresh));
    struct Restore(Option<HasCache>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let previous = self.0.take();
            let finished = HAS_CACHE.with(|c| std::mem::replace(&mut *c.borrow_mut(), previous));
            if let Some(mut cache) = finished {
                cache.entries.clear();
                HAS_POOL.with(|p| {
                    let mut pool = p.borrow_mut();
                    if pool.len() < 2 {
                        pool.push(cache);
                    }
                });
            }
        }
    }
    let _restore = Restore(previous);
    f()
}

/// Temporarily suspend the `:has(...)` cache (used when matching a stack-cloned
/// temporary `Selector` whose heap buffer addresses may be reused).
pub fn without_has_cache<R>(f: impl FnOnce() -> R) -> R {
    let previous = HAS_CACHE.with(|c| c.borrow_mut().take());
    struct Restore(Option<HasCache>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let previous = self.0.take();
            HAS_CACHE.with(|c| *c.borrow_mut() = previous);
        }
    }
    let _restore = Restore(previous);
    f()
}

pub fn with_sibling_cache<R>(doc: &Document, f: impl FnOnce() -> R) -> R {
    let n = doc.nodes.len();
    let mut fresh = SIBLING_POOL.with(|p| p.borrow_mut().pop()).unwrap_or_else(|| SiblingCache {
        doc: std::ptr::null(),
        nodes: 0,
        epoch: 0,
        info: Vec::new(),
        done_epoch: Vec::new(),
        scratch_found: Vec::new(),
    });
    fresh.reset(doc as *const Document, n);
    let previous = SIBLING_CACHE.with(|c| c.borrow_mut().replace(fresh));
    struct Restore(Option<SiblingCache>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let previous = self.0.take();
            let finished = SIBLING_CACHE.with(|c| std::mem::replace(&mut *c.borrow_mut(), previous));
            if let Some(cache) = finished {
                SIBLING_POOL.with(|p| {
                    let mut pool = p.borrow_mut();
                    if pool.len() < 2 {
                        pool.push(cache);
                    }
                });
            }
        }
    }
    let _restore = Restore(previous);
    f()
}

#[inline]
fn sibling_info(doc: &Document, el: NodeId) -> SiblingInfo {
    let Some(p) = doc.parent(el) else { return sibling_info_uncached(doc, el) };
    let cached = SIBLING_CACHE.with(|c| {
        let mut c = c.borrow_mut();
        let cache = c.as_mut().filter(|cache| std::ptr::eq(cache.doc, doc) && cache.nodes == doc.nodes.len())?;
        if cache.done_epoch[p] != cache.epoch {
            cache.done_epoch[p] = cache.epoch;
            sibling_infos_into(doc, p, &mut cache.info, &mut cache.scratch_found);
        }
        Some(cache.info[el])
    });
    cached.unwrap_or_else(|| sibling_info_uncached(doc, el))
}

/// The element siblings after `el`, nearest first.
fn following_element_siblings(doc: &Document, el: NodeId) -> impl Iterator<Item = NodeId> + '_ {
    let after = match doc.parent(el) {
        Some(p) => doc.children(p).get(sibling_info(doc, el).child_pos as usize + 1..).unwrap_or(&[]),
        None => &[][..],
    };
    after.iter().copied().filter(|&c| doc.element(c).is_some())
}

#[inline]
pub fn matches(sel: &Selector, doc: &Document, el: NodeId) -> bool {
    if !sel.scopes.is_empty() {
        return matches_with_scope_proximity(sel, doc, el, None).is_some();
    }
    matches_unscoped(sel, doc, el)
}

#[inline]
fn matches_unscoped(sel: &Selector, doc: &Document, el: NodeId) -> bool {
    let n = sel.compounds.len();
    if n == 1 {
        return match_compound(&sel.compounds[0], doc, el, false);
    }
    if n == 2 && !sel.compounds[0].has_host {
        if !match_compound(&sel.compounds[1], doc, el, false) {
            return false;
        }
        match sel.combinators[0] {
            Combinator::Child => {
                if doc.parent(el).is_some_and(|p| doc.is_shadow_root(p)) {
                    return parent_element(doc, el).is_some_and(|p| match_compound_featureless(&sel.compounds[0], doc, p));
                }
                return parent_element(doc, el).is_some_and(|p| match_compound(&sel.compounds[0], doc, p, false));
            }
            Combinator::Descendant => {
                let mut child = el;
                let mut cur = parent_element(doc, el);
                while let Some(p) = cur {
                    if doc.parent(child).is_some_and(|pr| doc.is_shadow_root(pr)) {
                        return match_compound_featureless(&sel.compounds[0], doc, p);
                    }
                    if match_compound(&sel.compounds[0], doc, p, false) {
                        return true;
                    }
                    child = p;
                    cur = parent_element(doc, p);
                }
                return false;
            }
            _ => {}
        }
    }
    match_from(sel, n - 1, doc, el, false) == Match::Yes
}

/// Match `sel` against a featureless shadow host `el` (with optional implicit
/// `@scope` root `implicit_root`), returning scope proximity on match.
/// Only single-compound selectors whose subject matches as featureless can match
/// a shadow host directly from inside its own shadow tree (CSS Scoping 1 §3.1).
pub fn matches_featureless_with_scope_proximity(sel: &Selector, doc: &Document, el: NodeId, implicit_root: Option<NodeId>) -> Option<u32> {
    if sel.compounds.len() != 1 {
        return None;
    }
    if sel.scopes.is_empty() {
        return match_compound_featureless(&sel.compounds[0], doc, el).then_some(u32::MAX);
    }
    let last = sel.scopes.last().unwrap();
    if !last.uses_scope_pseudo && !match_compound_featureless(&sel.compounds[0], doc, el) {
        return None;
    }
    let chain = [el];
    let min_hops = if last.uses_scope_pseudo { 0 } else { 1 };
    match_scope_chain(&sel.scopes, doc, &chain, true, min_hops, implicit_root, &|root_el| {
        if last.uses_scope_pseudo {
            let outer = SCOPE_ELEMENT.replace(Some(root_el));
            let ok = match_compound_featureless(&sel.compounds[0], doc, el);
            SCOPE_ELEMENT.set(outer);
            ok
        } else {
            true
        }
    })
}

/// Match `sel` against `el` (with optional implicit `@scope` root `implicit_root`,
/// the parent node of the owning `<style>` element). Returns `Some(u32::MAX)` for
/// unscoped matches, or `Some(hops)` (minimum ancestor hops to the innermost
/// matching `@scope` root, CSS Cascade 6 §6.1) for scoped matches.
pub fn matches_with_scope_proximity(sel: &Selector, doc: &Document, el: NodeId, implicit_root: Option<NodeId>) -> Option<u32> {
    if sel.scopes.is_empty() {
        return matches_unscoped(sel, doc, el).then_some(u32::MAX);
    }
    let last = sel.scopes.last().unwrap();
    if !last.uses_scope_pseudo && !matches_unscoped(sel, doc, el) {
        return None;
    }
    let (chain, last_is_shadow_host) = scope_ancestor_chain(doc, el);
    let min_hops = if last.uses_scope_pseudo { 0 } else { 1 };
    match_scope_chain(&sel.scopes, doc, &chain, last_is_shadow_host, min_hops, implicit_root, &|root_el| {
        if last.uses_scope_pseudo {
            let outer = SCOPE_ELEMENT.replace(Some(root_el));
            let ok = matches_unscoped(sel, doc, el);
            SCOPE_ELEMENT.set(outer);
            ok
        } else {
            true
        }
    })
}

fn scope_ancestor_chain(doc: &Document, el: NodeId) -> (Vec<NodeId>, bool) {
    let mut chain: Vec<NodeId> = Vec::with_capacity(16);
    let mut cur = Some(el);
    while let Some(n) = cur {
        chain.push(n);
        if let Some(p) = doc.parent(n) {
            if doc.is_shadow_root(p) {
                if let Some(host) = doc.parent(p) {
                    chain.push(host);
                    return (chain, true);
                }
                break;
            }
            cur = if doc.element(p).is_some() { Some(p) } else { None };
        } else {
            break;
        }
    }
    (chain, false)
}

#[allow(clippy::too_many_arguments)]
fn match_scope_chain(
    layers: &[ScopeLayer],
    doc: &Document,
    chain: &[NodeId],
    last_is_shadow_host: bool,
    min_hops: usize,
    implicit_root: Option<NodeId>,
    eval_subject: &dyn Fn(NodeId) -> bool,
) -> Option<u32> {
    let Some((inner, outer)) = layers.split_last() else {
        return eval_subject(chain[0]).then_some(u32::MAX);
    };
    if min_hops >= chain.len() {
        return None;
    }
    let is_implicit_root = |r: NodeId| -> bool {
        match implicit_root {
            Some(owner) if doc.is_shadow_root(owner) => doc.shadow_root(r) == Some(owner),
            Some(owner) => r == owner,
            None => doc.document_element() == Some(r),
        }
    };
    let match_node = |s: &Selector, node: NodeId, idx: usize| -> bool {
        if last_is_shadow_host && idx + 1 == chain.len() {
            s.compounds.len() == 1 && match_compound_featureless(&s.compounds[0], doc, node)
        } else {
            matches(s, doc, node)
        }
    };
    for hops in min_hops..chain.len() {
        let r = chain[hops];
        let root_ok = match &inner.root {
            None => {
                is_implicit_root(r)
                    && (outer.is_empty() || match_scope_chain(outer, doc, chain, last_is_shadow_host, hops, implicit_root, &|_| true).is_some())
            }
            Some(root_sels) => {
                if outer.is_empty() {
                    root_sels.iter().any(|s| match_node(s, r, hops))
                } else if !inner.root_uses_scope {
                    // Check `root_sels` cheaply first before recursing into outer scopes.
                    root_sels.iter().any(|s| match_node(s, r, hops))
                        && match_scope_chain(outer, doc, chain, last_is_shadow_host, hops, implicit_root, &|_| true).is_some()
                } else {
                    match_scope_chain(outer, doc, chain, last_is_shadow_host, hops, implicit_root, &|outer_r| {
                        let prev = SCOPE_ELEMENT.replace(Some(outer_r));
                        let ok = root_sels.iter().any(|s| match_node(s, r, hops));
                        SCOPE_ELEMENT.set(prev);
                        ok
                    })
                    .is_some()
                }
            }
        };
        if !root_ok {
            continue;
        }
        // Check limit across the entire path from `chain[0]` (`el`) up to `r`,
        // so outer layers also exclude `el` without a second recursive pass.
        if let Some(limit_sels) = &inner.limit {
            let prev = SCOPE_ELEMENT.replace(Some(r));
            let hit_limit = (0..=hops).any(|j| limit_sels.iter().any(|s| match_node(s, chain[j], j)));
            SCOPE_ELEMENT.set(prev);
            if hit_limit {
                continue;
            }
        }
        if eval_subject(r) {
            return Some(hops as u32);
        }
    }
    None
}

/// [`matches`], first rejecting `sel` cheaply when `filter` (holding `el`'s
/// ancestors) shows that an ancestor it needs is missing.
pub fn matches_with_filter(sel: &Selector, doc: &Document, el: NodeId, filter: &AncestorFilter) -> bool {
    filter.may_match(sel) && matches(sel, doc, el)
}

/// [`matches_with_scope_proximity`] with the ancestor Bloom filter pre-check.
pub fn matches_with_filter_and_scope(sel: &Selector, doc: &Document, el: NodeId, filter: &AncestorFilter, implicit_root: Option<NodeId>) -> Option<u32> {
    if !filter.may_match(sel) {
        return None;
    }
    matches_with_scope_proximity(sel, doc, el, implicit_root)
}

/// A counting Bloom filter of the tag names, ids and classes of a chain of
/// ancestors. A style pass pushes each element before visiting its children
/// and pops it after; [`AncestorFilter::may_match`] then rejects most
/// selectors whose descendant/child parts cannot match without walking up
/// the tree.
#[derive(Clone)]
pub struct AncestorFilter {
    counters: Box<[u8; FILTER_SLOTS]>,
    /// The hashes added by each pushed element, to remove them again.
    pushed: Vec<Vec<u32>>,
}

const FILTER_SLOTS: usize = 4096;

impl Default for AncestorFilter {
    fn default() -> Self {
        AncestorFilter { counters: Box::new([0; FILTER_SLOTS]), pushed: Vec::new() }
    }
}

impl AncestorFilter {
    pub fn new() -> Self {
        Self::default()
    }

    /// A filter holding the ancestors of `el` (crossing shadow roots to the
    /// host, as matching does), but not `el` itself.
    pub fn for_element(doc: &Document, el: NodeId) -> Self {
        let mut chain = Vec::new();
        let mut at = parent_element(doc, el);
        while let Some(p) = at {
            chain.push(p);
            at = parent_element(doc, p);
        }
        let mut filter = Self::new();
        for &p in chain.iter().rev() {
            filter.push(doc, p);
        }
        filter
    }

    /// Add an element (the next ancestor down).
    pub fn push(&mut self, doc: &Document, el: NodeId) {
        let mut hashes = Vec::new();
        if let Some(e) = doc.element(el) {
            hashes.push(hash_key(b't', &e.name.to_ascii_lowercase()));
            if let Some(id) = e.attr("id") {
                hashes.push(hash_key(b'i', id));
            }
            if let Some(class) = e.attr("class") {
                hashes.extend(class.split_ascii_whitespace().map(|c| hash_key(b'c', c)));
            }
        }
        for &h in &hashes {
            for slot in slots(h) {
                // A saturated counter stays put, so it is never wrongly emptied.
                if self.counters[slot] < u8::MAX {
                    self.counters[slot] += 1;
                }
            }
        }
        self.pushed.push(hashes);
    }

    /// Remove the element pushed last.
    pub fn pop(&mut self) {
        for h in self.pushed.pop().unwrap_or_default() {
            for slot in slots(h) {
                if self.counters[slot] < u8::MAX {
                    self.counters[slot] -= 1;
                }
            }
        }
    }

    /// How many elements are pushed.
    pub fn depth(&self) -> usize {
        self.pushed.len()
    }

    /// False when some tag, id or class `sel` needs on an ancestor is
    /// certainly absent; true when it may match.
    pub fn may_match(&self, sel: &Selector) -> bool {
        sel.ancestor_hashes.iter().all(|&h| slots(h).iter().all(|&s| self.counters[s] > 0))
    }
}

/// Two filter slots from one 32-bit hash.
fn slots(h: u32) -> [usize; 2] {
    [(h as usize) % FILTER_SLOTS, ((h >> 12) as usize) % FILTER_SLOTS]
}

/// FNV-1a over a kind byte (tag, id, class) and the text.
fn hash_key(kind: u8, s: &str) -> u32 {
    let mut h: u32 = 0x811c9dc5;
    for b in std::iter::once(kind).chain(s.bytes()) {
        h ^= b as u32;
        h = h.wrapping_mul(0x01000193);
    }
    h
}

/// The tags, ids and classes that elements on the subject's ancestor chain
/// must have: those of each compound left of a child or descendant combinator.
fn ancestor_hashes(compounds: &[Compound], combinators: &[Combinator]) -> Vec<u32> {
    let mut out = Vec::new();
    for (c, comb) in compounds.iter().zip(combinators) {
        if matches!(comb, Combinator::Child | Combinator::Descendant) {
            out.extend(c.tag.iter().map(|t| hash_key(b't', t)));
            out.extend(c.ids.iter().map(|i| hash_key(b'i', i)));
            out.extend(c.classes.iter().map(|k| hash_key(b'c', k)));
        }
    }
    out
}

/// The outcome of matching part of a selector, which tells the combinator
/// loops further right whether trying other elements can still succeed
/// (the scheme WebKit and Servo use to keep descendant matching linear).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Match {
    Yes,
    /// Another sibling to the right might still match.
    RestartFromLaterSibling,
    /// Only another ancestor (at the nearest descendant combinator) might.
    RestartFromDescendant,
    /// Nothing will: give up.
    NoGlobally,
}

thread_local! {
    /// The element `:scope` stands for during [`matches_in_scope`].
    static SCOPE_ELEMENT: std::cell::Cell<Option<NodeId>> = const { std::cell::Cell::new(None) };
    static TARGET_ELEMENT: std::cell::Cell<Option<NodeId>> = const { std::cell::Cell::new(None) };
    static XML_MODE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The WebVTT root List of WebVTT Node Objects (`[x-slop-cue="bg"]`) while
    /// matching `::cue(selector)` (WebVTT §8.2).
    static CUE_ROOT: std::cell::Cell<Option<NodeId>> = const { std::cell::Cell::new(None) };
}

/// Whether the current styling/matching context is an XML document.
pub fn is_xml_document() -> bool {
    XML_MODE.get()
}

/// Run `f` with `:target` matching `target` and XML case-sensitivity set to `xml`.
pub fn with_match_context<R>(target: Option<NodeId>, xml: bool, f: impl FnOnce() -> R) -> R {
    let prev_target = TARGET_ELEMENT.replace(target);
    let prev_xml = XML_MODE.replace(xml);
    let res = f();
    TARGET_ELEMENT.set(prev_target);
    XML_MODE.set(prev_xml);
    res
}

/// [`matches`] with `:scope` meaning `scope`, as in `scope.querySelector(...)`.
pub fn matches_in_scope(sel: &Selector, doc: &Document, el: NodeId, scope: NodeId) -> bool {
    let outer = SCOPE_ELEMENT.replace(Some(scope));
    let result = matches(sel, doc, el);
    SCOPE_ELEMENT.set(outer);
    result
}

/// Run `f` with `:scope` and top-level `&` bound to `scope`.
pub fn with_scope<R>(scope: Option<NodeId>, f: impl FnOnce() -> R) -> R {
    let outer = SCOPE_ELEMENT.replace(scope);
    let result = f();
    SCOPE_ELEMENT.set(outer);
    result
}

/// Attach an enclosing `@scope [(root)] [to (limit)]` layer to `sel`
/// (CSS Cascade 6 §2.5). `root == None` means an implicit scope (parent of
/// the owning `<style>` element).
pub fn scope_selector_layer(sel: &mut Selector, root: Option<Vec<Selector>>, limit: Option<Vec<Selector>>, uses_scope_pseudo: bool) {
    fn contains_scope(s: &Selector) -> bool {
        fn has_in_pc(p: &PseudoClass) -> bool {
            match p {
                PseudoClass::Scope | PseudoClass::NestingScope => true,
                PseudoClass::Not(l)
                | PseudoClass::Is(l)
                | PseudoClass::Where(l)
                | PseudoClass::Host(l)
                | PseudoClass::HostContext(l)
                | PseudoClass::NthOf(_, _, _, l)
                | PseudoClass::ScopeRoot(l) => l.iter().any(contains_scope),
                PseudoClass::Has(l) => l.iter().any(|(_, s)| contains_scope(s)),
                _ => false,
            }
        }
        s.compounds.iter().any(|c| c.pseudo_classes.iter().any(has_in_pc))
    }
    let uses = uses_scope_pseudo || contains_scope(sel);
    let root_uses = root.as_ref().is_some_and(|r| r.iter().any(contains_scope));
    sel.scopes.insert(0, ScopeLayer { root, limit, uses_scope_pseudo: uses, root_uses_scope: root_uses });
    if sel.scopes.iter().any(|l| l.root.as_ref().is_some_and(|r| r.iter().any(Selector::uses_sibling_info)) || l.limit.as_ref().is_some_and(|r| r.iter().any(Selector::uses_sibling_info))) {
        sel.uses_sibling = true;
    }
}

/// Resolve a selector inside `@scope (root) to (limit)`: `:scope` (also in
/// pseudo-class arguments) becomes the scoping root, and with a limit, the
/// subject must not be at or below a limit element inside the root.
pub fn scope_selector(sel: &mut Selector, root: &[Selector], limit: Option<&[Selector]>) {
    scope_selector_layer(sel, Some(root.to_vec()), limit.map(|l| l.to_vec()), false);
}

/// Does `sel` select the pseudo-element `pseudo` ("before"/"after") of `el`?
pub fn matches_pseudo(sel: &Selector, doc: &Document, el: NodeId, pseudo: &str) -> bool {
    matches_pseudo_with_scope(sel, doc, el, pseudo, None).is_some()
}

pub fn matches_pseudo_with_scope(sel: &Selector, doc: &Document, el: NodeId, pseudo: &str, implicit_root: Option<NodeId>) -> Option<u32> {
    let subject = sel.subject();
    if subject.pseudo_name.as_deref() != Some(pseudo) {
        return None;
    }
    if sel.scopes.is_empty() {
        return (match_from(sel, sel.compounds.len() - 1, doc, el, true) == Match::Yes).then_some(u32::MAX);
    }
    let last = sel.scopes.last().unwrap();
    if !last.uses_scope_pseudo && match_from(sel, sel.compounds.len() - 1, doc, el, true) != Match::Yes {
        return None;
    }
    let (chain, last_is_shadow_host) = scope_ancestor_chain(doc, el);
    let min_hops = if last.uses_scope_pseudo { 0 } else { 1 };
    match_scope_chain(&sel.scopes, doc, &chain, last_is_shadow_host, min_hops, implicit_root, &|root_el| {
        if last.uses_scope_pseudo {
            let prev = SCOPE_ELEMENT.replace(Some(root_el));
            let ok = match_from(sel, sel.compounds.len() - 1, doc, el, true) == Match::Yes;
            SCOPE_ELEMENT.set(prev);
            ok
        } else {
            true
        }
    })
}

/// Does a `::part(...)` selector `sel` match shadow-tree element `part_el`
/// hosted by `host_el`? (CSS Shadow Parts 1 §2.1)
pub fn matches_part(sel: &Selector, doc: &Document, part_el: NodeId, host_el: NodeId) -> bool {
    let subject = sel.subject();
    if !subject.is_part_like() {
        return false;
    }
    let Some(part_attr) = doc.element(part_el).and_then(|e| e.attr("part")) else {
        return false;
    };
    if !subject.part_names.iter().all(|want| part_attr.split_ascii_whitespace().any(|p| p == want)) {
        return false;
    }
    if !subject.part_pseudo_classes.is_empty() {
        let cue_root = if subject.pseudo_name.as_deref() == Some("cue") {
            let mut cur = Some(part_el);
            let mut found = None;
            while let Some(n) = cur {
                if doc.element(n).is_some_and(|e| matches!(e.attr("x-slop-cue"), Some("bg" | "cue"))) {
                    found = Some(n);
                    break;
                }
                cur = doc.parent(n).filter(|&p| !doc.is_shadow_root(p));
            }
            found
        } else {
            None
        };
        let prev = CUE_ROOT.replace(cue_root);
        let ok = subject.part_pseudo_classes.iter().all(|p| match_pseudo(p, doc, part_el));
        CUE_ROOT.set(prev);
        if !ok {
            return false;
        }
    }
    match_from(sel, sel.compounds.len() - 1, doc, host_el, true) == Match::Yes
}

/// Match a compound against a featureless element (such as a shadow host
/// reached from inside its shadow tree; Selectors 4 §3.7).
/// Only `:host`, `:host(...)`, `:host-context(...)`, and logical combinations
/// (`:is`/`:where`/double-negated `:not`) of featureless-compatible selectors
/// can match; type, `*`, `#id`, `.class`, `[attr]`, and plain `:not(...)` never match.
fn match_compound_featureless(c: &Compound, doc: &Document, el: NodeId) -> bool {
    if c.pseudo_element || c.tag.is_some() || c.has_universal || !c.ids.is_empty() || !c.classes.is_empty() || !c.class_prefixes.is_empty() || !c.attrs.is_empty() {
        return false;
    }
    if !c.pseudo_classes.iter().any(|p| !matches!(p, PseudoClass::Has(_))) {
        return false;
    }
    c.pseudo_classes.iter().all(|p| match p {
        PseudoClass::Host(list) => doc.shadow_root(el).is_some() && (list.is_empty() || list.iter().any(|s| matches(s, doc, el))),
        PseudoClass::HostContext(list) => match_host_context(list, doc, el),
        PseudoClass::Scope | PseudoClass::NestingScope => SCOPE_ELEMENT.get() == Some(el),
        PseudoClass::Is(list) | PseudoClass::Where(list) => {
            list.iter().any(|s| s.compounds.len() == 1 && match_compound_featureless(&s.compounds[0], doc, el))
        }
        PseudoClass::Not(list) => {
            pseudo_can_match_featureless_host(p)
                && !list.iter().any(|s| s.compounds.len() == 1 && match_compound_featureless_negated(&s.compounds[0], doc, el))
        }
        PseudoClass::Has(list) => match_has(list, doc, el, true),
        _ => false,
    })
}

/// Evaluate a compound inside `:not(...)` on a featureless element: allows
/// nested `:not(:host)` to evaluate to `!match_compound_featureless(:host)`
/// so `:not(:not(:host))` and `:not(div, :not(:host))` work per Selectors 4 §3.7.
fn match_compound_featureless_negated(c: &Compound, doc: &Document, el: NodeId) -> bool {
    if c.pseudo_element || c.tag.is_some() || c.has_universal || !c.ids.is_empty() || !c.classes.is_empty() || !c.class_prefixes.is_empty() || !c.attrs.is_empty() {
        return false;
    }
    if c.pseudo_classes.is_empty() {
        return false;
    }
    c.pseudo_classes.iter().all(|p| match p {
        PseudoClass::Host(list) => doc.shadow_root(el).is_some() && (list.is_empty() || list.iter().any(|s| matches(s, doc, el))),
        PseudoClass::HostContext(list) => match_host_context(list, doc, el),
        PseudoClass::Scope | PseudoClass::NestingScope => SCOPE_ELEMENT.get() == Some(el),
        PseudoClass::Is(list) | PseudoClass::Where(list) => {
            list.iter().any(|s| s.compounds.len() == 1 && match_compound_featureless_negated(&s.compounds[0], doc, el))
        }
        PseudoClass::Not(list) => {
            !list.iter().any(|s| s.compounds.len() == 1 && match_compound_featureless(&s.compounds[0], doc, el))
        }
        PseudoClass::Has(list) => match_has(list, doc, el, true),
        _ => false,
    })
}

/// Match `sel.compounds[..=i]` with compound `i` on `el`, right to left.
/// `originating`: the subject's pseudo-element is ignored (`matches_pseudo`).
fn match_from(sel: &Selector, i: usize, doc: &Document, el: NodeId, originating: bool) -> Match {
    match_from_anchored(sel, i, doc, el, originating, None)
}

fn match_from_anchored(sel: &Selector, i: usize, doc: &Document, el: NodeId, originating: bool, anchor: Option<(Combinator, NodeId)>) -> Match {
    let last = sel.compounds.len() - 1;
    if !match_compound(&sel.compounds[i], doc, el, originating && i == last) {
        return Match::RestartFromLaterSibling;
    }
    if i == 0 {
        return match anchor {
            None => Match::Yes,
            Some((Combinator::Child, anc)) => {
                let matched = if doc.is_shadow_root(anc) {
                    doc.parent(el) == Some(anc)
                } else {
                    parent_element(doc, el) == Some(anc)
                };
                if matched { Match::Yes } else { Match::RestartFromLaterSibling }
            }
            Some((Combinator::Descendant, anc)) => {
                if doc.is_shadow_root(anc) {
                    let mut cur = doc.parent(el);
                    while let Some(p) = cur {
                        if p == anc {
                            return Match::Yes;
                        }
                        if doc.is_shadow_root(p) {
                            return Match::NoGlobally;
                        }
                        cur = doc.parent(p);
                    }
                    return Match::NoGlobally;
                }
                let mut cur = parent_element(doc, el);
                while let Some(p) = cur {
                    if p == anc {
                        return Match::Yes;
                    }
                    cur = parent_element(doc, p);
                }
                Match::NoGlobally
            }
            Some((Combinator::NextSibling, anc)) => {
                let before = match doc.parent(el) {
                    Some(p) => &doc.children(p)[..sibling_info(doc, el).child_pos as usize],
                    None => return Match::RestartFromDescendant,
                };
                let prev = before.iter().rev().copied().find(|&n| doc.element(n).is_some());
                if prev == Some(anc) { Match::Yes } else { Match::RestartFromLaterSibling }
            }
            Some((Combinator::SubsequentSibling, anc)) => {
                let before = match doc.parent(el) {
                    Some(p) => &doc.children(p)[..sibling_info(doc, el).child_pos as usize],
                    None => return Match::RestartFromDescendant,
                };
                if before.contains(&anc) { Match::Yes } else { Match::RestartFromDescendant }
            }
        };
    }
    let combinator = sel.combinators[i - 1];
    match combinator {
        Combinator::Child => {
            let crossing_shadow = doc.parent(el).is_some_and(|p| doc.is_shadow_root(p));
            let Some(candidate) = parent_element(doc, el) else { return Match::NoGlobally };
            if crossing_shadow {
                // Stepping from shadow tree onto the shadow host: host is featureless
                // and cannot have further ancestors matched from inside the shadow tree.
                if i - 1 == 0 && anchor.is_none() && match_compound_featureless(&sel.compounds[0], doc, candidate) {
                    return Match::Yes;
                }
                return Match::NoGlobally;
            }
            if sel.compounds[i - 1].has_host {
                return Match::RestartFromDescendant;
            }
            match match_from_anchored(sel, i - 1, doc, candidate, originating, anchor) {
                r @ (Match::Yes | Match::NoGlobally) => r,
                _ => Match::RestartFromDescendant,
            }
        }
        Combinator::Descendant => {
            let wants_host = sel.compounds[i - 1].has_host;
            let mut child = el;
            let mut up = parent_element(doc, el);
            while let Some(candidate) = up {
                let crossing_shadow = doc.parent(child).is_some_and(|p| doc.is_shadow_root(p));
                if crossing_shadow {
                    if i - 1 == 0 && anchor.is_none() && match_compound_featureless(&sel.compounds[0], doc, candidate) {
                        return Match::Yes;
                    }
                    return Match::NoGlobally;
                }
                up = parent_element(doc, candidate);
                let result = if wants_host {
                    Match::RestartFromLaterSibling
                } else {
                    match_from_anchored(sel, i - 1, doc, candidate, originating, anchor)
                };
                child = candidate;
                match result {
                    Match::Yes | Match::NoGlobally => return result,
                    _ => {}
                }
            }
            Match::NoGlobally
        }
        Combinator::NextSibling | Combinator::SubsequentSibling => {
            let before = match doc.parent(el) {
                Some(p) => &doc.children(p)[..sibling_info(doc, el).child_pos as usize],
                None => return Match::RestartFromDescendant,
            };
            let mut back = before.len();
            let wants_host = sel.compounds[i - 1].has_host;
            loop {
                let mut found = None;
                while back > 0 {
                    back -= 1;
                    if doc.element(before[back]).is_some() {
                        found = Some(before[back]);
                        break;
                    }
                }
                let Some(candidate) = found else { return Match::RestartFromDescendant };
                let result = if wants_host {
                    Match::RestartFromLaterSibling
                } else {
                    match_from_anchored(sel, i - 1, doc, candidate, originating, anchor)
                };
                match (result, combinator) {
                    (Match::Yes | Match::NoGlobally, _) | (_, Combinator::NextSibling) => return result,
                    (Match::RestartFromDescendant, Combinator::SubsequentSibling) => return result,
                    _ => {}
                }
            }
        }
    }
}

#[inline]
fn class_contains(class_attr: &str, want: &str, quirks: bool) -> bool {
    let clen = class_attr.len();
    let wlen = want.len();
    if clen == wlen {
        return if quirks { class_attr.eq_ignore_ascii_case(want) } else { class_attr == want };
    }
    if clen < wlen {
        return false;
    }
    let bytes = class_attr.as_bytes();
    let w = want.as_bytes();
    let mut i = 0;
    while i < clen {
        while i < clen && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let start = i;
        while i < clen && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i - start == wlen && if quirks { bytes[start..i].eq_ignore_ascii_case(w) } else { &bytes[start..i] == w } {
            return true;
        }
    }
    false
}

#[inline]
/// Match a single `Compound` (ignoring any pseudo-element flag) against `el`,
/// e.g. for `::slotted(<compound>)`.
pub fn matches_compound_only(c: &Compound, doc: &Document, el: NodeId) -> bool {
    match_compound(c, doc, el, true)
}

fn match_compound(c: &Compound, doc: &Document, el: NodeId, ignore_pseudo_element: bool) -> bool {
    let Some(e) = doc.element(el) else { return false };
    if c.pseudo_element && !ignore_pseudo_element {
        return false;
    }
    if let Some(tag) = &c.tag {
        // WebVTT §8.2: the root List of WebVTT Node Objects has no name.
        if CUE_ROOT.get() == Some(el) {
            return false;
        }
        let xml = doc.xml || XML_MODE.get();
        if xml || e.namespace != Namespace::Html {
            let raw = c.raw_tag.as_deref().unwrap_or(tag.as_str());
            if e.name != raw {
                return false;
            }
        } else if e.name != *tag && !e.name.eq_ignore_ascii_case(tag) {
            return false;
        }
    }
    if let Some(ns) = c.namespace {
        let matched = if CUE_ROOT.get().is_some() {
            // WebVTT §8.2: WebVTT Node Objects have no namespace (null namespace).
            ns.is_none()
        } else {
            match ns {
                None => e.namespace == Namespace::Other && !doc.namespaces.contains_key(&el),
                Some(want) => e.namespace == want,
            }
        };
        if !matched {
            return false;
        }
    }
    if !c.ids.is_empty() {
        let Some(eid) = e.attr("id") else { return false };
        let quirks = doc.quirks_mode;
        if !c.ids.iter().all(|id| if quirks { eid.eq_ignore_ascii_case(id.as_str()) } else { eid == id.as_str() }) {
            return false;
        }
    }
    if !c.classes.is_empty() {
        let Some(class) = e.attr("class") else { return false };
        let quirks = doc.quirks_mode;
        if c.classes.len() == 1 {
            if !class_contains(class, &c.classes[0], quirks) {
                return false;
            }
        } else if !c.classes.iter().all(|want| class_contains(class, want, quirks)) {
            return false;
        }
    }
    if !c.class_prefixes.is_empty() {
        let Some(class) = e.attr("class") else { return false };
        let quirks = doc.quirks_mode;
        for prefix in &c.class_prefixes {
            let found = class.split(|ch: char| matches!(ch, ' ' | '\t' | '\n' | '\x0C' | '\r')).any(|tok| {
                if quirks {
                    tok.get(..prefix.len()).is_some_and(|p| p.eq_ignore_ascii_case(prefix))
                } else {
                    tok.starts_with(prefix.as_str())
                }
            });
            if !found {
                return false;
            }
        }
    }
    if !c.attrs.is_empty() {
        for a in &c.attrs {
            if !match_attr_on_element(a, doc, e) {
                return false;
            }
        }
    }
    if !c.pseudo_classes.is_empty() {
        for p in &c.pseudo_classes {
            let ok = match p {
                PseudoClass::Has(list) if c.has_host => match_has(list, doc, el, true),
                _ => match_pseudo(p, doc, el),
            };
            if !ok {
                return false;
            }
        }
    }
    true
}

#[inline]
fn match_attr_on_element(a: &AttrSelector, doc: &Document, e: &ElementData) -> bool {
    let xml = doc.xml || XML_MODE.get();
    if a.namespace == AttrNamespace::None && e.namespace == Namespace::Html && !xml {
        for at in &e.attrs {
            if at.ns.is_none() && at.name == a.name && match_attr(a, e, &at.value, false, xml) {
                return true;
            }
        }
        return false;
    }
    attr_values(e, a, xml).any(|(value, has_ns)| match_attr(a, e, value, has_ns, xml))
}

/// The values of the attributes an attribute selector names (several for `[*|name]`),
/// paired with whether the attribute is in a namespace.
fn attr_values<'a>(e: &'a ElementData, a: &'a AttrSelector, xml: bool) -> impl Iterator<Item = (&'a str, bool)> + 'a {
    let html = e.namespace == Namespace::Html && !xml;
    e.attrs
        .iter()
        .filter(move |at| {
            // Selectors 4 §6.3: HTML elements in HTML documents match against the
            // lower-cased selector attribute name; foreign elements & XML match exact case.
            let matches_name = |n: &str| if html { n == a.name } else { n == a.raw_name };
            let foreign = || if e.namespace == Namespace::Html { None } else { slop_html::dom::foreign_attribute(&at.name) };
            match &a.namespace {
                AttrNamespace::None => at.ns.is_none() && foreign().is_none() && matches_name(&at.name),
                AttrNamespace::Any => {
                    let loc = slop_html::dom::attr_local_name(at);
                    matches_name(loc) || foreign().is_some_and(|(_, l)| matches_name(l))
                }
                AttrNamespace::Prefixed(p) => {
                    foreign().is_some_and(|(fp, l)| fp == p && matches_name(l))
                        || at.ns.as_deref().is_some_and(|ns| {
                            let want_ns = match p.as_str() {
                                "xlink" => XLINK_NS,
                                "xml" => XML_NS,
                                "xmlns" => XMLNS_NS,
                                _ => "",
                            };
                            ns == want_ns && matches_name(slop_html::dom::attr_local_name(at))
                        })
                }
                AttrNamespace::Unknown => false,
            }
        })
        .map(|at| (at.value.as_str(), at.ns.is_some()))
}

#[inline]
fn match_attr(a: &AttrSelector, e: &ElementData, value: &str, attr_has_ns: bool, xml: bool) -> bool {
    let Some((op, want)) = &a.op else { return true };
    // Selectors 4 §6.4.1 & HTML "Case-sensitivity of selectors":
    // `i` flag and HTML's case-insensitive attribute list (only for null-namespace attributes
    // on HTML elements in HTML documents) both perform ASCII case-insensitive matching.
    let insensitive = a.case_insensitive || (!a.case_sensitive && !attr_has_ns && !xml && e.namespace == Namespace::Html && a.html_ci);
    if insensitive {
        attr_value_matches_ascii_ci(*op, value, want)
    } else {
        // The common case: compare in place, without copying.
        attr_value_matches(*op, value, want)
    }
}

fn match_pseudo(p: &PseudoClass, doc: &Document, el: NodeId) -> bool {
    use PseudoClass::*;
    let e = doc.element(el).unwrap();
    // 1-based position among the (same-type) element siblings, and their number.
    let position = |of_type: bool| -> (usize, usize) {
        let s = sibling_info(doc, el);
        if of_type {
            (s.type_index as usize + 1, s.type_total as usize)
        } else {
            (s.index as usize + 1, s.total as usize)
        }
    };
    // (1-based index, count) among the element siblings that pass `keep`.
    let position_by = |keep: &dyn Fn(NodeId) -> bool| -> (usize, usize) {
        let (before, after) = siblings_around(doc, el);
        let count = |s: &[NodeId]| s.iter().filter(|&&n| doc.element(n).is_some() && keep(n)).count();
        let earlier = count(before);
        (earlier + 1, earlier + 1 + count(after))
    };
    match p {
        Root => match CUE_ROOT.get() {
            Some(root) => el == root,
            None => doc.parent(el).is_some_and(|p| matches!(doc.node(p).data, NodeData::Document)),
        },
        Empty => doc.children(el).iter().all(|&c| match &doc.node(c).data {
            NodeData::Text(t) => t.is_empty(),
            NodeData::Comment(_) => true,
            _ => false,
        }),
        Link => matches!(e.name.as_str(), "a" | "area") && e.attr("href").is_some(),
        FirstChild => position(false).0 == 1,
        LastChild => {
            let (i, n) = position(false);
            i == n
        }
        OnlyChild => position(false).1 == 1,
        FirstOfType => position(true).0 == 1,
        LastOfType => {
            let (i, n) = position(true);
            i == n
        }
        OnlyOfType => position(true).1 == 1,
        Nth(a, b, of_type, from_end) => {
            let (i, n) = position(*of_type);
            let idx = if *from_end { (n - i + 1) as i32 } else { i as i32 };
            nth_matches(*a, *b, idx)
        }
        NthOf(a, b, from_end, list) => {
            if !list.iter().any(|s| matches(s, doc, el)) {
                return false;
            }
            let (i, n) = position_by(&|s| list.iter().any(|x| matches(x, doc, s)));
            let idx = if *from_end { (n - i + 1) as i32 } else { i as i32 };
            nth_matches(*a, *b, idx)
        }
        Lang(ranges) => {
            let lang = language(doc, el).to_ascii_lowercase();
            !lang.is_empty() && ranges.iter().any(|r| lang_extended_filter(r, &lang))
        }
        Dir(want) => want.is_some_and(|rtl| direction_rtl(doc, el) == rtl),
        Heading(levels) => heading_level(doc, el).is_some_and(|lvl| match levels {
            None => true,
            Some(list) => list.contains(&lvl),
        }),
        PlaceholderShown => {
            let text_input = e.is_html("textarea") || (e.is_html("input") && is_text_input(e.attr("type")));
            text_input
                && e.attr("placeholder").is_some()
                && if e.is_html("textarea") { doc.text_content(el).is_empty() } else { doc.input_value(el).is_none_or(str::is_empty) }
        }
        Required | Optional => {
            let can_require = matches!(e.name.as_str(), "select" | "textarea")
                || (e.name == "input" && !matches!(e.attr("type").map(str::to_ascii_lowercase).as_deref(), Some("hidden" | "range" | "color" | "submit" | "image" | "reset" | "button")));
            let can_require = can_require && e.namespace == Namespace::Html;
            can_require && (e.attr("required").is_some() == matches!(p, Required))
        }
        ReadWrite | ReadOnly => {
            let editable = e.namespace == Namespace::Html
                && ((e.name == "textarea" || (e.name == "input" && is_text_input(e.attr("type")))) && e.attr("readonly").is_none() && e.attr("disabled").is_none()
                    || is_content_editable(doc, el));
            editable == matches!(p, ReadWrite)
        }
        Default => {
            e.namespace == Namespace::Html
                && match e.name.as_str() {
                    "input" if matches!(e.attr("type").map(str::to_ascii_lowercase).as_deref(), Some("checkbox" | "radio")) => e.attr("checked").is_some(),
                    "option" => e.attr("selected").is_some(),
                    _ => false,
                }
        }
        Indeterminate => {
            e.namespace == Namespace::Html
                && match e.name.as_str() {
                    "progress" => e.attr("value").is_none(),
                    "input" if e.attr("type").is_some_and(|t| t.eq_ignore_ascii_case("checkbox")) => {
                        doc.indeterminate_nodes.contains(&el)
                    }
                    // A radio group with nothing checked.
                    "input" if e.attr("type").is_some_and(|t| t.eq_ignore_ascii_case("radio")) => {
                        let name = e.attr("name").unwrap_or("");
                        !doc.is_checked(el)
                            && (name.is_empty()
                                || !doc.parent(el).is_some_and(|p| {
                                    doc.children(p).iter().any(|&c| {
                                        doc.element(c).is_some_and(|x| x.is_html("input") && x.attr("name") == Some(name) && doc.is_checked(c))
                                    })
                                }))
                    }
                    _ => false,
                }
        }
        Open => {
            e.namespace == Namespace::Html
                && ((matches!(e.name.as_str(), "details" | "dialog") && e.attr("open").is_some())
                    || (e.name == "select" && doc.open_selects.contains(&el)))
        }
        Checked => {
            if e.is_html("option") {
                // Selectedness: a single select with nothing selected selects its first option.
                let select = std::iter::successors(doc.parent(el), |&p| doc.parent(p)).take(2).find(|&p| doc.element(p).is_some_and(|x| x.is_html("select")));
                return match select {
                    Some(s) => crate::validity::selected_options(doc, s).contains(&el),
                    None => e.attr("selected").is_some(),
                };
            }
            e.is_html("input")
                && matches!(e.attr("type").map(str::to_ascii_lowercase).as_deref(), Some("checkbox" | "radio"))
                && doc.is_checked(el)
        }
        Disabled => {
            e.namespace == Namespace::Html
                && matches!(e.name.as_str(), "input" | "button" | "select" | "textarea" | "option" | "optgroup" | "fieldset")
                && crate::validity::is_disabled(doc, el)
        }
        Enabled => {
            e.namespace == Namespace::Html
                && matches!(e.name.as_str(), "input" | "button" | "select" | "textarea" | "option" | "optgroup" | "fieldset")
                && !crate::validity::is_disabled(doc, el)
        }
        Valid => crate::validity::is_valid(doc, el),
        Invalid => crate::validity::is_invalid(doc, el),
        UserValid => {
            e.namespace == Namespace::Html
                && matches!(e.name.as_str(), "input" | "select" | "textarea")
                && doc.user_interacted.contains(&el)
                && crate::validity::is_valid(doc, el)
        }
        UserInvalid => {
            e.namespace == Namespace::Html
                && matches!(e.name.as_str(), "input" | "select" | "textarea")
                && doc.user_interacted.contains(&el)
                && crate::validity::is_invalid(doc, el)
        }
        Playing => {
            e.namespace == Namespace::Html
                && matches!(e.name.as_str(), "video" | "audio")
                && (doc.media_states.get(&el).copied().unwrap_or(0) & 1) != 0
        }
        Paused => {
            e.namespace == Namespace::Html
                && matches!(e.name.as_str(), "video" | "audio")
                && (doc.media_states.get(&el).copied().unwrap_or(0) & 1) == 0
        }
        Seeking => {
            e.namespace == Namespace::Html
                && matches!(e.name.as_str(), "video" | "audio")
                && (doc.media_states.get(&el).copied().unwrap_or(0) & 8) != 0
        }
        Muted => {
            e.namespace == Namespace::Html
                && matches!(e.name.as_str(), "video" | "audio")
                && {
                    let flags = doc.media_states.get(&el).copied().unwrap_or(0);
                    if (flags & 2) != 0 {
                        (flags & 4) != 0
                    } else {
                        e.attr("muted").is_some()
                    }
                }
        }
        Past => e.attr("x-slop-past").is_some(),
        Future => e.attr("x-slop-future").is_some(),
        State(name) => doc.custom_states.get(&el).is_some_and(|set| set.contains(name)),
        InRange => crate::validity::in_range(doc, el) == Some(true),
        OutOfRange => crate::validity::in_range(doc, el) == Some(false),
        Not(list) => !list.iter().any(|s| matches(s, doc, el)),
        Is(list) | Where(list) => list.iter().any(|s| matches(s, doc, el)),
        Host(list) => doc.shadow_root(el).is_some() && (list.is_empty() || list.iter().any(|s| matches(s, doc, el))),
        HostContext(list) => match_host_context(list, doc, el),
        Has(list) => match_has(list, doc, el, false),
        Defined => doc.is_defined_element(e),
        PopoverOpen => doc.open_popovers.contains(&el),
        Modal => doc.modal_dialogs.contains(&el) || doc.fullscreen_node == Some(el),
        Hover => doc.hovered_node.is_some_and(|h| is_ancestor_within_toplayer(doc, el, h)),
        Active => doc.active_node.is_some_and(|a| is_ancestor_within_toplayer(doc, el, a)),
        Focus => doc.focused_node == Some(el),
        FocusVisible => doc.focused_node == Some(el) && (doc.focus_visible || is_always_focus_visible(doc, el)),
        FocusWithin => doc.focused_node.is_some_and(|f| is_ancestor_within_toplayer(doc, el, f)),
        Fullscreen => doc.fullscreen_node == Some(el),
        ActiveViewTransition => doc.active_view_transitions.contains_key(&el)
            || doc.parent(el).is_some_and(|p| matches!(doc.node(p).data, NodeData::Document) && doc.active_view_transitions.contains_key(&p)),
        ActiveViewTransitionType(types) => doc.active_view_transitions.get(&el)
            .or_else(|| doc.parent(el).filter(|&p| matches!(doc.node(p).data, NodeData::Document)).and_then(|p| doc.active_view_transitions.get(&p)))
            .is_some_and(|active| types.iter().any(|t| active.contains(t))),
        Target => TARGET_ELEMENT.get() == Some(el),
        TargetWithin => TARGET_ELEMENT.get().is_some_and(|t| doc.is_ancestor_or_self(el, t)),
        TargetCurrent | TargetBefore | TargetAfter => false,
        Scope | NestingScope => match SCOPE_ELEMENT.get() {
            Some(scope) => el == scope,
            None => doc.parent(el).is_some_and(|p| matches!(doc.node(p).data, NodeData::Document)),
        },
        ScopeRoot(root) => root.iter().any(|s| matches(s, doc, el)),
        ScopeLimit(root, limit) => {
            let mut at = Some(el);
            while let Some(n) = at {
                if root.iter().any(|s| matches(s, doc, n)) {
                    return true;
                }
                if limit.iter().any(|s| matches(s, doc, n)) {
                    return false;
                }
                at = parent_element(doc, n);
            }
            false
        }
        HasSlotted(sels) => match_has_slotted(sels.as_deref(), doc, el),
        Never => false,
    }
}

/// Find the enclosing shadow root of `node`, if it lives inside a shadow tree.
fn enclosing_shadow_root(doc: &Document, node: NodeId) -> Option<NodeId> {
    let mut cur = doc.parent(node);
    while let Some(p) = cur {
        if doc.is_shadow_root(p) {
            return Some(p);
        }
        cur = doc.parent(p);
    }
    None
}

/// Find the slottables directly assigned to HTML `<slot>` `slot_el` in `sr`
/// (DOM §4.2.2.3 "find slottables"). Returns empty for manual-assignment shadow
/// roots or when `slot_el` is not the first slot with its name in `sr`.
fn find_slot_assigned_nodes(doc: &Document, sr: NodeId, slot_el: NodeId) -> Vec<NodeId> {
    if doc.shadow_root_init(sr).is_some_and(|i| i.slot_assignment == SlotAssignmentMode::Manual) {
        return Vec::new();
    }
    let Some(slot_data) = doc.element(slot_el).filter(|e| e.is_html("slot")) else {
        return Vec::new();
    };
    let slot_name = slot_data.attr("name").unwrap_or("");
    // Only the first `<slot>` in tree order with `slot_name` receives named slottables.
    for d in doc.descendants(sr).skip(1) {
        if let Some(e) = doc.element(d).filter(|e| e.is_html("slot")) {
            if e.attr("name").unwrap_or("") == slot_name {
                if d != slot_el {
                    return Vec::new();
                }
                break;
            }
        }
    }
    let Some(host) = doc.parent(sr) else { return Vec::new() };
    let mut out = Vec::new();
    for &c in doc.children(host) {
        match &doc.node(c).data {
            NodeData::Element(e) => {
                if e.attr("slot").unwrap_or("") == slot_name {
                    out.push(c);
                }
            }
            NodeData::Text(_) => {
                if slot_name.is_empty() {
                    out.push(c);
                }
            }
            _ => {}
        }
    }
    out
}

/// Flatten slottable nodes recursively across nested `<slot>` elements
/// (DOM §4.2.2.3 "find flattened slottables", using fallback children for
/// nested slots that have no assigned nodes).
fn flatten_slottables(doc: &Document, nodes: &[NodeId], out: &mut Vec<NodeId>, depth: u8) {
    if depth >= 32 {
        return;
    }
    for &n in nodes {
        if doc.element(n).is_some_and(|e| e.is_html("slot")) {
            if let Some(n_sr) = enclosing_shadow_root(doc, n) {
                let mut inner = find_slot_assigned_nodes(doc, n_sr, n);
                if inner.is_empty() {
                    for &c in doc.children(n) {
                        if matches!(doc.node(c).data, NodeData::Element(_) | NodeData::Text(_)) {
                            inner.push(c);
                        }
                    }
                }
                flatten_slottables(doc, &inner, out, depth + 1);
                continue;
            }
        }
        out.push(n);
    }
}

/// Match `:has-slotted` / `:has-slotted(<selector>)` (CSS Scoping 1).
fn match_has_slotted(sels: Option<&[Selector]>, doc: &Document, el: NodeId) -> bool {
    if !doc.element(el).is_some_and(|e| e.is_html("slot")) {
        return false;
    }
    let Some(sr) = enclosing_shadow_root(doc, el) else {
        return false;
    };
    let assigned = find_slot_assigned_nodes(doc, sr, el);
    if assigned.is_empty() {
        return false;
    }
    let mut flattened = Vec::new();
    flatten_slottables(doc, &assigned, &mut flattened, 0);
    match sels {
        None => !flattened.is_empty(),
        Some(list) => flattened.iter().any(|&n| doc.element(n).is_some() && list.iter().any(|s| matches(s, doc, n))),
    }
}

fn match_host_context(list: &[Selector], doc: &Document, el: NodeId) -> bool {
    if doc.shadow_root(el).is_none() {
        return false;
    }
    let mut cur = Some(el);
    while let Some(n) = cur {
        if list.iter().any(|s| matches(s, doc, n)) {
            return true;
        }
        cur = flat_tree_parent(doc, n).filter(|&p| doc.element(p).is_some());
    }
    false
}

fn match_has(list: &[(Combinator, Selector)], doc: &Document, el: NodeId, shadow_host_mode: bool) -> bool {
    let key = (list.as_ptr() as usize, list.len(), el, shadow_host_mode);
    let cached = HAS_CACHE.with(|c| {
        let borrow = c.borrow();
        let cache = borrow.as_ref().filter(|cache| std::ptr::eq(cache.doc, doc) && cache.nodes == doc.nodes.len())?;
        cache.entries.get(&key).copied()
    });
    if let Some(hit) = cached {
        return hit;
    }
    let scope_node = if shadow_host_mode {
        let Some(sr) = doc.shadow_root(el) else { return false };
        sr
    } else {
        el
    };
    let result = list.iter().any(|(combinator, s)| {
        let last = s.compounds.len() - 1;
        let test = |cand: NodeId| match_from_anchored(s, last, doc, cand, false, Some((*combinator, scope_node))) == Match::Yes;
        match combinator {
            Combinator::Descendant => doc.descendants(scope_node).take(2000).any(|d| doc.element(d).is_some() && test(d)),
            Combinator::Child => {
                if s.compounds.len() == 1 {
                    doc.children(scope_node).iter().any(|&c| doc.element(c).is_some() && test(c))
                } else {
                    doc.descendants(scope_node).take(2000).any(|d| doc.element(d).is_some() && test(d))
                }
            }
            Combinator::NextSibling | Combinator::SubsequentSibling => {
                if shadow_host_mode {
                    return false;
                }
                let has_subtree = s.combinators.iter().any(|c| matches!(c, Combinator::Child | Combinator::Descendant));
                let mut after = following_element_siblings(doc, el);
                if *combinator == Combinator::NextSibling && s.compounds.len() == 1 {
                    after.next().is_some_and(test)
                } else {
                    after.any(|sib| {
                        test(sib) || (has_subtree && doc.descendants(sib).take(2000).any(|d| doc.element(d).is_some() && test(d)))
                    })
                }
            }
        }
    });
    HAS_CACHE.with(|c| {
        if let Some(cache) = c.borrow_mut().as_mut().filter(|cache| std::ptr::eq(cache.doc, doc) && cache.nodes == doc.nodes.len()) {
            cache.entries.insert(key, result);
        }
    });
    result
}

/// Find the `<slot>` in `shadow_root` assigned to light-DOM child `node`, if any.
fn assigned_slot(doc: &Document, shadow_root: NodeId, node: NodeId) -> Option<NodeId> {
    if doc.shadow_root_init(shadow_root).is_some_and(|i| i.slot_assignment == SlotAssignmentMode::Manual) {
        return None;
    }
    let want_name = doc.element(node).and_then(|e| e.attr("slot")).unwrap_or("");
    for d in doc.descendants(shadow_root).skip(1) {
        if let Some(se) = doc.element(d) {
            if se.is_html("slot") {
                let sname = se.attr("name").unwrap_or("");
                if sname == want_name {
                    return Some(d);
                }
            }
        }
    }
    None
}

/// Flat-tree parent of `n`: respects shadow roots and `<slot>` assignment.
fn flat_tree_parent(doc: &Document, n: NodeId) -> Option<NodeId> {
    let p = doc.parent(n)?;
    if doc.is_shadow_root(p) {
        return doc.parent(p);
    }
    if let Some(sr) = doc.shadow_root(p) {
        if let Some(slot) = assigned_slot(doc, sr, n) {
            return Some(slot);
        }
        return None;
    }
    Some(p)
}

/// Whether `anc` is `target` or a flat-tree ancestor of `target` without
/// crossing out of a top-layer element (modal dialog, open popover, fullscreen;
/// CSS Position 4 §4.1).
fn is_ancestor_within_toplayer(doc: &Document, anc: NodeId, target: NodeId) -> bool {
    let mut cur = Some(target);
    while let Some(n) = cur {
        if n == anc {
            return true;
        }
        if doc.modal_dialogs.contains(&n) || doc.open_popovers.contains(&n) || doc.fullscreen_node == Some(n) {
            return false;
        }
        cur = flat_tree_parent(doc, n);
    }
    false
}

/// Heading level for `:heading` / `:heading(...)` (Selectors 5 §14.1, HTML `headingoffset`).
fn heading_level(doc: &Document, el: NodeId) -> Option<i32> {
    let e = doc.element(el)?;
    if e.namespace != Namespace::Html {
        return None;
    }
    let base = match e.name.as_str() {
        "h1" => 1,
        "h2" => 2,
        "h3" => 3,
        "h4" => 4,
        "h5" => 5,
        "h6" => 6,
        _ => return None,
    };
    let mut offset = 0i32;
    let mut cur = Some(el);
    while let Some(anc) = cur {
        if let Some(ae) = doc.element(anc) {
            if let Some(v) = ae.attr("headingoffset") {
                if let Ok(n) = v.trim().parse::<i32>() {
                    if n > 0 {
                        offset = offset.saturating_add(n.min(8));
                    }
                }
            }
            if ae.attr("headingreset").is_some() {
                break;
            }
        }
        cur = parent_element(doc, anc);
    }
    Some((base + offset).min(9))
}

/// Whether the 1-based `idx` is `a*n + b` for some n >= 0.
fn nth_matches(a: i32, b: i32, idx: i32) -> bool {
    if a == 0 {
        idx == b
    } else {
        let k = i64::from(idx) - i64::from(b);
        let a64 = i64::from(a);
        k % a64 == 0 && k / a64 >= 0
    }
}

/// HTML attributes whose values selectors compare ASCII case-insensitively
/// (HTML, "Case-sensitivity of selectors").
/// An attribute selector's operator applied to the attribute's value.
fn attr_value_matches(op: AttrOp, value: &str, want: &str) -> bool {
    match op {
        AttrOp::Equals => value == want,
        AttrOp::Includes => value.split_ascii_whitespace().any(|v| v == want),
        AttrOp::DashMatch => value == want || value.strip_prefix(want).is_some_and(|rest| rest.starts_with('-')),
        AttrOp::Prefix => !want.is_empty() && value.starts_with(want),
        AttrOp::Suffix => !want.is_empty() && value.ends_with(want),
        AttrOp::Substring => !want.is_empty() && value.contains(want),
    }
}

fn attr_value_matches_ascii_ci(op: AttrOp, value: &str, want: &str) -> bool {
    let vb = value.as_bytes();
    let wb = want.as_bytes();
    match op {
        AttrOp::Equals => vb.eq_ignore_ascii_case(wb),
        AttrOp::Includes => value.split_ascii_whitespace().any(|v| v.as_bytes().eq_ignore_ascii_case(wb)),
        AttrOp::DashMatch => {
            vb.eq_ignore_ascii_case(wb)
                || (vb.len() > wb.len()
                    && vb[wb.len()] == b'-'
                    && vb[..wb.len()].eq_ignore_ascii_case(wb))
        }
        AttrOp::Prefix => !wb.is_empty() && vb.len() >= wb.len() && vb[..wb.len()].eq_ignore_ascii_case(wb),
        AttrOp::Suffix => !wb.is_empty() && vb.len() >= wb.len() && vb[vb.len() - wb.len()..].eq_ignore_ascii_case(wb),
        AttrOp::Substring => {
            !wb.is_empty() && vb.windows(wb.len()).any(|w| w.eq_ignore_ascii_case(wb))
        }
    }
}

fn html_case_insensitive(name: &str) -> bool {
    matches!(
        name,
        "accept" | "accept-charset" | "align" | "alink" | "axis" | "bgcolor" | "charset" | "checked" | "clear" | "codetype" | "color"
            | "compact" | "declare" | "defer" | "dir" | "direction" | "disabled" | "enctype" | "face" | "frame" | "hreflang"
            | "http-equiv" | "lang" | "language" | "link" | "media" | "method" | "multiple" | "nohref" | "noresize" | "noshade"
            | "nowrap" | "readonly" | "rel" | "rev" | "rules" | "scope" | "scrolling" | "selected" | "shape" | "target" | "text"
            | "type" | "valign" | "valuetype" | "vlink"
    )
}

/// RFC 4647 §3.3.2 Extended Filtering for `:lang(...)` (Selectors 4 §8.2).
fn lang_extended_filter(range: &str, tag: &str) -> bool {
    if range.is_empty() || tag.is_empty() {
        return false;
    }
    let mut r_iter = range.split('-');
    let mut t_iter = tag.split('-');
    let Some(r0) = r_iter.next() else { return false };
    let Some(t0) = t_iter.next() else { return false };
    if r0 != "*" && r0 != t0 {
        return false;
    }
    let mut cur_t = t_iter.next();
    for r in r_iter {
        if r == "*" {
            continue;
        }
        loop {
            let Some(t) = cur_t else { return false };
            if t == r {
                cur_t = t_iter.next();
                break;
            }
            if t.len() == 1 {
                return false;
            }
            cur_t = t_iter.next();
        }
    }
    true
}

fn is_always_focus_visible(doc: &Document, el: NodeId) -> bool {
    let Some(e) = doc.element(el) else { return false };
    if e.namespace != Namespace::Html {
        return false;
    }
    if e.name == "textarea" || is_content_editable(doc, el) {
        return true;
    }
    e.name == "input" && is_text_input(e.attr("type"))
}

/// The language of an element: the nearest `xml:lang` (in XML namespace) or `lang` attribute.
fn language(doc: &Document, el: NodeId) -> String {
    let xml = doc.xml || XML_MODE.get();
    let mut at = Some(el);
    while let Some(n) = at {
        if let Some(e) = doc.element(n) {
            let xml_lang = e
                .attrs
                .iter()
                .find(|a| {
                    a.ns.as_deref() == Some(XML_NS) && slop_html::dom::attr_local_name(a) == "lang"
                        || (xml && a.name == "xml:lang")
                })
                .map(|a| a.value.as_str());
            if let Some(l) = xml_lang.or_else(|| e.attr("lang")) {
                return l.trim().to_string();
            }
        }
        at = flat_tree_parent(doc, n);
    }
    String::new()
}

/// First strong bidirectional character direction in `text` (UAX #9 P2/P3):
/// `Some(true)` for RTL (`R`/`AL`), `Some(false)` for LTR (`L`), `None` if neutral.
fn strong_dir_str(text: &str) -> Option<bool> {
    for ch in text.chars() {
        let cp = ch as u32;
        if (0x0590..=0x08FF).contains(&cp)
            || (0xFB1D..=0xFDFF).contains(&cp)
            || (0xFE70..=0xFEFF).contains(&cp)
            || (0x10800..=0x10FFF).contains(&cp)
            || (0x1E800..=0x1EFFF).contains(&cp)
        {
            return Some(true);
        }
        if ch.is_alphabetic() {
            return Some(false);
        }
    }
    None
}

/// Resolve `dir="auto"` directionality for `el` (HTML §3.2.6.4).
fn auto_direction_rtl(doc: &Document, el: NodeId) -> bool {
    if let Some(e) = doc.element(el) {
        if e.is_html("input") {
            let ty = e.attr("type").map(str::to_ascii_lowercase);
            let is_val_auto = matches!(
                ty.as_deref(),
                None | Some("text" | "search" | "tel" | "url" | "email" | "password" | "submit" | "reset" | "button" | "hidden")
            );
            if is_val_auto {
                let val = doc.input_value(el).or_else(|| e.attr("value")).unwrap_or("");
                return strong_dir_str(val).unwrap_or(false);
            }
            return false;
        }
        if e.is_html("textarea") {
            return strong_dir_str(&doc.text_content(el)).unwrap_or(false);
        }
    }
    let mut stack: Vec<NodeId> = doc.children(el).iter().rev().copied().collect();
    while let Some(n) = stack.pop() {
        match &doc.node(n).data {
            NodeData::Text(t) => {
                if let Some(rtl) = strong_dir_str(t) {
                    return rtl;
                }
            }
            NodeData::Element(ce) => {
                if ce.is_html("bdi") || ce.is_html("script") || ce.is_html("style") || ce.is_html("textarea") {
                    continue;
                }
                if let Some(d) = ce.attr("dir") {
                    if matches!(d.trim().to_ascii_lowercase().as_str(), "ltr" | "rtl" | "auto") {
                        continue;
                    }
                }
                for &ch in doc.children(n).iter().rev() {
                    stack.push(ch);
                }
            }
            _ => {}
        }
    }
    false
}

/// Whether the directionality of an element is right-to-left (HTML §3.2.6.4).
fn direction_rtl(doc: &Document, el: NodeId) -> bool {
    let mut at = Some(el);
    while let Some(n) = at {
        if let Some(e) = doc.element(n) {
            if let Some(d) = e.attr("dir") {
                match d.trim().to_ascii_lowercase().as_str() {
                    "rtl" => return true,
                    "ltr" => return false,
                    "auto" => return auto_direction_rtl(doc, n),
                    _ => {}
                }
            }
            // `<bdi>` without a valid `dir` attribute defaults to `dir="auto"`.
            if e.is_html("bdi") {
                return auto_direction_rtl(doc, n);
            }
            // `<input type="tel">` without a valid `dir` attribute defaults to LTR.
            if e.is_html("input") && e.attr("type").is_some_and(|t| t.eq_ignore_ascii_case("tel")) {
                return false;
            }
        }
        at = parent_element(doc, n);
    }
    false
}

/// Input types whose value is text a user types (and that can show a placeholder).
/// Unknown types are text inputs.
fn is_text_input(ty: Option<&str>) -> bool {
    !matches!(
        ty.map(str::to_ascii_lowercase).as_deref(),
        Some("hidden" | "checkbox" | "radio" | "file" | "submit" | "image" | "reset" | "button" | "range" | "color")
    )
}

fn is_content_editable(doc: &Document, el: NodeId) -> bool {
    let mut at = Some(el);
    while let Some(n) = at {
        if let Some(v) = doc.element(n).and_then(|e| e.attr("contenteditable")) {
            return !v.eq_ignore_ascii_case("false");
        }
        at = parent_element(doc, n);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sel(s: &str) -> Selector {
        parse_selector(s).unwrap().remove(0)
    }

    fn find(doc: &Document, id: &str) -> NodeId {
        doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some(id))).unwrap()
    }

    #[test]
    fn specificity() {
        assert_eq!(sel("*").specificity, (0, 0, 0));
        assert_eq!(sel("li").specificity, (0, 0, 1));
        assert_eq!(sel("ul li.red").specificity, (0, 1, 2));
        assert_eq!(sel("#x a:hover").specificity, (1, 1, 1));
        assert_eq!(sel("a::before").specificity, (0, 0, 2));
        assert_eq!(sel(":not(#a, .b) p").specificity, (1, 0, 1));
        assert_eq!(sel(":where(#a) p").specificity, (0, 0, 1));
        assert_eq!(sel("a:has(> img.x)").specificity, (0, 1, 2));
        assert!(parse_selector("a:has(:has(b))").is_err());
        // Forgiving lists keep the valid part.
        assert_eq!(sel(":is(:unknown-thing, p)").specificity, (0, 0, 1));
        assert!(parse_selector("a..b").is_err());
    }

    #[test]
    fn has_and_defined() {
        let mut doc = slop_html::parse("<div id=a><p><img></p></div><div id=b><p>x</p></div><h2 id=h></h2><p id=n></p><my-thing id=c></my-thing><svg><font-face id=f></font-face></svg>");
        let m = |doc: &Document, s: &str, id: &str| matches(&sel(s), doc, find(doc, id));
        assert!(m(&doc, "div:has(img)", "a"));
        assert!(!m(&doc, "div:has(img)", "b"));
        assert!(!m(&doc, "div:has(> img)", "a"));
        assert!(m(&doc, "div:has(> p)", "a"));
        // The first descendant counts too.
        assert!(m(&doc, "div:has(p)", "a"));
        assert!(m(&doc, "div:has(p)", "b"));
        assert!(m(&doc, "h2:has(+ p)", "h"));
        assert!(m(&doc, "div:defined", "a"));
        // Foreign elements are never custom elements.
        assert!(m(&doc, ":defined", "f"));
        // A custom element is undefined until its name is defined.
        assert!(m(&doc, ":not(:defined)", "c"));
        doc.define_custom_element("my-thing");
        assert!(m(&doc, "my-thing:defined", "c"));
    }

    #[test]
    fn matching() {
        let doc = slop_html::parse(
            "<div id=d class='box main'><ul id=u><li id=l1>a<li id=l2 class=x>b<li id=l3 lang=en-GB>c</ul>\
             <p id=p1><a id=a1 href=x>link</a></p><p id=p2></p></div>",
        );
        let check = |s: &str, id: &str| matches(&sel(s), &doc, find(&doc, id));
        assert!(check("div li", "l1"));
        assert!(check("div > ul > li", "l2"));
        assert!(!check("div > li", "l1"));
        assert!(check(".box.main #u", "u"));
        assert!(!check(".box.other", "d"));
        assert!(check("li:first-child", "l1"));
        assert!(check("li:last-child", "l3"));
        assert!(check("li:nth-child(2n+1)", "l3"));
        assert!(!check("li:nth-child(odd)", "l2"));
        assert!(check("li:nth-child(-n+2)", "l2"));
        assert!(check("li.x + li", "l3"));
        assert!(check("#l1 ~ li", "l3"));
        assert!(check("[lang|=en]", "l3"));
        assert!(check("a[href^=x]:link", "a1"));
        assert!(check("p:empty", "p2"));
        assert!(check("li:not(.x)", "l1"));
        assert!(!check("li:not(.x)", "l2"));
        assert!(check(":is(ul, ol) > li", "l1"));
        assert!(!check("a:hover", "a1"));
        assert!(check(":root", "d") == false);
    }

    #[test]
    fn nth_child_of_selector() {
        let doc = slop_html::parse("<ul><li id=a class=x><li id=b><li id=c class=x><li id=d class=x><li id=e></ul>");
        let m = |s: &str, id: &str| matches(&sel(s), &doc, find(&doc, id));
        assert!(m(":nth-child(2 of .x)", "c"));
        assert!(!m(":nth-child(2 of .x)", "b"));
        assert!(m(":nth-child(odd of .x)", "d"));
        assert!(m(":nth-last-child(1 of .x)", "d"));
        assert!(!m(":nth-child(1 of .x)", "b"));
        assert!(m("li:nth-child(even of :not(.x))", "e"));
        assert_eq!(sel(":nth-child(2n of #a, .x)").specificity, (1, 1, 0));
        assert!(parse_selector(":nth-of-type(2 of .x)").is_err());
    }

    #[test]
    fn attribute_operators() {
        for (op, value, want, ok) in [
            (AttrOp::Equals, "a b", "a b", true),
            (AttrOp::Equals, "ab", "a", false),
            (AttrOp::Includes, " x  y ", "y", true),
            (AttrOp::Includes, "xy", "y", false),
            (AttrOp::DashMatch, "en", "en", true),
            (AttrOp::DashMatch, "en-GB", "en", true),
            (AttrOp::DashMatch, "english", "en", false),
            (AttrOp::DashMatch, "e", "en", false),
            (AttrOp::Prefix, "/p1/x", "/p1", true),
            (AttrOp::Prefix, "/p1", "", false),
            (AttrOp::Suffix, "file.pdf", ".pdf", true),
            (AttrOp::Suffix, "pdf", "", false),
            (AttrOp::Substring, "abcdef", "cd", true),
            (AttrOp::Substring, "abcdef", "dc", false),
        ] {
            assert_eq!(attr_value_matches(op, value, want), ok, "{op:?} {value:?} {want:?}");
        }
        let doc = slop_html::parse("<a id=a href='/P1/x' lang=EN-gb>");
        let m = |s: &str| matches(&sel(s), &doc, find(&doc, "a"));
        assert!(m("[href^='/P1']") && !m("[href^='/p1']") && m("[href^='/p1' i]"));
        assert!(m("[lang|=en]"), "lang is compared case-insensitively in HTML");
    }

    #[test]
    fn sibling_positions_cached_and_uncached_agree() {
        let doc = slop_html::parse("<div id=p>text<p id=a></p> <span id=b></span><!--c--><p id=c></p>x<span id=d></span><p id=e></p></div>");
        let ids = ["a", "b", "c", "d", "e"];
        let selectors = [
            ":first-child", ":last-child", ":only-child", ":first-of-type", ":last-of-type", ":only-of-type",
            ":nth-child(2n+1)", ":nth-last-child(2)", "p:nth-of-type(2)", "span:nth-last-of-type(1)",
            "p + span", "p ~ p", "span + p", "#a ~ span", "#b + *", "p:has(+ span)", "p:has(~ #e)",
        ];
        let uncached: Vec<Vec<bool>> = selectors.iter().map(|s| ids.iter().map(|id| matches(&sel(s), &doc, find(&doc, id))).collect()).collect();
        let cached: Vec<Vec<bool>> = with_sibling_cache(&doc, || selectors.iter().map(|s| ids.iter().map(|id| matches(&sel(s), &doc, find(&doc, id))).collect()).collect());
        assert_eq!(uncached, cached);
        let m = |s: &str| ids.iter().map(|id| matches(&sel(s), &doc, find(&doc, id))).collect::<Vec<_>>();
        assert_eq!(m(":nth-child(2n+1)"), [true, false, true, false, true]);
        assert_eq!(m(":last-of-type"), [false, false, false, true, true]);
        assert_eq!(m("p + span"), [false, true, false, true, false]);
        assert_eq!(m("p ~ p"), [false, false, true, false, true]);
        assert_eq!(m("p:has(+ span)"), [true, false, true, false, false]);
        // A cache for one document is not used for another.
        let other = slop_html::parse("<p id=a></p><p id=b></p>");
        assert!(with_sibling_cache(&doc, || matches(&sel("p:last-child"), &other, find(&other, "b"))));
    }

    #[test]
    fn attribute_case_sensitivity() {
        let doc = slop_html::parse("<input id=i type=CheckBox data-x=Foo><a id=a hreflang=EN-us href=x>");
        let m = |s: &str, id: &str| matches(&sel(s), &doc, find(&doc, id));
        // `type` is compared case-insensitively in HTML documents...
        assert!(m("[type=checkbox]", "i"));
        // ... unless the `s` flag says otherwise.
        assert!(!m("[type=checkbox s]", "i"));
        assert!(!m("[data-x=foo]", "i"));
        assert!(m("[data-x=foo i]", "i"));
        assert!(m("[data-x='Foo' s]", "i"));
        assert!(m("[hreflang|=en]", "a"));
        assert!(parse_selector("[data-x=foo q]").is_err());
        assert!(parse_selector("[data-x=foo i i]").is_err());
    }

    #[test]
    fn validity_states() {
        let doc = slop_html::parse(
            "<form id=f><input id=req required><input id=ok required value=x><input id=n type=number min=1 max=3 value=5>\
             <fieldset id=fs disabled><input id=d></fieldset><select id=s><optgroup disabled><option id=o1>a</optgroup><option id=o2>b</select></form>\
             <form id=g><input id=e type=email value='a@b'></form>",
        );
        let m = |s: &str, id: &str| matches(&sel(s), &doc, find(&doc, id));
        assert!(m(":invalid", "req"));
        assert!(m("input:valid", "ok"));
        assert!(m(":out-of-range", "n") && !m(":in-range", "n"));
        assert!(m("form:invalid", "f"));
        assert!(m("form:valid", "g"));
        assert!(m(":disabled", "d") && !m(":valid", "d") && !m(":invalid", "d"));
        assert!(m(":disabled", "o1"));
        assert!(m(":checked", "o2"), "the first enabled option is selected");
    }

    #[test]
    fn lang_dir_and_form_states() {
        let doc = slop_html::parse(
            "<div lang=de-CH id=de><p id=p1></p><span lang=en id=en></span></div><div dir=rtl><b id=r></b><i dir=ltr id=l></i></div>\
             <input id=t placeholder=Name><input id=tv placeholder=Name value=x><input id=req required><input id=ro readonly>\
             <input id=cb type=checkbox checked><textarea id=ta placeholder=x></textarea><progress id=pr></progress>\
             <div contenteditable id=ce><span id=ces></span></div><select id=s><option id=o1>a<option id=o2 selected>b</select>",
        );
        let m = |s: &str, id: &str| matches(&sel(s), &doc, find(&doc, id));
        assert!(m(":lang(de)", "p1"));
        assert!(m(":lang(\"de-CH\")", "de"));
        assert!(m(":lang(fr, en)", "en"));
        assert!(!m(":lang(de)", "en"));
        assert!(m(":lang(\"*-CH\")", "p1"));
        assert!(m(":dir(rtl)", "r"));
        assert!(m(":dir(ltr)", "l"));
        assert!(m(":dir(ltr)", "p1"));
        assert!(m(":placeholder-shown", "t"));
        assert!(!m(":placeholder-shown", "tv"));
        assert!(m("textarea:placeholder-shown", "ta"));
        assert!(m(":required", "req"));
        assert!(m(":optional", "t"));
        assert!(!m(":optional", "pr"));
        assert!(m(":read-write", "t"));
        assert!(m(":read-only", "ro"));
        assert!(m(":read-only", "p1"));
        assert!(m(":read-write", "ces"));
        assert!(m(":default", "cb"));
        assert!(m(":default", "o2"));
        assert!(!m(":default", "o1"));
        assert!(m(":indeterminate", "pr"));
        let doc = slop_html::parse("<details id=d open><summary id=s>x</summary></details><details id=c></details>");
        let m = |s: &str, id: &str| matches(&sel(s), &doc, find(&doc, id));
        assert!(m("details:open", "d") && !m(":open", "c"));
        assert!(m("*|details:open > *|summary", "s"));
        assert!(m("*|*:open", "d"));
        assert!(parse_selector("svg|rect").is_err());
        assert!(parse_selector("a|").is_err());
    }

    #[test]
    fn combinator_backtracking() {
        let doc = slop_html::parse(
            "<div class=a><section><div class=b><p id=x></p></div></section><span class=c></span><i id=y></i></div>\
             <ul><li class=s></li><li></li><li id=z></li></ul>",
        );
        let m = |s: &str, id: &str| matches(&sel(s), &doc, find(&doc, id));
        assert!(m(".a .b p", "x"));
        assert!(m(".a > section > .b > p", "x"));
        assert!(m(".a section p", "x"));
        assert!(!m(".a > .b p", "x"));
        assert!(!m(".b .a p", "x"));
        assert!(m(".a > .c + i", "y"));
        assert!(m("div > section ~ i", "y"));
        assert!(!m("section + i", "y"));
        assert!(m(".s ~ li", "z"));
        assert!(!m(".s + li", "z"));
        assert!(m("ul > .s ~ #z", "z"));
        assert!(!m("ol > .s ~ #z", "z"));
        // Backtracking: the first `div` ancestor (.b) fails `div > section`, a later one works.
        assert!(m("div > section div p", "x"));
        assert!(m("div section > div > p", "x"));
        assert!(matches_pseudo(&sel(".a p::before"), &doc, find(&doc, "x"), "before"));
        assert!(!matches_pseudo(&sel(".a p::before"), &doc, find(&doc, "x"), "after"));
        assert!(!m(".a p::before", "x"));
        // of-type compares the namespace too.
        let doc = slop_html::parse("<div><a id=h1></a><svg><a></a></svg><a id=h2></a></div>");
        let m = |s: &str, id: &str| matches(&sel(s), &doc, find(&doc, id));
        assert!(m("a:last-of-type", "h2") && m("a:nth-of-type(2)", "h2"));
    }

    #[test]
    fn ancestor_filter() {
        let doc = slop_html::parse("<div id=top class='a b'><section><p id=x class=leaf></p></section></div><p id=y></p>");
        let (x, y) = (find(&doc, "x"), find(&doc, "y"));
        let fx = AncestorFilter::for_element(&doc, x);
        let fy = AncestorFilter::for_element(&doc, y);
        assert_eq!(fx.depth(), 4); // html, body, div, section
        for (s, may_x) in [("#top p", true), (".a.b section > p", true), ("DIV p", true), (".c p", false), ("article p", false), ("#x", true), (".leaf", true), (".b + p", true)] {
            assert_eq!(fx.may_match(&sel(s)), may_x, "{s}");
            assert_eq!(matches_with_filter(&sel(s), &doc, x, &fx), may_x && matches(&sel(s), &doc, x), "{s}");
        }
        assert!(!fy.may_match(&sel("div p")) && fy.may_match(&sel("body > p")));
        // Push and pop restore the filter.
        let mut f = AncestorFilter::new();
        f.push(&doc, find(&doc, "top"));
        assert!(f.may_match(&sel(".a p")));
        f.pop();
        assert!(!f.may_match(&sel(".a p")) && f.depth() == 0);
    }

    #[test]
    fn deep_descendant_matching_is_fast() {
        // A failing `div div ... div span` against 400 nested divs would take
        // exponential time with naive backtracking.
        let html = format!("{}<b id=t></b>{}", "<div>".repeat(400), "</div>".repeat(400));
        let doc = slop_html::parse(&html);
        let t = find(&doc, "t");
        let s = sel(&format!("{} span b", "div ".repeat(12)));
        let start = std::time::Instant::now();
        assert!(!matches(&s, &doc, t));
        assert!(matches(&sel(&format!("{} b", "div ".repeat(12))), &doc, t));
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
    }

    /// The selectors of each style rule in `css`, in order.
    fn sheet_selectors(css: &str) -> Vec<Vec<Selector>> {
        crate::parser::parse_stylesheet(css)
            .rules
            .into_iter()
            .filter_map(|r| match r {
                crate::parser::Rule::Style(s) => Some(s.selectors),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn namespaces() {
        let doc = slop_html::parse(
            "<a id=a href=x>a</a><svg id=s><a id=sa xlink:href=y></a><rect id=r viewBox='0 0 1 1'/></svg><math id=m></math>",
        );
        let ids = |sels: &[Selector]| -> Vec<String> {
            doc.descendants(Document::ROOT)
                .filter(|&n| sels.iter().any(|s| matches(s, &doc, n)))
                .filter_map(|n| doc.element(n).unwrap().attr("id").map(str::to_string))
                .collect()
        };
        let rules = sheet_selectors(
            "@namespace svg url(http://www.w3.org/2000/svg);\n\
             @namespace m 'http://www.w3.org/1998/Math/MathML';\n\
             @namespace xl url('http://www.w3.org/1999/xlink');\n\
             @namespace other 'urn:other';\n\
             svg|a {} *|a {} |a {} svg|* {} m|* {} other|* {} [xl|href] {} [*|href] {} [href] {} [|href] {} svg|rect[viewBox] {}\n\
             q|a {} :is(svg|a) {}",
        );
        // `q|a` (undeclared prefix) is dropped.
        assert_eq!(rules.len(), 12);
        assert_eq!(ids(&rules[0]), ["sa"]);
        assert_eq!(ids(&rules[1]), ["a", "sa"]);
        assert!(ids(&rules[2]).is_empty());
        assert_eq!(ids(&rules[3]), ["s", "sa", "r"]);
        assert_eq!(ids(&rules[4]), ["m"]);
        assert!(ids(&rules[5]).is_empty());
        assert_eq!(ids(&rules[6]), ["sa"]);
        assert_eq!(ids(&rules[7]), ["a", "sa"]);
        assert_eq!(ids(&rules[8]), ["a"]);
        assert_eq!(ids(&rules[9]), ["a"]);
        assert_eq!(ids(&rules[10]), ["r"]);
        assert_eq!(ids(&rules[11]), ["sa"]);
        // `[lang|=en]` is still a dash match.
        assert!(parse_selector("[lang|=en]").is_ok_and(|s| s[0].subject().attrs[0].op.as_ref().unwrap().0 == AttrOp::DashMatch));

        // A default namespace applies to type selectors, and to compounds
        // without one outside pseudo-class arguments.
        let rules = sheet_selectors(
            "@namespace url(http://www.w3.org/1999/xhtml);\n\
             a {} .x {} :not(a) {} *|a {}",
        );
        let doc = slop_html::parse("<p id=p class=x></p><svg><a id=sa class=x></a></svg><a id=a></a>");
        let ids = |sels: &[Selector]| -> Vec<String> {
            doc.descendants(Document::ROOT)
                .filter(|&n| sels.iter().any(|s| matches(s, &doc, n)))
                .filter_map(|n| doc.element(n).unwrap().attr("id").map(str::to_string))
                .collect()
        };
        assert_eq!(ids(&rules[0]), ["a"]);
        assert_eq!(ids(&rules[1]), ["p"]);
        assert_eq!(ids(&rules[2]), ["p"]); // html elements other than <a>; the svg <a> is excluded by the default ns
        assert_eq!(ids(&rules[3]), ["sa", "a"]);

        // @namespace after a style rule is ignored.
        assert!(sheet_selectors("p {} @namespace s url(http://www.w3.org/2000/svg); s|a {}").len() == 1);
    }

    #[test]
    fn selectors_4_parsing_edge_cases() {
        // u+a is parsed as type `u` + next-sibling combinator + type `a`.
        let sel = parse_selector("u+a").unwrap();
        assert_eq!(sel[0].compounds.len(), 2);
        assert_eq!(sel[0].combinators, vec![Combinator::NextSibling]);
        // `:host(:not(.a))` is valid, `:host(:not(.a .b))` is invalid.
        assert!(parse_selector(":host(:not(.a))").is_ok());
        assert!(parse_selector(":host(:not(.a .b))").is_err());
        // `:state(...)` is valid after `::part(...)` but not after `::after`/`::before`/`::first-letter`.
        assert!(parse_selector("::part(inner):state(bar)").is_ok());
        assert!(parse_selector("my-input::after:state(foo)").is_err());
        assert!(parse_selector("::part(inner):state(bar)::before:state(foo)").is_err());
        assert!(parse_selector("my-input::first-letter:state(foo)").is_err());
        // Unmatched closing token inside `:is()` is invalid even with forgiving parsing.
        assert!(parse_selector(":is([foo)").is_err());
        // Class prefix selectors `.foo-*`.
        assert!(parse_selector(".foo-*").is_ok());
        assert!(parse_selector(".foo--*").is_ok());
        assert!(parse_selector(":has(.foo-*)").is_ok());
        assert!(parse_selector(".foo- *").is_ok());
        assert!(parse_selector(".foo*").is_err());
        assert!(parse_selector(".foo-**").is_err());
        assert!(parse_selector(".-*").is_err());
        // `:has-slotted`
        assert!(parse_selector(":has-slotted").is_ok());
        assert!(parse_selector(":has-slotted(div + div)").is_ok());
        assert!(parse_selector(":has-slotted(div > span)").is_err());
        assert!(parse_selector(":has-slotted()").is_err());
        // An+B rejects non-integer dimension.
        assert!(parse_selector(":nth-child(1.5n)").is_err());
    }

    #[test]
    fn has_slotted_and_featureless_host_matching() {
        let mut doc = slop_html::parse("<div id='host'><div class='item'></div></div>");
        let host = doc.descendants(Document::ROOT).find(|&n| doc.element(n).and_then(|e| e.attr("id")) == Some("host")).unwrap();
        let sr = doc.attach_shadow(host);
        let slot = doc.create_element("slot");
        doc.append_child(sr, slot);

        let sel_any = &parse_selector(":has-slotted").unwrap()[0];
        let sel_item = &parse_selector(":has-slotted(.item)").unwrap()[0];
        let sel_miss = &parse_selector(":has-slotted(.other)").unwrap()[0];
        assert!(matches(sel_any, &doc, slot));
        assert!(matches(sel_item, &doc, slot));
        assert!(!matches(sel_miss, &doc, slot));
        assert!(!matches(sel_any, &doc, host));

        // Featureless host matching: `:host`, `:is(:host)`, `:not(:not(:host))`, `:not(div, :not(:host))` match;
        // `div:host`, `:host:not(div)`, `:is(:host(#wrong), #host)` must NOT match.
        for ok in [":host", ":host(#host)", ":is(:host)", ":is(div, :host)", ":not(:not(:host))", ":not(div, :not(:host))"] {
            let s = &parse_selector(ok).unwrap()[0];
            assert!(s.subject().can_match_featureless_host(), "{ok} should be host-matchable");
            assert!(matches_featureless_with_scope_proximity(s, &doc, host, Some(sr)).is_some(), "{ok} should match featureless host");
        }
        for bad in ["div:host", ":host:not(div)", ":host:not(:defined)", ":is(:host(#wrong), #host)"] {
            let s = &parse_selector(bad).unwrap()[0];
            assert!(matches_featureless_with_scope_proximity(s, &doc, host, Some(sr)).is_none(), "{bad} should NOT match featureless host");
        }
    }

    #[test]
    fn overflow_5_and_column_pseudo_selectors() {
        for ok in [
            "div::column",
            "div::column::scroll-marker",
            "#s::scroll-marker-group",
            "#s div::scroll-marker",
            "#s div::scroll-marker:target-current",
            "#s div::scroll-marker:target-before",
            "#s div::scroll-marker:target-after",
            "::scroll-button(up)",
            "::scroll-button(DOWN)",
            "::scroll-button( left )",
            "::scroll-button(inline-start):focus",
            "::scroll-button(block-end):disabled",
            "::scroll-button(*):enabled",
        ] {
            assert!(parse_selector(ok).is_ok(), "should parse: {ok}");
        }
        let sb = &parse_selector("::scroll-button( UP )").unwrap()[0];
        assert_eq!(sb.subject().pseudo_name.as_deref(), Some("scroll-button"));
        assert_eq!(sb.subject().scroll_button_dir.as_deref(), Some("up"));

        let sm = &parse_selector("div::scroll-marker:target-current").unwrap()[0];
        assert_eq!(sm.subject().pseudo_name.as_deref(), Some("scroll-marker"));
        assert!(sm.subject().pseudo_classes.is_empty());
        assert_eq!(sm.subject().part_pseudo_classes, vec![PseudoClass::TargetCurrent]);

        for bad in [
            "::scroll-button",
            "::scroll-button()",
            "::scroll-button('up')",
            "::scroll-button(up, down)",
            "::scroll-button(north)",
            "::scroll-button(5051)",
            "::column(1)",
            "::scroll-marker(1)",
            "::scroll-marker-group(before)",
        ] {
            assert!(parse_selector(bad).is_err(), "should reject: {bad}");
        }
    }
}
