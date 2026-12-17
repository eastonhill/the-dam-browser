//! Property grammars: which properties exist and which values each takes,
//! from the CSS Values 4 value definition syntax (section 2) as written in
//! `data/properties.txt` and `data/syntaxes.txt` (generated from mdn-data)
//! plus `data/extra-properties.txt` (kept by hand: newer properties, and
//! ranges such as `<length [0,∞]>` that the generated data leaves out).
//!
//! [`valid`] says whether a declared value matches its property's grammar.
//! A grammar that uses a type this module does not know is not checked: the
//! value counts as valid, so nothing is dropped for want of a rule.

use slop_css::{ComponentValue as CV, Token};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

const PROPERTIES: &str = include_str!("../data/properties.txt");
const SYNTAXES: &str = include_str!("../data/syntaxes.txt");
const EXTRA: &str = include_str!("../data/extra-properties.txt");

/// What the data says about a property.
#[derive(Debug, Clone)]
pub struct Property {
    pub name: String,
    pub inherited: bool,
    /// The initial value as text; for a shorthand, empty.
    pub initial: String,
    /// A shorthand's longhands, in the data's order.
    pub longhands: Vec<String>,
    pub(crate) syntax: String,
}

struct Tables {
    properties: HashMap<String, Property>,
    syntaxes: HashMap<String, String>,
}

fn tables() -> &'static Tables {
    static T: OnceLock<Tables> = OnceLock::new();
    T.get_or_init(|| {
        let mut properties = HashMap::new();
        let mut syntaxes = HashMap::new();
        for text in [PROPERTIES, SYNTAXES, EXTRA] {
            for line in text.lines() {
                if line.starts_with('#') || line.trim().is_empty() {
                    continue;
                }
                let fields: Vec<&str> = line.split('\t').collect();
                match fields.as_slice() {
                    [name, syntax] => {
                        syntaxes.insert(name.strip_prefix('@').unwrap_or(name).to_string(), syntax.to_string());
                    }
                    [name, inherited, initial, syntax] => {
                        let (initial, longhands) = match initial.strip_prefix('=') {
                            Some(list) => (String::new(), list.split(',').map(str::to_string).collect()),
                            None => (initial.to_string(), Vec::new()),
                        };
                        properties.insert(
                            name.to_string(),
                            Property { name: name.to_string(), inherited: *inherited == "1", initial, longhands, syntax: syntax.to_string() },
                        );
                    }
                    _ => {}
                }
            }
        }
        // Fix mdn-data longhand lists for logical border shorthands (CSS Logical Properties 1).
        for (name, longhands) in [
            ("border-block-color", &["border-block-start-color", "border-block-end-color"][..]),
            ("border-inline-color", &["border-inline-start-color", "border-inline-end-color"][..]),
            ("border-block-start", &["border-block-start-width", "border-block-start-style", "border-block-start-color"][..]),
            ("border-block-end", &["border-block-end-width", "border-block-end-style", "border-block-end-color"][..]),
            ("border-inline-start", &["border-inline-start-width", "border-inline-start-style", "border-inline-start-color"][..]),
            ("border-inline-end", &["border-inline-end-width", "border-inline-end-style", "border-inline-end-color"][..]),
            (
                "border-block",
                &[
                    "border-block-start-width", "border-block-start-style", "border-block-start-color",
                    "border-block-end-width", "border-block-end-style", "border-block-end-color",
                ][..],
            ),
            (
                "border-inline",
                &[
                    "border-inline-start-width", "border-inline-start-style", "border-inline-start-color",
                    "border-inline-end-width", "border-inline-end-style", "border-inline-end-color",
                ][..],
            ),
        ] {
            if let Some(p) = properties.get_mut(name) {
                p.initial.clear();
                p.longhands = longhands.iter().map(|s| (*s).to_string()).collect();
            }
        }
        // CSS Display 4: reading-flow grid-lanes values and reading-order property.
        if let Some(p) = properties.get_mut("reading-flow") {
            p.syntax = "normal | flex-visual | flex-flow | grid-rows | grid-columns | grid-order | grid-lanes-flow | grid-lanes-track | grid-lanes-order | source-order".to_string();
        }
        properties.insert(
            "reading-order".to_string(),
            Property {
                name: "reading-order".to_string(),
                inherited: false,
                initial: "0".to_string(),
                longhands: Vec::new(),
                syntax: "<integer>".to_string(),
            },
        );
        // CSS Basic UI 4 grammar and alias fixes over mdn-data.
        syntaxes.insert(
            "compat-auto".to_string(),
            "button | checkbox | listbox | menulist | meter | progress-bar | radio | searchfield | textarea".to_string(),
        );
        for name in ["appearance", "-webkit-appearance"] {
            properties.insert(
                name.to_string(),
                Property {
                    name: name.to_string(),
                    inherited: false,
                    initial: "none".to_string(),
                    longhands: Vec::new(),
                    syntax: "none | auto | textfield | menulist-button | <compat-auto>".to_string(),
                },
            );
        }
        if let Some(p) = properties.get_mut("caret") {
            p.initial.clear();
            p.longhands = ["caret-color", "caret-animation", "caret-shape"].iter().map(|s| (*s).to_string()).collect();
            p.syntax = "<'caret-color'> || <'caret-animation'> || <'caret-shape'>".to_string();
        }
        for name in ["nav-up", "nav-right", "nav-down", "nav-left"] {
            properties.entry(name.to_string()).or_insert_with(|| Property {
                name: name.to_string(),
                inherited: false,
                initial: "auto".to_string(),
                longhands: Vec::new(),
                syntax: "auto | <id-selector> [ current | root | <string> ]?".to_string(),
            });
        }
        // CSS Images 5 §4.5: `object-view-box`.
        properties.entry("object-view-box".to_string()).or_insert_with(|| Property {
            name: "object-view-box".to_string(),
            inherited: false,
            initial: "none".to_string(),
            longhands: Vec::new(),
            syntax: "none | <basic-shape-rect>".to_string(),
        });
        // CSS Images 3/4 grammar fixes over mdn-data.
        if let Some(p) = properties.get_mut("object-fit") {
            p.syntax = "fill | none | [ contain | cover ] || scale-down".to_string();
        }
        if let Some(p) = properties.get_mut("image-orientation") {
            p.inherited = true;
            p.initial = "from-image".to_string();
            p.syntax = "from-image | none".to_string();
        }
        if let Some(p) = properties.get_mut("image-rendering") {
            p.inherited = true;
            p.initial = "auto".to_string();
            p.syntax = "auto | smooth | high-quality | crisp-edges | pixelated".to_string();
        }
        if let Some(p) = properties.get_mut("image-resolution") {
            p.inherited = true;
            p.syntax = "[ from-image || <resolution> ] && snap?".to_string();
        }
        // CSS Text Decoration 3 & 4 grammar and inheritance fixes over mdn-data.
        if let Some(p) = properties.get_mut("text-decoration") {
            p.initial.clear();
            p.longhands = ["text-decoration-line", "text-decoration-thickness", "text-decoration-style", "text-decoration-color"]
                .iter()
                .map(|s| (*s).to_string())
                .collect();
        }
        if let Some(p) = properties.get_mut("text-decoration-thickness") {
            p.syntax = "auto | from-font | <length-percentage>".to_string();
        }
        if let Some(p) = properties.get_mut("text-underline-offset") {
            p.syntax = "auto | <length-percentage>".to_string();
        }
        if let Some(p) = properties.get_mut("text-underline-position") {
            p.inherited = true;
            p.syntax = "auto | [ from-font | under ] || [ left | right ]".to_string();
        }
        if let Some(p) = properties.get_mut("text-emphasis-style") {
            p.inherited = true;
        }
        if let Some(p) = properties.get_mut("text-emphasis-color") {
            p.inherited = true;
        }
        if let Some(p) = properties.get_mut("text-emphasis-position") {
            p.inherited = true;
            p.initial = "over".to_string();
            p.syntax = "auto | [ over | under ] && [ right | left ]?".to_string();
        }
        properties.entry("text-decoration-skip-spaces".to_string()).or_insert_with(|| Property {
            name: "text-decoration-skip-spaces".to_string(),
            inherited: true,
            initial: "none".to_string(),
            longhands: Vec::new(),
            syntax: "none | all | [ start || end ]".to_string(),
        });
        properties.entry("text-decoration-inset".to_string()).or_insert_with(|| Property {
            name: "text-decoration-inset".to_string(),
            inherited: false,
            initial: "auto".to_string(),
            longhands: Vec::new(),
            syntax: "auto | <length-percentage>{1,2}".to_string(),
        });
        // CSS Borders 4: `corner-shape` longhands, logical longhands, and shorthands.
        crate::corner_shape::register_properties(&mut properties);
        // CSS Borders 4 §3.2: `border-<side>-radius` side shorthands.
        for (name, longhands) in [
            ("border-top-radius", ["border-top-left-radius", "border-top-right-radius"]),
            ("border-right-radius", ["border-top-right-radius", "border-bottom-right-radius"]),
            ("border-bottom-radius", ["border-bottom-left-radius", "border-bottom-right-radius"]),
            ("border-left-radius", ["border-top-left-radius", "border-bottom-left-radius"]),
            ("border-block-start-radius", ["border-start-start-radius", "border-start-end-radius"]),
            ("border-block-end-radius", ["border-end-start-radius", "border-end-end-radius"]),
            ("border-inline-start-radius", ["border-start-start-radius", "border-end-start-radius"]),
            ("border-inline-end-radius", ["border-start-end-radius", "border-end-end-radius"]),
        ] {
            properties.insert(
                name.to_string(),
                Property {
                    name: name.to_string(),
                    inherited: false,
                    initial: String::new(),
                    longhands: longhands.iter().map(|s| (*s).to_string()).collect(),
                    syntax: "<length-percentage [0,∞]>{1,2} [ / <length-percentage [0,∞]>{1,2} ]?".to_string(),
                },
            );
        }
        // CSS Borders 4 §5: `border-shape`.
        properties.entry("border-shape".to_string()).or_insert_with(|| Property {
            name: "border-shape".to_string(),
            inherited: false,
            initial: "none".to_string(),
            longhands: Vec::new(),
            syntax: "none | <basic-shape> <geometry-box>? [ <basic-shape> <geometry-box>? ]?".to_string(),
        });
        // CSS Sizing 4 §4.1: `contain-intrinsic-*` allows `auto none` and non-negative `<length [0,∞]>`.
        for name in [
            "contain-intrinsic-width",
            "contain-intrinsic-height",
            "contain-intrinsic-inline-size",
            "contain-intrinsic-block-size",
        ] {
            if let Some(p) = properties.get_mut(name) {
                p.syntax = "auto? [ none | <length [0,∞]> ]".to_string();
            }
        }
        if let Some(p) = properties.get_mut("contain-intrinsic-size") {
            p.syntax = "[ auto? [ none | <length [0,∞]> ] ]{1,2}".to_string();
        }
        // CSS Values 5 §8.3: `<position>` adds `x-start` / `x-end` / `y-start` / `y-end`.
        syntaxes.insert(
            "position".to_string(),
            "[ [ left | center | right | x-start | x-end ] || [ top | center | bottom | y-start | y-end ] | [ left | center | right | x-start | x-end | <length-percentage> ] [ top | center | bottom | y-start | y-end | <length-percentage> ]? | [ [ left | right | x-start | x-end ] <length-percentage> ] && [ [ top | bottom | y-start | y-end ] <length-percentage> ] ]".to_string(),
        );
        Tables { properties, syntaxes }
    })
}

/// The property by its name (lower case), if it exists. A prefixed name
/// (`-webkit-transition`) the data does not list is its unprefixed one.
pub fn property(name: &str) -> Option<&'static Property> {
    let t = tables();
    t.properties.get(name).or_else(|| t.properties.get(unprefixed(name)?))
}

fn unprefixed(name: &str) -> Option<&str> {
    name.strip_prefix("-webkit-").or_else(|| name.strip_prefix("-moz-"))
}

/// Every property the data knows, in no particular order.
pub fn properties() -> impl Iterator<Item = &'static Property> {
    tables().properties.values()
}

/// Make `@supports` and `CSS.supports` check values against these grammars.
pub fn install() {
    slop_css::parser::set_declaration_validator(valid);
}

pub fn is_known(name: &str) -> bool {
    (name.starts_with("--") && name.len() > 2) || property(name).is_some()
}

/// The CSS-wide keywords (CSS Values 4 §7.3).
pub fn is_wide_keyword(s: &str) -> bool {
    ["initial", "inherit", "unset", "revert", "revert-layer"].iter().any(|k| s.eq_ignore_ascii_case(k))
}

/// The most component values a value may have to be checked.
const MAX_CHECKED: usize = 2000;

/// Whether `value` (the declaration's value, `!important` removed) is valid
/// for `property`. Unknown properties are invalid; custom properties take
/// anything; a value with `var()` or `env()` is checked when it is used.
#[inline]
fn is_simple_length_unit(u: &str) -> bool {
    u.eq_ignore_ascii_case("px")
        || u.eq_ignore_ascii_case("em")
        || u.eq_ignore_ascii_case("rem")
        || u.eq_ignore_ascii_case("vw")
        || u.eq_ignore_ascii_case("vh")
        || u.eq_ignore_ascii_case("ch")
        || u.eq_ignore_ascii_case("ex")
        || u.eq_ignore_ascii_case("pt")
        || u.eq_ignore_ascii_case("cm")
        || u.eq_ignore_ascii_case("mm")
        || u.eq_ignore_ascii_case("in")
        || u.eq_ignore_ascii_case("pc")
        || u.eq_ignore_ascii_case("vmin")
        || u.eq_ignore_ascii_case("vmax")
}

#[inline]
fn is_simple_len_or_pct_or_zero(cv: &CV, allow_pct: bool) -> bool {
    match cv {
        CV::Token(Token::Dimension(n, u)) => n.is_finite() && is_simple_length_unit(u),
        CV::Token(Token::Percentage(n)) => allow_pct && n.is_finite(),
        CV::Token(Token::Number(n, _)) => *n == 0.0,
        _ => false,
    }
}

/// Fast-path validation for the most common inline-style declarations so hot
/// style mutation loops (`left`, `top`, `width`, `height`, `opacity`,
/// `transform: translate3d(...)`) skip `format!("'{}'", ...)` + backtracking
/// grammar search. Only returns `true` for unambiguously valid values; every
/// other input falls through to the full grammar matcher.
fn fast_valid(property: &str, value: &[CV]) -> bool {
    let mut single: Option<&CV> = None;
    for cv in value {
        if matches!(cv, CV::Token(Token::Whitespace)) {
            continue;
        }
        if single.is_some() {
            return false;
        }
        single = Some(cv);
    }
    let Some(cv) = single else { return false };
    match property {
        "left" | "right" | "top" | "bottom"
        | "margin-top" | "margin-right" | "margin-bottom" | "margin-left" => {
            is_simple_len_or_pct_or_zero(cv, true)
                || matches!(cv, CV::Token(Token::Ident(k)) if k.eq_ignore_ascii_case("auto"))
        }
        "width" | "height" | "min-width" | "max-width" | "min-height" | "max-height"
        | "padding-top" | "padding-right" | "padding-bottom" | "padding-left"
        | "font-size" | "gap" | "row-gap" | "column-gap" => {
            match cv {
                CV::Token(Token::Dimension(n, u)) => n.is_finite() && *n >= 0.0 && is_simple_length_unit(u),
                CV::Token(Token::Percentage(n)) => n.is_finite() && *n >= 0.0,
                CV::Token(Token::Number(n, _)) => *n == 0.0,
                _ => false,
            }
        }
        "opacity" => match cv {
            CV::Token(Token::Number(n, _)) | CV::Token(Token::Percentage(n)) => n.is_finite(),
            _ => false,
        },
        "z-index" | "order" => matches!(cv, CV::Token(Token::Number(_, true))),
        "transform" => {
            let CV::Function { name, values } = cv else {
                return matches!(cv, CV::Token(Token::Ident(k)) if k.eq_ignore_ascii_case("none"));
            };
            // Collect non-whitespace args separated by commas (at most 3).
            let mut args: [Option<&CV>; 3] = [None, None, None];
            let mut argc = 0usize;
            let mut expect_comma = false;
            for v in values {
                if matches!(v, CV::Token(Token::Whitespace)) {
                    continue;
                }
                if expect_comma {
                    if !matches!(v, CV::Token(Token::Comma)) {
                        return false;
                    }
                    expect_comma = false;
                } else {
                    if argc >= 3 {
                        return false;
                    }
                    args[argc] = Some(v);
                    argc += 1;
                    expect_comma = true;
                }
            }
            if !expect_comma {
                return false;
            }
            if name.eq_ignore_ascii_case("translate3d") {
                argc == 3
                    && is_simple_len_or_pct_or_zero(args[0].unwrap(), true)
                    && is_simple_len_or_pct_or_zero(args[1].unwrap(), true)
                    && is_simple_len_or_pct_or_zero(args[2].unwrap(), false)
            } else if name.eq_ignore_ascii_case("translate") {
                (argc == 1 || argc == 2)
                    && is_simple_len_or_pct_or_zero(args[0].unwrap(), true)
                    && args[1].is_none_or(|a| is_simple_len_or_pct_or_zero(a, true))
            } else if name.eq_ignore_ascii_case("translatex") || name.eq_ignore_ascii_case("translatey") {
                argc == 1 && is_simple_len_or_pct_or_zero(args[0].unwrap(), true)
            } else if name.eq_ignore_ascii_case("translatez") {
                argc == 1 && is_simple_len_or_pct_or_zero(args[0].unwrap(), false)
            } else if name.eq_ignore_ascii_case("scale") {
                (argc == 1 || argc == 2)
                    && matches!(args[0].unwrap(), CV::Token(Token::Number(n, _)) if n.is_finite())
                    && args[1].is_none_or(|a| matches!(a, CV::Token(Token::Number(n, _)) if n.is_finite()))
            } else if name.eq_ignore_ascii_case("scalex") || name.eq_ignore_ascii_case("scaley") {
                argc == 1 && matches!(args[0].unwrap(), CV::Token(Token::Number(n, _)) if n.is_finite())
            } else {
                false
            }
        }
        _ => false,
    }
}

pub fn valid(property: &str, value: &[CV]) -> bool {
    if property.starts_with("--") {
        return property.len() > 2 && slop_css::parser::valid_declaration_value(value, true);
    }
    if fast_valid(property, value) {
        return true;
    }
    let Some(found) = self::property(property) else { return false };
    let Some(grammar) = grammar_of(&format!("'{}'", found.name)) else { return true };
    // Values this long (built up by var() substitution) are not matched:
    // the search would cost more than it is worth. They count as valid.
    if value.len() > MAX_CHECKED {
        return true;
    }
    let items = solid(value);
    if items.is_empty() {
        return false;
    }
    if let [CV::Token(Token::Ident(k))] = items.as_slice() {
        if is_wide_keyword(k) {
            return true;
        }
    }
    // A `!` or `;` left in the value (`!important !important`, invalid var()) is never valid.
    if !slop_css::parser::valid_declaration_value(value, false) {
        return false;
    }
    if items.iter().any(has_substitution) {
        return valid_attr_braces(value);
    }
    if let Some(v) = crate::anchor::valid(&found.name, value) {
        return v;
    }
    if let Some(v) = crate::gaps::valid(&found.name, value) {
        return v;
    }
    if let Some(v) = crate::corner_shape::valid(&found.name, value) {
        return v;
    }
    if found.name == "border-shape" {
        return valid_border_shape(&items);
    }
    if found.name == "display" {
        return crate::parse_display_canonical(value).is_some();
    }
    if found.name == "contain" {
        return parse_contain_canonical(value, false).is_some();
    }
    if found.name == "will-change" {
        return parse_will_change_canonical(value).is_some();
    }
    if found.name == "container-name" {
        return parse_container_name_canonical(value).is_some();
    }
    if found.name == "container-type" {
        return parse_container_type_canonical(value).is_some();
    }
    if found.name == "view-transition-name" {
        return parse_view_transition_name_canonical(value).is_some();
    }
    if found.name == "view-transition-class" {
        return parse_view_transition_class_canonical(value).is_some();
    }
    if found.name == "view-transition-group" {
        return parse_view_transition_group_canonical(value).is_some();
    }
    if found.name == "transition" {
        return canonical_transition(value, false).is_some();
    }
    if found.name == "transition-property" {
        return parse_transition_property_canonical(value).is_some();
    }
    if matches!(found.name.as_str(), "transition-timing-function" | "animation-timing-function") {
        return parse_timing_function_canonical(value, None).is_some();
    }
    if found.name == "animation" {
        return canonical_animation(value, false).is_some();
    }
    if found.name == "animation-name" {
        return parse_animation_name_canonical(value).is_some();
    }
    if found.name == "animation-composition" {
        return parse_animation_composition_canonical(value).is_some();
    }
    if found.name == "animation-range-start" {
        return parse_animation_range_longhand_canonical(value, false, None).is_some();
    }
    if found.name == "animation-range-end" {
        return parse_animation_range_longhand_canonical(value, true, None).is_some();
    }
    if found.name == "animation-range" {
        return parse_animation_range_shorthand_canonical(value, None).is_some();
    }
    if found.name == "container" {
        return parse_container_canonical(value).is_some();
    }
    if found.name == "text-box-edge" {
        return parse_text_box_edge_canonical(value).is_some();
    }
    if found.name == "text-box" {
        return parse_text_box_canonical(value).is_some();
    }
    if found.name == "font-palette" {
        return parse_font_palette_canonical(value, None).is_some();
    }
    if matches!(found.name.as_str(), "filter" | "backdrop-filter") {
        return parse_filter_canonical(value, None).is_some();
    }
    if found.name == "object-view-box" {
        return valid_object_view_box(&items);
    }
    if found.name == "background-clip" {
        return value.split(|v| *v == CV::Token(Token::Comma)).all(|layer| {
            let parts: Vec<String> = layer
                .iter()
                .filter(|v| !matches!(v, CV::Token(Token::Whitespace)))
                .filter_map(|v| v.ident().map(str::to_ascii_lowercase))
                .collect();
            let raw_count = layer.iter().filter(|v| !matches!(v, CV::Token(Token::Whitespace))).count();
            if parts.len() != raw_count || parts.is_empty() {
                return false;
            }
            match parts.as_slice() {
                [a] => matches!(a.as_str(), "border-box" | "padding-box" | "content-box" | "border-area" | "text"),
                [a, b] => (a == "border-area" && b == "text") || (a == "text" && b == "border-area"),
                _ => false,
            }
        });
    }
    if matches!(
        found.name.as_str(),
        "width"
            | "height"
            | "min-width"
            | "min-height"
            | "max-width"
            | "max-height"
            | "inline-size"
            | "block-size"
            | "min-inline-size"
            | "min-block-size"
            | "max-inline-size"
            | "max-block-size"
            | "flex-basis"
    ) {
        if let [CV::Function { name, values: fn_args }] = items.as_slice() {
            if name.eq_ignore_ascii_case("calc-size") {
                return valid_calc_size_for_property(&found.name, fn_args);
            }
        }
    }
    let matched = match grammar {
        Compiled::Unchecked => true,
        Compiled::Node(node) => Matcher::default().run(node, &items, 0).contains(&items.len()),
    };
    if !matched {
        return false;
    }
    if found.name == "grid-template-areas" {
        return crate::grid::parse_areas(value).is_some();
    }
    if matches!(found.name.as_str(), "grid-template-columns" | "grid-template-rows")
        && items.first().and_then(|v| v.ident()).is_some_and(|w| w.eq_ignore_ascii_case("subgrid"))
    {
        let mut auto_fills = 0usize;
        for item in &items[1..] {
            if let CV::Function { name, values } = item {
                if name.eq_ignore_ascii_case("repeat") {
                    if let Some(comma) = values.iter().position(|v| *v == CV::Token(Token::Comma)) {
                        let first = values[..comma].iter().find(|v| !v.is_whitespace());
                        if first.and_then(|v| v.ident()).is_some_and(|w| w.eq_ignore_ascii_case("auto-fill")) {
                            auto_fills += 1;
                            if auto_fills > 1 {
                                return false;
                            }
                        }
                    }
                }
            }
        }
    }
    // CSS Flexbox 1 §7.1: in the `flex` shorthand, a unitless zero that is not
    // preceded by two flex factors must be interpreted as a flex factor, never
    // as `<flex-basis>` (so `0 2 3` and `0 0 1` are invalid).
    if found.name == "flex" {
        let mut numbers = 0usize;
        let mut has_basis = false;
        let mut after_number = false;
        for item in &items {
            let one = std::slice::from_ref(item);
            let is_num = match item {
                CV::Token(Token::Number(..)) => true,
                CV::Function { name, .. } if is_math_function(name) => valid("flex-grow", one) && !valid("flex-basis", one),
                _ => false,
            };
            if is_num && (numbers == 0 || after_number) {
                numbers += 1;
                after_number = true;
            } else {
                if has_basis {
                    return false;
                }
                has_basis = true;
                after_number = false;
            }
        }
        if numbers > 3 || (numbers == 3 && (has_basis || !matches!(items.last(), Some(CV::Token(Token::Number(n, _))) if *n == 0.0))) {
            return false;
        }
    }
    // `path(...)` inside `clip-path` / `offset-path` / `shape-outside` must hold valid non-empty
    // SVG path data (CSS Shapes 1 §13.1). `offset-path` does not accept `<fill-rule>` in `path()`
    // or unitless `0` angles in `ray()`.
    if matches!(found.name.as_str(), "clip-path" | "offset-path" | "shape-outside") {
        for item in &items {
            if let CV::Function { name, values } = item {
                if name.eq_ignore_ascii_case("path") {
                    if found.name == "offset-path" {
                        let non_ws_args: Vec<&CV> = values.iter().filter(|v| !v.is_whitespace()).collect();
                        if !matches!(non_ws_args.as_slice(), [CV::Token(Token::Str(_))]) {
                            return false;
                        }
                    }
                    let s = values.iter().find_map(|v| match v {
                        CV::Token(Token::Str(s)) => Some(s.as_str()),
                        _ => None,
                    });
                    if !s.is_some_and(|p| canonical_svg_path(p).is_some()) {
                        return false;
                    }
                } else if name.eq_ignore_ascii_case("circle") || name.eq_ignore_ascii_case("ellipse") {
                    let non_ws_args: Vec<&CV> = values.iter().filter(|v| !v.is_whitespace()).collect();
                    if let Some(at_pos) = non_ws_args.iter().position(|v| matches!(v, CV::Token(Token::Ident(s)) if s.eq_ignore_ascii_case("at"))) {
                        let pos = &non_ws_args[at_pos + 1..];
                        let is_h = |v: &CV| matches!(v, CV::Token(Token::Ident(s)) if s.eq_ignore_ascii_case("left") || s.eq_ignore_ascii_case("right"));
                        let is_v = |v: &CV| matches!(v, CV::Token(Token::Ident(s)) if s.eq_ignore_ascii_case("top") || s.eq_ignore_ascii_case("bottom"));
                        let is_kw = |v: &CV| is_h(v) || is_v(v) || matches!(v, CV::Token(Token::Ident(s)) if s.eq_ignore_ascii_case("center"));
                        let ok = match pos {
                            [_] => true,
                            [a, b] => {
                                if is_kw(a) && is_kw(b) {
                                    !(is_h(a) && is_h(b)) && !(is_v(a) && is_v(b))
                                } else {
                                    // Two-value <position>: horizontal first, vertical second (no `50% left` or `top 50%`).
                                    !is_v(a) && !is_h(b)
                                }
                            }
                            [a, b, c, d] => {
                                !is_kw(b) && !is_kw(d) && ((is_h(a) && is_v(c)) || (is_v(a) && is_h(c)))
                            }
                            _ => false,
                        };
                        if !ok {
                            return false;
                        }
                    }
                } else if found.name == "offset-path" && name.eq_ignore_ascii_case("ray") {
                    // Reject unitless `0` as `<angle>` in `ray(...)` (before `at`).
                    for v in values.iter().filter(|v| !v.is_whitespace()) {
                        if matches!(v, CV::Token(Token::Ident(s)) if s.eq_ignore_ascii_case("at")) {
                            break;
                        }
                        if matches!(v, CV::Token(Token::Number(_, _))) {
                            return false;
                        }
                    }
                }
            }
        }
    }
    if found.name == "offset-rotate" {
        if items.iter().any(|v| matches!(v, CV::Token(Token::Number(_, _)))) {
            return false;
        }
    }
    // CSS Fonts 4 §6.12 / §6.13: OpenType tags must be 4 printable ASCII chars (0x20..=0x7E).
    if matches!(found.name.as_str(), "font-feature-settings" | "font-variation-settings") {
        for item in &items {
            if let CV::Token(Token::Str(s)) = item {
                if s.len() != 4 || !s.bytes().all(|b| (0x20..=0x7E).contains(&b)) {
                    return false;
                }
            }
        }
    }
    // CSS Fonts 4 §6.11: `font-language-override` string is 1..=4 printable ASCII chars.
    if found.name == "font-language-override" {
        for item in &items {
            if let CV::Token(Token::Str(s)) = item {
                if s.is_empty() || s.len() > 4 || !s.bytes().all(|b| (0x20..=0x7E).contains(&b)) {
                    return false;
                }
            }
        }
    }
    true
}

/// The component values without whitespace.
fn solid(values: &[CV]) -> Vec<CV> {
    values.iter().filter(|v| !v.is_whitespace()).cloned().collect()
}

fn has_substitution(v: &CV) -> bool {
    match v {
        CV::Function { name, values } => {
            let n = name.to_ascii_lowercase();
            n == "var" || n == "env" || n == "attr" || values.iter().any(has_substitution)
        }
        CV::Block { values, .. } => values.iter().any(has_substitution),
        _ => false,
    }
}

/// CSS Values 5 §3.1 / §7.2: a `{}`-wrapped fallback argument in `attr(...)`
/// must be the sole non-whitespace component value after the comma; trailing
/// tokens or commas after `{...}` are a parse-time syntax error.
fn valid_attr_braces(values: &[CV]) -> bool {
    for v in values {
        match v {
            CV::Function { name, values: inner } => {
                if name.eq_ignore_ascii_case("attr") {
                    if let Some(comma) = inner.iter().position(|x| *x == CV::Token(Token::Comma)) {
                        let fb: Vec<&CV> = inner[comma + 1..].iter().filter(|x| !x.is_whitespace()).collect();
                        if matches!(fb.first(), Some(CV::Block { open: '{', .. })) && fb.len() > 1 {
                            return false;
                        }
                    }
                }
                if !valid_attr_braces(inner) {
                    return false;
                }
            }
            CV::Block { values: inner, .. } => {
                if !valid_attr_braces(inner) {
                    return false;
                }
            }
            _ => {}
        }
    }
    true
}

// ----- Grammar trees ------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Node {
    Keyword(String),
    /// A delimiter that must appear as written: `,` or `/`.
    Literal(char),
    /// A type, `<length>`, with an optional range.
    Type(String, Option<(f64, f64)>),
    /// `name( … )`.
    Function(String, Box<Node>),
    /// `'[' … ']'`: a bracketed block (grid line names).
    Brackets(Box<Node>),
    Seq(Vec<Node>),
    AllOf(Vec<Node>),
    AnyOf(Vec<Node>),
    OneOf(Vec<Node>),
    Repeat { node: Box<Node>, min: usize, max: usize, comma: bool },
    /// Matches nothing (an empty sequence).
    Empty,
}

enum Compiled {
    Node(Node),
    /// The grammar uses something this module cannot check.
    Unchecked,
}

/// A named grammar: `'prop'` for a property's, `name` for a syntax,
/// `name()` for a function's. Compiled once.
fn grammar_of(name: &str) -> Option<&'static Compiled> {
    static CACHE: OnceLock<std::sync::Mutex<HashMap<String, &'static Compiled>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(c) = cache.lock().unwrap().get(name) {
        return Some(c);
    }
    let t = tables();
    let text = if let Some(p) = name.strip_prefix('\'').and_then(|n| n.strip_suffix('\'')) {
        &t.properties.get(p)?.syntax
    } else {
        t.syntaxes.get(name)?
    };
    let compiled = match Parser::new(text).parse() {
        Some(node) if known_types(&node, &mut HashSet::new()) => Compiled::Node(node),
        _ => Compiled::Unchecked,
    };
    let leaked: &'static Compiled = Box::leak(Box::new(compiled));
    cache.lock().unwrap().insert(name.to_string(), leaked);
    Some(leaked)
}

/// True when every type the grammar names is a primitive or a syntax with
/// a grammar that is itself all known.
fn known_types(node: &Node, seen: &mut HashSet<String>) -> bool {
    match node {
        Node::Type(name, _) => {
            if primitive(name) {
                return true;
            }
            if !seen.insert(name.clone()) {
                return true;
            }
            let t = tables();
            let text = if let Some(p) = name.strip_prefix('\'').and_then(|n| n.strip_suffix('\'')) {
                t.properties.get(p).map(|p| &p.syntax)
            } else {
                t.syntaxes.get(name.as_str())
            };
            match text.and_then(|s| Parser::new(s).parse()) {
                Some(inner) => known_types(&inner, seen),
                None => false,
            }
        }
        Node::Function(_, n) | Node::Brackets(n) => known_types(n, seen),
        Node::Repeat { node, .. } => known_types(node, seen),
        Node::Seq(v) | Node::AllOf(v) | Node::AnyOf(v) | Node::OneOf(v) => v.iter().all(|n| known_types(n, seen)),
        Node::Keyword(_) | Node::Literal(_) | Node::Empty => true,
    }
}

/// The types matched directly against a component value.
fn primitive(name: &str) -> bool {
    matches!(
        name,
        "length" | "percentage" | "number" | "integer" | "angle" | "time" | "frequency" | "resolution" | "flex" | "dimension"
            | "zero" | "string" | "url" | "ident" | "custom-ident" | "custom-ident-not-none" | "grid-ident" | "dashed-ident" | "custom-property-name" | "hex-color"
            | "color" | "declaration-value" | "any-value" | "length-percentage" | "angle-percentage" | "top" | "right" | "bottom" | "left"
            | "x" | "y" | "image" | "cursor-image" | "string-token" | "ident-token" | "id-selector" | "counter-style" | "palette-identifier"
    )
}

// ----- The syntax of value definitions (CSS Values 4 §2) ------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Open,
    Close,
    Bar,
    Bars,
    Ands,
    Type(String, Option<(f64, f64)>),
    Word(String),
    Func(String),
    RParen,
    Literal(char),
    QuotedOpen,
    QuotedClose,
    Mult(usize, usize, bool),
    Bang,
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
}

impl Parser {
    fn new(text: &str) -> Parser {
        Parser { toks: lex(text), pos: 0 }
    }

    fn parse(mut self) -> Option<Node> {
        let node = self.alternatives()?;
        (self.pos == self.toks.len()).then_some(node)
    }

    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    /// `a | b`: lowest precedence.
    fn alternatives(&mut self) -> Option<Node> {
        let mut list = vec![self.any_of()?];
        while self.peek() == Some(&Tok::Bar) {
            self.pos += 1;
            list.push(self.any_of()?);
        }
        Some(if list.len() == 1 { list.pop()? } else { Node::OneOf(list) })
    }

    fn any_of(&mut self) -> Option<Node> {
        let mut list = vec![self.all_of()?];
        while self.peek() == Some(&Tok::Bars) {
            self.pos += 1;
            list.push(self.all_of()?);
        }
        Some(if list.len() == 1 { list.pop()? } else { Node::AnyOf(list) })
    }

    fn all_of(&mut self) -> Option<Node> {
        let mut list = vec![self.sequence()?];
        while self.peek() == Some(&Tok::Ands) {
            self.pos += 1;
            list.push(self.sequence()?);
        }
        Some(if list.len() == 1 { list.pop()? } else { Node::AllOf(list) })
    }

    fn sequence(&mut self) -> Option<Node> {
        let mut list = Vec::new();
        while let Some(t) = self.peek() {
            if matches!(t, Tok::Bar | Tok::Bars | Tok::Ands | Tok::Close | Tok::RParen | Tok::QuotedClose) {
                break;
            }
            list.push(self.multiplied()?);
        }
        let list = elide_commas(list);
        Some(match list.len() {
            0 => Node::Empty,
            1 => list.into_iter().next()?,
            _ => Node::Seq(list),
        })
    }

    fn multiplied(&mut self) -> Option<Node> {
        let mut node = self.term()?;
        loop {
            match self.peek().cloned() {
                Some(Tok::Mult(min, max, comma)) => {
                    self.pos += 1;
                    node = Node::Repeat { node: Box::new(node), min, max, comma };
                }
                Some(Tok::Bang) => self.pos += 1,
                _ => return Some(node),
            }
        }
    }

    fn term(&mut self) -> Option<Node> {
        let t = self.peek()?.clone();
        self.pos += 1;
        match t {
            Tok::Open => {
                let inner = self.alternatives()?;
                (self.peek() == Some(&Tok::Close)).then(|| self.pos += 1)?;
                Some(inner)
            }
            Tok::QuotedOpen => {
                let inner = self.alternatives()?;
                (self.peek() == Some(&Tok::QuotedClose)).then(|| self.pos += 1)?;
                Some(Node::Brackets(Box::new(inner)))
            }
            Tok::Func(name) => {
                let inner = self.alternatives()?;
                (self.peek() == Some(&Tok::RParen)).then(|| self.pos += 1)?;
                Some(Node::Function(name, Box::new(inner)))
            }
            Tok::Type(name, range) => Some(Node::Type(name, range)),
            Tok::Word(w) => Some(Node::Keyword(w)),
            Tok::Literal(c) => Some(Node::Literal(c)),
            _ => None,
        }
    }
}

/// A comma next to an optional term goes when the term is left out (CSS
/// Values 4 §2.6): `a , b?` is `a [ , b ]?` and `a? , b` is `[ a , ]? b`.
fn elide_commas(list: Vec<Node>) -> Vec<Node> {
    let optional = |n: &Node| matches!(n, Node::Repeat { min: 0, max: 1, .. });
    let comma = |n: &Node| matches!(n, Node::Literal(','));
    let mut out: Vec<Node> = Vec::new();
    let mut it = list.into_iter().peekable();
    while let Some(n) = it.next() {
        if comma(&n) && it.peek().is_some_and(|next| optional(next)) && !out.is_empty() {
            if let Some(Node::Repeat { node, .. }) = it.next() {
                out.push(Node::Repeat { node: Box::new(Node::Seq(vec![Node::Literal(','), *node])), min: 0, max: 1, comma: false });
            }
            continue;
        }
        if optional(&n) && it.peek().is_some_and(comma) {
            // `a? , b`: only when something follows the comma.
            let Node::Repeat { node, .. } = n else { unreachable!() };
            it.next();
            if it.peek().is_some() {
                out.push(Node::Repeat { node: Box::new(Node::Seq(vec![*node, Node::Literal(',')])), min: 0, max: 1, comma: false });
            } else {
                out.push(Node::Repeat { node, min: 0, max: 1, comma: false });
                out.push(Node::Literal(','));
            }
            continue;
        }
        out.push(n);
    }
    out
}

fn lex(text: &str) -> Vec<Tok> {
    let c: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    let number = |c: &[char], i: &mut usize| -> Option<usize> {
        let start = *i;
        while *i < c.len() && c[*i].is_ascii_digit() {
            *i += 1;
        }
        (start < *i).then(|| c[start..*i].iter().collect::<String>().parse().ok())?
    };
    while i < c.len() {
        let ch = c[i];
        match ch {
            ' ' | '\t' | '\n' => i += 1,
            '[' => {
                out.push(Tok::Open);
                i += 1;
            }
            ']' => {
                out.push(Tok::Close);
                i += 1;
            }
            ')' => {
                out.push(Tok::RParen);
                i += 1;
            }
            '|' if c.get(i + 1) == Some(&'|') => {
                out.push(Tok::Bars);
                i += 2;
            }
            '|' => {
                out.push(Tok::Bar);
                i += 1;
            }
            '&' if c.get(i + 1) == Some(&'&') => {
                out.push(Tok::Ands);
                i += 2;
            }
            '?' => {
                out.push(Tok::Mult(0, 1, false));
                i += 1;
            }
            '*' => {
                out.push(Tok::Mult(0, usize::MAX, false));
                i += 1;
            }
            '+' => {
                out.push(Tok::Mult(1, usize::MAX, false));
                i += 1;
            }
            '!' => {
                out.push(Tok::Bang);
                i += 1;
            }
            '#' => {
                i += 1;
                // `#{1,4}`: a comma-separated list of that many.
                let (mut min, mut max) = (1, usize::MAX);
                if c.get(i) == Some(&'{') {
                    i += 1;
                    min = number(&c, &mut i).unwrap_or(1);
                    max = min;
                    if c.get(i) == Some(&',') {
                        i += 1;
                        max = number(&c, &mut i).unwrap_or(usize::MAX);
                    }
                    i += 1;
                }
                out.push(Tok::Mult(min, max, true));
            }
            '{' => {
                i += 1;
                let min = number(&c, &mut i).unwrap_or(0);
                let mut max = min;
                if c.get(i) == Some(&',') {
                    i += 1;
                    max = number(&c, &mut i).unwrap_or(usize::MAX);
                }
                i += 1;
                out.push(Tok::Mult(min, max, false));
            }
            '\'' => {
                let end = c[i + 1..].iter().position(|&x| x == '\'').map_or(c.len(), |p| i + 1 + p);
                let inner: String = c[i + 1..end].iter().collect();
                match inner.as_str() {
                    "[" => out.push(Tok::QuotedOpen),
                    "]" => out.push(Tok::QuotedClose),
                    s if s.chars().count() == 1 => out.push(Tok::Literal(s.chars().next().unwrap_or(','))),
                    s => out.push(Tok::Word(s.to_string())),
                }
                i = end + 1;
            }
            ',' | '/' | ':' | ';' | '=' | '<' if ch != '<' || c.get(i + 1).is_some_and(|n| *n == ' ' || *n == '=') => {
                out.push(Tok::Literal(ch));
                i += 1;
            }
            '<' => {
                let end = c[i..].iter().position(|&x| x == '>').map_or(c.len(), |p| i + p);
                let inner: String = c[i + 1..end].iter().collect();
                i = end + 1;
                // `<length [0,∞]>`: a type with a range.
                let (name, range) = match inner.split_once('[') {
                    Some((n, r)) => {
                        let r = r.trim_end_matches(']');
                        let bound = |s: &str| -> f64 {
                            match s.trim() {
                                "∞" | "+∞" => f64::INFINITY,
                                "-∞" | "−∞" => f64::NEG_INFINITY,
                                v => v.parse().unwrap_or(0.0),
                            }
                        };
                        let (a, b) = r.split_once(',').unwrap_or((r, "∞"));
                        (n.trim().to_string(), Some((bound(a), bound(b))))
                    }
                    None => (inner.trim().to_string(), None),
                };
                out.push(Tok::Type(name, range));
            }
            _ => {
                let start = i;
                while i < c.len() && !matches!(c[i], ' ' | '\t' | '[' | ']' | '|' | '&' | '?' | '*' | '+' | '#' | '{' | ',' | '/' | ')' | '(' | '\'' | '<' | '!') {
                    i += 1;
                }
                if i == start {
                    // Something this lexer does not know: make it unparseable.
                    out.push(Tok::Close);
                    out.push(Tok::Close);
                    i += 1;
                    continue;
                }
                let word: String = c[start..i].iter().collect();
                if c.get(i) == Some(&'(') {
                    i += 1;
                    out.push(Tok::Func(word.to_ascii_lowercase()));
                } else {
                    out.push(Tok::Word(word));
                }
            }
        }
    }
    out
}

// ----- Matching -----------------------------------------------------------------------------

/// Matches grammars against component values (whitespace removed), giving
/// every position a match can end at, so that juxtaposition and the
/// combinators backtrack without trying the same thing twice.
#[derive(Default)]
struct Matcher {
    depth: usize,
}

impl Matcher {
    fn run(&mut self, node: &Node, items: &[CV], pos: usize) -> Vec<usize> {
        if self.depth > 64 {
            return Vec::new();
        }
        self.depth += 1;
        let r = self.ends(node, items, pos);
        self.depth -= 1;
        r
    }

    fn ends(&mut self, node: &Node, items: &[CV], pos: usize) -> Vec<usize> {
        match node {
            Node::Empty => vec![pos],
            Node::Keyword(k) => match items.get(pos) {
                Some(CV::Token(Token::Ident(i))) if i.eq_ignore_ascii_case(k) => vec![pos + 1],
                _ => Vec::new(),
            },
            Node::Literal(ch) => match items.get(pos) {
                Some(CV::Token(Token::Comma)) if *ch == ',' => vec![pos + 1],
                Some(CV::Token(Token::Delim(d))) if d == ch => vec![pos + 1],
                Some(CV::Token(Token::Colon)) if *ch == ':' => vec![pos + 1],
                Some(CV::Token(Token::Semicolon)) if *ch == ';' => vec![pos + 1],
                _ => Vec::new(),
            },
            Node::Type(name, range) => self.typed(name, *range, items, pos),
            Node::Function(name, inner) => match items.get(pos) {
                Some(CV::Function { name: n, values }) if n.eq_ignore_ascii_case(name) => {
                    let inner_items = solid(values);
                    if self.run(inner, &inner_items, 0).contains(&inner_items.len()) {
                        vec![pos + 1]
                    } else {
                        Vec::new()
                    }
                }
                _ => Vec::new(),
            },
            Node::Brackets(inner) => match items.get(pos) {
                Some(CV::Block { open: '[', values }) => {
                    let inner_items = solid(values);
                    if self.run(inner, &inner_items, 0).contains(&inner_items.len()) {
                        vec![pos + 1]
                    } else {
                        Vec::new()
                    }
                }
                _ => Vec::new(),
            },
            Node::Seq(list) => {
                let mut at = vec![pos];
                for n in list {
                    let mut next = Vec::new();
                    for p in at {
                        for e in self.run(n, items, p) {
                            if !next.contains(&e) {
                                next.push(e);
                            }
                        }
                    }
                    if next.is_empty() {
                        return next;
                    }
                    at = next;
                }
                at
            }
            Node::OneOf(list) => {
                let mut out = Vec::new();
                for n in list {
                    for e in self.run(n, items, pos) {
                        if !out.contains(&e) {
                            out.push(e);
                        }
                    }
                }
                // CSS Values 4 §2.2: a `<length> | <percentage>` production
                // also accepts mixed `<length-percentage>` math expressions
                // such as `calc(50% + 60px)`.
                if out.is_empty() {
                    let len = list.iter().find_map(|n| match n {
                        Node::Type(t, r) if t == "length" => Some(*r),
                        _ => None,
                    });
                    let pct = list.iter().find_map(|n| match n {
                        Node::Type(t, r) if t == "percentage" => Some(*r),
                        _ => None,
                    });
                    if let (Some(lr), Some(pr)) = (len, pct) {
                        let range = if lr == pr { lr } else { None };
                        for e in self.typed("length-percentage", range, items, pos) {
                            if !out.contains(&e) {
                                out.push(e);
                            }
                        }
                    }
                    let ang = list.iter().find_map(|n| match n {
                        Node::Type(t, r) if t == "angle" => Some(*r),
                        _ => None,
                    });
                    if let (Some(ar), Some(pr)) = (ang, pct) {
                        let range = if ar == pr { ar } else { None };
                        for e in self.typed("angle-percentage", range, items, pos) {
                            if !out.contains(&e) {
                                out.push(e);
                            }
                        }
                    }
                }
                out
            }
            Node::AllOf(list) | Node::AnyOf(list) => {
                let all = matches!(node, Node::AllOf(_));
                let full: u64 = if list.len() >= 64 { u64::MAX } else { (1u64 << list.len()) - 1 };
                let mut out = Vec::new();
                let mut seen = HashSet::new();
                let mut stack = vec![(0u64, pos)];
                while let Some((used, at)) = stack.pop() {
                    if !seen.insert((used, at)) {
                        continue;
                    }
                    if (all && used == full) || (!all && used != 0) {
                        if !out.contains(&at) {
                            out.push(at);
                        }
                    }
                    for (i, n) in list.iter().enumerate() {
                        if used & (1 << i) != 0 {
                            continue;
                        }
                        for e in self.run(n, items, at) {
                            if e > at || matches!(n, Node::Repeat { min: 0, .. }) {
                                stack.push((used | (1 << i), e));
                            }
                        }
                    }
                }
                out
            }
            Node::Repeat { node, min, max, comma } => {
                let mut out = Vec::new();
                if *min == 0 {
                    out.push(pos);
                }
                let mut frontier = vec![pos];
                let mut count = 0;
                let mut seen = HashSet::new();
                while !frontier.is_empty() && count < *max {
                    count += 1;
                    let mut next = Vec::new();
                    for p in frontier {
                        let start = if *comma && count > 1 {
                            match items.get(p) {
                                Some(CV::Token(Token::Comma)) => p + 1,
                                _ => continue,
                            }
                        } else {
                            p
                        };
                        for e in self.run(node, items, start) {
                            // A repetition that consumes nothing stops there.
                            if e == p && count > *min {
                                continue;
                            }
                            if seen.insert((e, count.min(*min))) {
                                next.push(e);
                            }
                        }
                    }
                    if count >= *min {
                        for &e in &next {
                            if !out.contains(&e) {
                                out.push(e);
                            }
                        }
                    }
                    frontier = next;
                }
                out
            }
        }
    }

    fn typed(&mut self, name: &str, range: Option<(f64, f64)>, items: &[CV], pos: usize) -> Vec<usize> {
        let one = |ok: bool| if ok { vec![pos + 1] } else { Vec::new() };
        if !primitive(name) {
            let Some(Compiled::Node(g)) = grammar_of(name) else { return Vec::new() };
            return self.run(g, items, pos);
        }
        // Everything else matches one component value, or (the open-ended
        // ones) any run of them.
        if matches!(name, "declaration-value" | "any-value") {
            return (pos + 1..=items.len()).collect();
        }
        let Some(v) = items.get(pos) else { return Vec::new() };
        let in_range = |x: f32| range.is_none_or(|(lo, hi)| (x as f64) >= lo && (x as f64) <= hi);
        let math = matches!(v, CV::Function { name, .. } if is_math(name));
        let math_ok = |kind: &str| math && math_matches_type(v, kind);
        match name {
            "length" => one(math_ok("length") || matches!(v, CV::Token(Token::Dimension(n, u)) if is_length_unit(u) && in_range(*n)) || is_zero(v)),
            "percentage" => one(math_ok("percentage") || matches!(v, CV::Token(Token::Percentage(n)) if in_range(*n))),
            "length-percentage" => one(
                math_ok("length-percentage") || matches!(v, CV::Token(Token::Dimension(n, u)) if is_length_unit(u) && in_range(*n))
                    || matches!(v, CV::Token(Token::Percentage(n)) if in_range(*n))
                    || is_zero(v),
            ),
            "number" => one(math_ok("number") || matches!(v, CV::Token(Token::Number(n, _)) if in_range(*n))),
            "integer" => one(math_ok("number") || matches!(v, CV::Token(Token::Number(n, true)) if in_range(*n))),
            "zero" => one(is_zero(v)),
            "angle" => one(
                math_ok("angle")
                    || (matches!(v, CV::Token(Token::Dimension(_, u)) if ["deg", "grad", "rad", "turn"].iter().any(|x| u.eq_ignore_ascii_case(x)))
                        && crate::values::parse_angle(v).is_some_and(in_range))
                    || (range.is_none() && is_zero(v)),
            ),
            "angle-percentage" => one(
                math_ok("angle-percentage")
                    || (matches!(v, CV::Token(Token::Dimension(_, u)) if ["deg", "grad", "rad", "turn"].iter().any(|x| u.eq_ignore_ascii_case(x)))
                        && crate::values::parse_angle(v).is_some_and(in_range))
                    || matches!(v, CV::Token(Token::Percentage(n)) if in_range(*n))
                    || (range.is_none() && is_zero(v)),
            ),
            "time" => one(math_ok("time") || matches!(v, CV::Token(Token::Dimension(n, u)) if ["s", "ms"].iter().any(|x| u.eq_ignore_ascii_case(x)) && in_range(*n))),
            "frequency" => one(math_ok("frequency") || matches!(v, CV::Token(Token::Dimension(_, u)) if ["hz", "khz"].iter().any(|x| u.eq_ignore_ascii_case(x)))),
            "resolution" => one(math_ok("resolution") || matches!(v, CV::Token(Token::Dimension(n, u)) if *n >= 0.0 && ["dpi", "dpcm", "dppx", "x"].iter().any(|x| u.eq_ignore_ascii_case(x)))),
            "flex" => one(matches!(v, CV::Token(Token::Dimension(n, u)) if u.eq_ignore_ascii_case("fr") && *n >= 0.0)),
            "dimension" => one(matches!(v, CV::Token(Token::Dimension(..)))),
            "string" | "string-token" => one(matches!(v, CV::Token(Token::Str(_)))),
            "url" => one(matches!(v, CV::Token(Token::Url(_))) || matches!(v, CV::Function { name, .. } if name.eq_ignore_ascii_case("url") || name.eq_ignore_ascii_case("src"))),
            "ident" | "ident-token" => one(matches!(v, CV::Token(Token::Ident(_)))),
            "id-selector" => one(matches!(v, CV::Token(Token::Hash(_, true)))),
            "custom-ident" => one(matches!(v, CV::Token(Token::Ident(i)) if !is_wide_keyword(i) && !i.eq_ignore_ascii_case("default"))),
            // A <custom-ident> other than `none` (view-transition-class).
            "custom-ident-not-none" => one(matches!(v, CV::Token(Token::Ident(i)) if !is_wide_keyword(i) && !["default", "none"].iter().any(|k| i.eq_ignore_ascii_case(k)))),
            // A grid line's name: a <custom-ident> other than `span` and `auto`.
            "grid-ident" => one(matches!(v, CV::Token(Token::Ident(i)) if !is_wide_keyword(i) && !["default", "span", "auto"].iter().any(|k| i.eq_ignore_ascii_case(k)))),
            "dashed-ident" | "custom-property-name" => one(matches!(v, CV::Token(Token::Ident(i)) if i.starts_with("--"))),
            "palette-identifier" => one(
                matches!(v, CV::Token(Token::Ident(i)) if i.starts_with("--"))
                    || matches!(v, CV::Function { name, values } if name.eq_ignore_ascii_case("palette-mix") && parse_palette_mix_canonical(values, None).is_some()),
            ),
            "hex-color" => one(matches!(v, CV::Token(Token::Hash(h, _)) if matches!(h.len(), 3 | 4 | 6 | 8) && h.chars().all(|c| c.is_ascii_hexdigit()))),
            "color" => one(crate::values::parse_color(std::slice::from_ref(v)).is_some() || newer_color_syntax(v)),
            "image" => {
                if self.typed("url", None, items, pos).contains(&(pos + 1)) {
                    return vec![pos + 1];
                }
                if let CV::Function { name, values } = v {
                    let low = name.to_ascii_lowercase();
                    if is_image_function(&low) {
                        if matches!(
                            low.as_str(),
                            "linear-gradient"
                                | "repeating-linear-gradient"
                                | "radial-gradient"
                                | "repeating-radial-gradient"
                                | "conic-gradient"
                                | "repeating-conic-gradient"
                        ) {
                            let sym = format!("{low}()");
                            if !self.typed(&sym, None, items, pos).contains(&(pos + 1)) {
                                return Vec::new();
                            }
                            return vec![pos + 1];
                        }
                        if low == "image-set" || low == "-webkit-image-set" {
                            if !self.valid_image_set(values, false) {
                                return Vec::new();
                            }
                        }
                        if low == "image" {
                            if !self.valid_image_fn(values) {
                                return Vec::new();
                            }
                        }
                        return vec![pos + 1];
                    }
                    if name.eq_ignore_ascii_case("light-dark") {
                        let args: Vec<Vec<CV>> = values.split(|x| *x == CV::Token(Token::Comma)).map(solid).collect();
                        if args.len() == 2 && args.iter().all(|a| {
                            a.len() == 1 && (matches!(a[0], CV::Token(Token::Ident(ref i)) if i.eq_ignore_ascii_case("none"))
                                || self.typed("image", None, a, 0).contains(&1))
                        }) {
                            return vec![pos + 1];
                        }
                    }
                }
                Vec::new()
            }
            // CSS UI 4 §7.1: `cursor` only accepts URL / image-set(URL) / light-dark(cursor-image), not generated gradients.
            "cursor-image" => {
                if self.typed("url", None, items, pos).contains(&(pos + 1)) {
                    return vec![pos + 1];
                }
                if let CV::Function { name, values } = v {
                    let low = name.to_ascii_lowercase();
                    if low == "image-set" || low == "-webkit-image-set" {
                        if self.valid_image_set(values, true) {
                            return vec![pos + 1];
                        }
                    } else if low == "light-dark" {
                        let args: Vec<Vec<CV>> = values.split(|x| *x == CV::Token(Token::Comma)).map(solid).collect();
                        if args.len() == 2 && args.iter().all(|a| a.len() == 1 && self.typed("cursor-image", None, a, 0).contains(&1)) {
                            return vec![pos + 1];
                        }
                    }
                }
                Vec::new()
            }
            "top" | "right" | "bottom" | "left" => one(matches!(v, CV::Token(Token::Ident(i)) if i.eq_ignore_ascii_case("auto")) || self.typed("length", None, items, pos).contains(&(pos + 1))),
            "x" | "y" => one(matches!(v, CV::Token(Token::Number(..)))),
            "counter-style" => one(match v {
                CV::Token(Token::Ident(id)) => {
                    id.eq_ignore_ascii_case("none") || crate::counter_style::is_valid_counter_style_name(id)
                }
                CV::Function { name, .. } if name.eq_ignore_ascii_case("symbols") => {
                    crate::counter_style::parse_symbols_fn(v).is_some()
                }
                _ => false,
            }),
            _ => Vec::new(),
        }
    }

    /// Validate `image( [ <image-tags>? [ <image-src> , ]* [ <image-src> | <color> ] ] )` (CSS Images 4 §2.3).
    fn valid_image_fn(&mut self, values: &[CV]) -> bool {
        let parts: Vec<Vec<CV>> = values.split(|x| *x == CV::Token(Token::Comma)).map(solid).collect();
        if parts.is_empty() {
            return false;
        }
        let last = parts.len() - 1;
        for (idx, part) in parts.iter().enumerate() {
            let mut slice = part.as_slice();
            if idx == 0
                && slice.len() > 1
                && matches!(&slice[0], CV::Token(Token::Ident(w)) if matches!(w.to_ascii_lowercase().as_str(), "ltr" | "rtl" | "bidi"))
            {
                slice = &slice[1..];
            }
            if slice.len() != 1 {
                return false;
            }
            let item = &slice[0];
            let is_src = matches!(item, CV::Token(Token::Str(_)))
                || self.typed("url", None, slice, 0).contains(&1);
            if is_src {
                continue;
            }
            if idx == last && self.typed("color", None, slice, 0).contains(&1) {
                continue;
            }
            return false;
        }
        true
    }

    /// Validate `image-set( <image-set-option># )` (CSS Images 4 §2.2).
    fn valid_image_set(&mut self, values: &[CV], cursor_only: bool) -> bool {
        fn has_nested_image_set(v: &CV) -> bool {
            match v {
                CV::Function { name, values } => {
                    name.eq_ignore_ascii_case("image-set")
                        || name.eq_ignore_ascii_case("-webkit-image-set")
                        || values.iter().any(has_nested_image_set)
                }
                CV::Block { values, .. } => values.iter().any(has_nested_image_set),
                _ => false,
            }
        }
        let opts: Vec<Vec<CV>> = values.split(|x| *x == CV::Token(Token::Comma)).map(solid).collect();
        if opts.is_empty() {
            return false;
        }
        for o in &opts {
            let Some(first) = o.first() else { return false };
            if has_nested_image_set(first) {
                return false;
            }
            let first_ok = matches!(first, CV::Token(Token::Str(_)))
                || if cursor_only {
                    self.typed("url", None, std::slice::from_ref(first), 0).contains(&1)
                } else {
                    self.typed("image", None, std::slice::from_ref(first), 0).contains(&1)
                };
            if !first_ok {
                return false;
            }
            let mut has_res = false;
            let mut has_type = false;
            for item in &o[1..] {
                if let CV::Function { name, values: tvals } = item {
                    if name.eq_ignore_ascii_case("type") {
                        if has_type {
                            return false;
                        }
                        let t_items = solid(tvals);
                        if !matches!(t_items.as_slice(), [CV::Token(Token::Str(_))]) {
                            return false;
                        }
                        has_type = true;
                        continue;
                    }
                }
                if !has_res && self.typed("resolution", None, std::slice::from_ref(item), 0).contains(&1) {
                    has_res = true;
                } else {
                    return false;
                }
            }
        }
        true
    }
}

fn valid_border_shape(items: &[CV]) -> bool {
    if items.is_empty() {
        return false;
    }
    if let [CV::Token(Token::Ident(k))] = items {
        return k.eq_ignore_ascii_case("none");
    }
    let is_box = |cv: &CV| {
        matches!(cv, CV::Token(Token::Ident(k)) if matches!(
            k.to_ascii_lowercase().as_str(),
            "content-box" | "padding-box" | "border-box" | "margin-box"
                | "fill-box" | "stroke-box" | "view-box" | "half-border-box"
        ))
    };
    let is_shape = |cv: &CV| match cv {
        CV::Function { name, values } => {
            let n = name.to_ascii_lowercase();
            if n == "shape" {
                crate::shape::parse_shape_fn(values, &crate::values::NO_CTX).is_some()
            } else if matches!(n.as_str(), "circle" | "ellipse" | "inset" | "polygon" | "path" | "rect" | "xywh") {
                valid("clip-path", std::slice::from_ref(cv))
            } else {
                false
            }
        }
        _ => false,
    };
    let mut i = 0;
    let mut shapes = 0;
    while i < items.len() {
        if shapes >= 2 || !is_shape(&items[i]) {
            return false;
        }
        shapes += 1;
        i += 1;
        if i < items.len() && is_box(&items[i]) {
            i += 1;
        }
    }
    shapes >= 1
}

/// Validate `object-view-box: none | <basic-shape-rect>` (CSS Images 5 §4.5).
/// `<basic-shape-rect>` is `inset()`, `rect()`, or `xywh()`, with no `round` border-radius clause.
fn valid_object_view_box(items: &[CV]) -> bool {
    let [only] = items else { return false };
    if matches!(only, CV::Token(Token::Ident(k)) if k.eq_ignore_ascii_case("none")) {
        return true;
    }
    let CV::Function { name, values } = only else { return false };
    let args = solid(values);
    let mut m = Matcher::default();
    let is_lp = |m: &mut Matcher, v: &CV| m.typed("length-percentage", None, std::slice::from_ref(v), 0).contains(&1);
    let is_nonneg_lp = |m: &mut Matcher, v: &CV| m.typed("length-percentage", Some((0.0, f64::INFINITY)), std::slice::from_ref(v), 0).contains(&1);
    match name.to_ascii_lowercase().as_str() {
        "inset" => (1..=4).contains(&args.len()) && args.iter().all(|a| is_lp(&mut m, a)),
        "rect" => {
            args.len() == 4
                && args.iter().all(|a| {
                    matches!(a, CV::Token(Token::Ident(k)) if k.eq_ignore_ascii_case("auto")) || is_lp(&mut m, a)
                })
        }
        "xywh" => {
            args.len() == 4
                && is_lp(&mut m, &args[0])
                && is_lp(&mut m, &args[1])
                && is_nonneg_lp(&mut m, &args[2])
                && is_nonneg_lp(&mut m, &args[3])
        }
        _ => false,
    }
}

/// Colour forms the style system cannot compute yet but are valid CSS
/// Color 5: relative colours (`rgb(from red r g b)`), `alpha()`,
/// `contrast-color()`. Checked only for their shape.
fn newer_color_syntax(v: &CV) -> bool {
    let CV::Function { name, values } = v else { return false };
    let n = name.to_ascii_lowercase();
    let first = values.iter().find(|v| !v.is_whitespace());
    let relative = first.is_some_and(|f| matches!(f, CV::Token(Token::Ident(i)) if i.eq_ignore_ascii_case("from")));
    match n.as_str() {
        "alpha" => relative && if crate::values::contains_tree_counting(values) {
            crate::values::with_sibling_pos(1, 1, || crate::color::parse_rich(v, crate::values::Color::BLACK).is_some())
        } else {
            crate::color::parse_rich(v, crate::values::Color::BLACK).is_some()
        },
        // contrast-color( <color> ) (CSS Color 5 §5).
        "contrast-color" => match solid(values).as_slice() {
            [one] => crate::values::parse_color(std::slice::from_ref(one)).is_some() || newer_color_syntax(one) || is_system_color(one),
            _ => false,
        },
        // color-layers( [ <blend-mode> , ]? <color># ) (CSS Color 6).
        "color-layers" => crate::color::color_layers_parts(values).is_some_and(|parts| {
            parts.layers.iter().all(|layer| {
                crate::values::parse_color(std::slice::from_ref(*layer)).is_some()
                    || newer_color_syntax(layer)
                    || is_system_color(layer)
            })
        }),
        // A relative colour (or a colour using `sibling-index()`/`sibling-count()`)
        // is checked by resolving it: its channels must have the types their
        // keywords and the function allow.
        "rgb" | "rgba" | "hsl" | "hsla" | "hwb" | "lab" | "lch" | "oklab" | "oklch" | "color" => {
            if relative || crate::values::contains_tree_counting(values) {
                if crate::values::contains_tree_counting(values) {
                    crate::values::with_sibling_pos(1, 1, || crate::color::parse_rich(v, crate::values::Color::BLACK).is_some())
                } else {
                    crate::color::parse_rich(v, crate::values::Color::BLACK).is_some()
                }
            } else {
                false
            }
        }
        _ => false,
    }
}

/// A system colour keyword (CSS Color 4 §6.2).
fn is_system_color(v: &CV) -> bool {
    const NAMES: [&str; 19] = [
        "accentcolor", "accentcolortext", "activetext", "buttonborder", "buttonface", "buttontext", "canvas", "canvastext", "field", "fieldtext", "graytext", "highlight",
        "highlighttext", "linktext", "mark", "marktext", "selecteditem", "selecteditemtext", "visitedtext",
    ];
    v.ident().is_some_and(|i| NAMES.iter().any(|n| i.eq_ignore_ascii_case(n)))
}

fn is_zero(v: &CV) -> bool {
    matches!(v, CV::Token(Token::Number(n, _)) if *n == 0.0)
}

pub(crate) fn is_math_name(name: &str) -> bool {
    is_math(name)
}

fn is_math(name: &str) -> bool {
    [
        "calc", "min", "max", "clamp", "round", "mod", "rem", "sin", "cos", "tan", "asin", "acos", "atan", "atan2", "pow", "sqrt",
        "hypot", "log", "exp", "abs", "sign", "sibling-index", "sibling-count", "-webkit-calc",
    ]
    .iter()
    .any(|f| name.eq_ignore_ascii_case(f))
}

fn is_image_function(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    let n = n.strip_prefix("-webkit-").unwrap_or(&n);
    matches!(
        n,
        "linear-gradient" | "radial-gradient" | "conic-gradient" | "repeating-linear-gradient" | "repeating-radial-gradient"
            | "repeating-conic-gradient" | "image" | "image-set" | "cross-fade" | "element" | "paint" | "gradient"
    )
}

fn is_length_unit(u: &str) -> bool {
    const UNITS: &[&str] = &[
        "px", "em", "rem", "ex", "rex", "ch", "rch", "ic", "ric", "cap", "rcap", "lh", "rlh", "vw", "vh", "vi", "vb", "vmin", "vmax",
        "svw", "svh", "svi", "svb", "svmin", "svmax", "lvw", "lvh", "lvi", "lvb", "lvmin", "lvmax", "dvw", "dvh", "dvi", "dvb",
        "dvmin", "dvmax", "cqw", "cqh", "cqi", "cqb", "cqmin", "cqmax", "cm", "mm", "q", "in", "pt", "pc",
    ];
    UNITS.iter().any(|x| u.eq_ignore_ascii_case(x))
}

/// Whether `value` (whitespace removed) matches the value definition
/// `grammar` (`<length>+`, `<color>#`), for registered custom properties
/// (CSS Properties and Values API 1 §5).
pub(crate) fn matches_grammar(grammar: &str, value: &[CV]) -> bool {
    static CACHE: OnceLock<std::sync::Mutex<HashMap<String, Option<&'static Node>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let node = {
        let mut c = cache.lock().unwrap();
        *c.entry(grammar.to_string()).or_insert_with(|| Parser::new(grammar).parse().map(|n| &*Box::leak(Box::new(n))))
    };
    let Some(node) = node else { return false };
    let items = solid(value);
    !items.is_empty() && items.len() <= MAX_CHECKED && Matcher::default().run(node, &items, 0).contains(&items.len())
}

/// The computed value of one component value, as `computed()` gives it
/// item by item: colours resolved, lengths in px, math folded.
pub(crate) fn computed_one_color(v: &CV, ctx: &crate::values::Ctx, current: crate::values::Color, dark: bool) -> String {
    computed_one_color_accent(v, ctx, current, dark, None)
}

pub(crate) fn computed_one_color_accent(
    v: &CV,
    ctx: &crate::values::Ctx,
    current: crate::values::Color,
    dark: bool,
    accent: Option<crate::values::Color>,
) -> String {
    let cctx = crate::color::ColorCtx {
        ctx,
        current: crate::color::Rich::from_color(current),
        dark,
        accent: accent.map(crate::color::Rich::from_color),
    };
    computed_item(v, false, true, ctx, current, None, &cctx)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn ok(property: &str, value: &str) -> bool {
        let decls = slop_css::parser::parse_declarations(&format!("{property}: {value}"));
        decls.first().is_some_and(|d| valid(property, &d.value))
    }

    #[test]
    fn values_against_grammars() {
        assert!(ok("color", "red"));
        assert!(ok("color", "#abc"));
        assert!(!ok("color", "12px"));
        assert!(ok("margin", "1px auto 3% 0"));
        assert!(!ok("margin", "1px 2px 3px 4px 5px"));
        assert!(ok("padding-top", "0"));
        assert!(!ok("padding-top", "-1px"));
        assert!(!ok("border-top-width", "-1px"));
        assert!(ok("border-top-width", "thick"));
        assert!(ok("background-position", "left 10px top 20%"));
        assert!(ok("background-position", "center, 1px 2px"));
        assert!(!ok("background-attachment", "auto"));
        assert!(ok("background-attachment", "fixed, local"));
        assert!(ok("font", "italic bold 12px/30px Georgia, serif"));
        assert!(!ok("font", "bold"));
        assert!(ok("text-decoration", "underline wavy red"));
        assert!(ok("grid-template-columns", "[a] 1fr [b c] minmax(10px, 1fr)"));
        assert!(ok("width", "calc(100% - 10px)"));
        assert!(ok("width", "var(--x)"));
        assert!(ok("transition", "opacity 1s ease-in, color 2s"));
        assert!(ok("white-space", "inherit"));
        assert!(!ok("white-space", "inherit inherit"));
        assert!(!ok("no-such-property", "1px"));
        assert!(ok("--anything", "{ whatever }"));
        assert!(ok("box-shadow", "1px 2px 3px red inset, none") == false);
        assert!(ok("box-shadow", "1px 2px 3px red inset"));
        assert!(ok("transform", "translate(1px) skew(0)"));
        assert!(ok("transform", "translate(1px, 2%) rotate(45deg)"));
        assert!(!ok("transform", "translate(1px 2px)"));
    }

    #[test]
    fn the_data_parses() {
        // Most grammars compile; the rest are left unchecked, not wrong.
        let total = properties().count();
        let checked = properties().filter(|p| matches!(grammar_of(&format!("'{}'", p.name)), Some(Compiled::Node(_)))).count();
        assert!(total > 400 && checked * 10 > total * 8, "{checked} of {total} grammars compile");
    }
}

// ----- Specified values, serialized (CSSOM 6.7.2) -------------------------------------------

/// Properties whose bare `0` is a length, serialized `0px`.
const LENGTH_ZERO: &[&str] = &[
    "margin", "margin-top", "margin-right", "margin-bottom", "margin-left", "margin-block", "margin-block-start", "margin-block-end",
    "margin-inline", "margin-inline-start", "margin-inline-end", "padding", "padding-top", "padding-right", "padding-bottom",
    "padding-left", "padding-block", "padding-block-start", "padding-block-end", "padding-inline", "padding-inline-start",
    "padding-inline-end", "inset", "top", "right", "bottom", "left", "inset-block", "inset-inline", "inset-block-start",
    "inset-block-end", "inset-inline-start", "inset-inline-end", "width", "height", "min-width", "min-height", "max-width",
    "max-height", "block-size", "inline-size", "min-block-size", "min-inline-size", "max-block-size", "max-inline-size", "gap",
    "row-gap", "column-gap", "grid-gap", "grid-row-gap", "grid-column-gap", "border", "border-top", "border-right", "border-bottom",
    "border-left", "border-block", "border-inline", "border-block-start", "border-block-end", "border-inline-start", "border-inline-end",
    "border-width", "border-top-width", "border-right-width", "border-bottom-width", "border-left-width",
    "border-block-width", "border-block-start-width", "border-block-end-width",
    "border-inline-width", "border-inline-start-width", "border-inline-end-width",
    "border-radius", "border-top-left-radius", "border-top-right-radius", "border-bottom-right-radius", "border-bottom-left-radius",
    "border-start-start-radius", "border-start-end-radius", "border-end-start-radius", "border-end-end-radius",
    "border-top-radius", "border-right-radius", "border-bottom-radius", "border-left-radius",
    "border-block-start-radius", "border-block-end-radius", "border-inline-start-radius", "border-inline-end-radius",
    "outline", "outline-width", "outline-offset",
    "size", "min-size", "max-size",
    "text-indent", "letter-spacing", "word-spacing", "column-width", "column-height", "column-rule-width", "flex-basis", "perspective",
    "scroll-margin", "scroll-margin-top", "scroll-margin-right", "scroll-margin-bottom", "scroll-margin-left",
    "scroll-margin-block", "scroll-margin-block-start", "scroll-margin-block-end", "scroll-margin-inline", "scroll-margin-inline-start", "scroll-margin-inline-end",
    "scroll-padding", "scroll-padding-top", "scroll-padding-right", "scroll-padding-bottom", "scroll-padding-left",
    "scroll-padding-block", "scroll-padding-block-start", "scroll-padding-block-end", "scroll-padding-inline", "scroll-padding-inline-start", "scroll-padding-inline-end",
    "shape-margin", "shape-outside", "offset-distance", "text-underline-offset", "text-decoration-thickness",
    "border-spacing", "background-position", "background-position-x", "background-position-y", "background-size",
    "object-position", "transform-origin", "perspective-origin", "translate", "vertical-align", "mask-position", "mask-size",
    "box-shadow", "text-shadow", "background", "mask",
    "cx", "cy", "x", "y", "r", "rx", "ry",
];

/// Properties whose lengths can't be negative.
const NON_NEGATIVE: &[&str] = &[
    "width", "height", "min-width", "min-height", "max-width", "max-height", "block-size", "inline-size", "min-block-size",
    "min-inline-size", "max-block-size", "max-inline-size", "padding", "padding-top", "padding-right", "padding-bottom", "padding-left",
    "padding-block", "padding-block-start", "padding-block-end", "padding-inline", "padding-inline-start", "padding-inline-end", "row-gap", "column-gap",
    "flex-basis", "outline-width", "column-width", "column-height", "column-rule-width", "border-width", "border-top-width", "border-right-width",
    "border-bottom-width", "border-left-width", "border-block-width", "border-block-start-width", "border-block-end-width",
    "border-inline-width", "border-inline-start-width", "border-inline-end-width",
    "border-radius", "border-top-left-radius", "border-top-right-radius", "border-bottom-right-radius", "border-bottom-left-radius",
    "border-start-start-radius", "border-start-end-radius", "border-end-start-radius", "border-end-end-radius",
    "border-top-radius", "border-right-radius", "border-bottom-radius", "border-left-radius",
    "border-block-start-radius", "border-block-end-radius", "border-inline-start-radius", "border-inline-end-radius",
    "shape-margin", "perspective", "tab-size", "hyphenate-limit-lines",
    "mask-size", "background-size",
    "scroll-padding", "scroll-padding-top", "scroll-padding-right", "scroll-padding-bottom", "scroll-padding-left",
    "scroll-padding-block", "scroll-padding-block-start", "scroll-padding-block-end",
    "scroll-padding-inline", "scroll-padding-inline-start", "scroll-padding-inline-end",
    "border-image-slice", "border-image-width", "border-image-outset",
    "mask-border-slice", "mask-border-width", "mask-border-outset",
];

/// Two-value shorthands whose second value repeats the first when equal.
const PAIRS: &[&str] = &[
    "gap", "grid-gap", "place-items", "place-content", "place-self", "overflow", "overscroll-behavior", "border-spacing",
    "margin-block", "margin-inline", "padding-block", "padding-inline", "inset-block", "inset-inline", "scroll-margin-block",
    "scroll-margin-inline", "scroll-padding-block", "scroll-padding-inline", "contain-intrinsic-size", "scroll-snap-align",
    "border-block-width", "border-inline-width", "border-block-style", "border-inline-style", "border-block-color", "border-inline-color",
    "border-image-repeat", "mask-border-repeat", "size", "min-size", "max-size",
];

/// Four-side shorthands, shortened the way they are written.
const SIDES4: &[&str] = &[
    "margin", "padding", "inset", "border-width", "border-style", "border-color", "scroll-margin", "scroll-padding",
    "border-image-width", "border-image-outset", "mask-border-width", "mask-border-outset",
];

/// The canonical text of a valid declared value: colours as `rgb()`,
/// `0` lengths as `0px`, numbers without needless digits, shorthands
/// without repeated values. `None` when the value is left as written
/// (custom properties, `var()`, invalid values).
pub fn canonical(property: &str, value: &[CV]) -> Option<String> {
    if let Some(r) = crate::anchor::canonical(property, value, false) {
        return r;
    }
    if crate::gaps::is_gap_property(property) && !solid(value).iter().any(has_substitution) {
        if let Some(r) = crate::gaps::canonical(property, value) {
            return r;
        }
    }
    if let Some(r) = crate::corner_shape::canonical(property, value) {
        return r;
    }
    if property == "transition" && !is_global_value(value) && valid(property, value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            if let Some(s) = canonical_transition(value, false) {
                return Some(s);
            }
        }
    }
    if property == "transition-property" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_transition_property_canonical(value);
        }
    }
    if matches!(property, "transition-timing-function" | "animation-timing-function") && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_timing_function_canonical(value, None);
        }
    }
    if property == "animation" && !is_global_value(value) && valid(property, value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            if let Some(s) = canonical_animation(value, false) {
                return Some(s);
            }
        }
    }
    if property == "animation-name" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_animation_name_canonical(value);
        }
    }
    if property == "animation-composition" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_animation_composition_canonical(value);
        }
    }
    if matches!(property, "animation-range-start" | "animation-range-end") && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_animation_range_longhand_canonical(value, property == "animation-range-end", None);
        }
    }
    if property == "animation-range" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_animation_range_shorthand_canonical(value, None);
        }
    }
    if property == "display" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return crate::parse_display_canonical(value).map(str::to_string);
        }
    }
    if property == "contain" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_contain_canonical(value, false);
        }
    }
    if property == "aspect-ratio" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_aspect_ratio_canonical(value);
        }
    }
    if matches!(
        property,
        "contain-intrinsic-size"
            | "contain-intrinsic-width"
            | "contain-intrinsic-height"
            | "contain-intrinsic-inline-size"
            | "contain-intrinsic-block-size"
    ) && !is_global_value(value)
    {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            if let Some(s) = parse_contain_intrinsic_canonical(property, value, None) {
                return Some(s);
            }
        }
    }
    if property == "will-change" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_will_change_canonical(value);
        }
    }
    if property == "container-name" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_container_name_canonical(value);
        }
    }
    if property == "container-type" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_container_type_canonical(value);
        }
    }
    if property == "view-transition-name" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_view_transition_name_canonical(value);
        }
    }
    if property == "view-transition-class" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_view_transition_class_canonical(value);
        }
    }
    if property == "view-transition-group" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_view_transition_group_canonical(value);
        }
    }
    if property == "container" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_container_canonical(value);
        }
    }
    if property == "text-box-edge" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_text_box_edge_canonical(value);
        }
    }
    if property == "text-box" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_text_box_canonical(value);
        }
    }
    if property == "ruby-overhang" && !is_global_value(value) {
        let items = solid(value);
        if items.len() == 1 && !items.iter().any(has_substitution) {
            if let Some(k) = items[0].ident() {
                return match k.to_ascii_lowercase().as_str() {
                    "auto" => Some("auto".into()),
                    "spaces" | "none" => Some("spaces".into()),
                    _ => None,
                };
            }
            return None;
        }
    }
    if property == "ruby-position" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            let mut alt = false;
            let mut pos: Option<&str> = None;
            let mut ic = false;
            for v in &items {
                let k = v.ident()?.to_ascii_lowercase();
                match k.as_str() {
                    "alternate" => {
                        if alt || ic { return None; }
                        alt = true;
                    }
                    "over" => {
                        if pos.is_some() || ic { return None; }
                        pos = Some("over");
                    }
                    "under" => {
                        if pos.is_some() || ic { return None; }
                        pos = Some("under");
                    }
                    "inter-character" => {
                        if items.len() != 1 { return None; }
                        ic = true;
                    }
                    _ => return None,
                }
            }
            if ic {
                return Some("inter-character".into());
            }
            return match (alt, pos) {
                (true, None) | (true, Some("over")) => Some("alternate".into()),
                (true, Some("under")) => Some("alternate under".into()),
                (false, Some("over")) => Some("over".into()),
                (false, Some("under")) => Some("under".into()),
                _ => None,
            };
        }
    }
    if property == "margin-trim" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            if items.len() == 1 {
                let k = items[0].ident()?.to_ascii_lowercase();
                return match k.as_str() {
                    "none" => Some("none".into()),
                    "block" => Some("block".into()),
                    "block-start" => Some("block-start".into()),
                    "block-end" => Some("block-end".into()),
                    _ => None,
                };
            }
            if items.len() == 2 {
                let a = items[0].ident()?.to_ascii_lowercase();
                let b = items[1].ident()?.to_ascii_lowercase();
                if (a == "block-start" && b == "block-end") || (a == "block-end" && b == "block-start") {
                    return Some("block".into());
                }
            }
            return None;
        }
    }
    if property == "block-step-size" && !is_global_value(value) {
        let items = solid(value);
        if items.len() == 1 && !items.iter().any(has_substitution) {
            if let Some(k) = items[0].ident() {
                return if k.eq_ignore_ascii_case("none") { Some("none".into()) } else { None };
            }
            if valid("block-step-size", value) {
                return Some(serialize(&items[0], true));
            }
            return None;
        }
    }
    if property == "block-step" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            let mut size: Option<String> = None;
            let mut insert: Option<&str> = None;
            let mut align: Option<&str> = None;
            let mut round: Option<&str> = None;
            for v in &items {
                if let Some(k) = v.ident() {
                    match k.to_ascii_lowercase().as_str() {
                        "none" => {
                            if size.is_some() { return None; }
                            size = Some("none".into());
                        }
                        "margin-box" => {
                            if insert.is_some() { return None; }
                            insert = Some("margin-box");
                        }
                        "padding-box" => {
                            if insert.is_some() { return None; }
                            insert = Some("padding-box");
                        }
                        "content-box" => {
                            if insert.is_some() { return None; }
                            insert = Some("content-box");
                        }
                        "auto" => {
                            if align.is_some() { return None; }
                            align = Some("auto");
                        }
                        "center" => {
                            if align.is_some() { return None; }
                            align = Some("center");
                        }
                        "start" => {
                            if align.is_some() { return None; }
                            align = Some("start");
                        }
                        "end" => {
                            if align.is_some() { return None; }
                            align = Some("end");
                        }
                        "up" => {
                            if round.is_some() { return None; }
                            round = Some("up");
                        }
                        "down" => {
                            if round.is_some() { return None; }
                            round = Some("down");
                        }
                        "nearest" => {
                            if round.is_some() { return None; }
                            round = Some("nearest");
                        }
                        _ => return None,
                    }
                } else if valid("block-step-size", std::slice::from_ref(v)) {
                    if size.is_some() { return None; }
                    size = Some(serialize(v, true));
                } else {
                    return None;
                }
            }
            let mut parts: Vec<String> = Vec::new();
            if let Some(s) = size.as_deref() {
                if s != "none" {
                    parts.push(s.to_string());
                }
            }
            if let Some(ins) = insert {
                if ins != "margin-box" {
                    parts.push(ins.to_string());
                }
            }
            if let Some(al) = align {
                if al != "auto" {
                    parts.push(al.to_string());
                }
            }
            if let Some(rd) = round {
                if rd != "up" {
                    parts.push(rd.to_string());
                }
            }
            return Some(if parts.is_empty() { "none".into() } else { parts.join(" ") });
        }
    }
    if matches!(property, "counter-reset" | "counter-increment" | "counter-set") && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_counter_prop_canonical(property, value, None);
        }
    }
    if property == "font-palette" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_font_palette_canonical(value, None);
        }
    }
    if matches!(property, "filter" | "backdrop-filter" | "-webkit-backdrop-filter") && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_filter_canonical(value, None);
        }
    }
    if property == "border-image" && valid(property, value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) && !is_global_value(value) {
            if let Some(expanded) = crate::border_image::expand_shorthand(value) {
                let names = ["border-image-source", "border-image-slice", "border-image-width", "border-image-outset", "border-image-repeat"];
                let defaults = ["none", "100%", "1", "0", "stretch"];
                let mut vals = Vec::with_capacity(5);
                for (i, (name, v)) in names.iter().zip(expanded.iter()).enumerate() {
                    let is_init = solid(v).len() == 1 && solid(v)[0].ident().is_some_and(|w| w.eq_ignore_ascii_case("initial"));
                    let s = if is_init {
                        defaults[i].to_string()
                    } else {
                        canonical(name, v).unwrap_or_else(|| solid(v).iter().map(serialize_raw).collect::<Vec<_>>().join(" "))
                    };
                    vals.push(s);
                }
                return Some(format!("{} {} / {} / {} {}", vals[0], vals[1], vals[2], vals[3], vals[4]));
            }
        }
    }
    if property == "flex" && valid(property, value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) && !is_global_value(value) {
            let mut out = Vec::new();
            crate::props::expand("flex", value, &mut out);
            if out.len() == 3 {
                let mut parts = Vec::with_capacity(3);
                for (name, val) in out {
                    let s = canonical(name, &val).unwrap_or_else(|| solid(&val).iter().map(serialize_raw).collect::<Vec<_>>().join(" "));
                    parts.push(s);
                }
                return Some(parts.join(" "));
            }
        }
    }
    if matches!(property, "place-content" | "place-items" | "place-self") && valid(property, value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) && !is_global_value(value) {
            let mut out = Vec::new();
            crate::props::expand(property, value, &mut out);
            if out.len() == 2 {
                let mut parts = Vec::with_capacity(2);
                for (name, val) in out {
                    let s = canonical(name, &val).unwrap_or_else(|| solid(&val).iter().map(serialize_raw).collect::<Vec<_>>().join(" "));
                    parts.push(s);
                }
                return Some(if parts[0] == parts[1] {
                    parts.swap_remove(0)
                } else {
                    format!("{} {}", parts[0], parts[1])
                });
            }
        }
    }
    if property == "max-lines" && !is_global_value(value) && valid(property, value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            let mut num: Option<String> = None;
            let mut has_auto = false;
            for v in &items {
                if v.ident().is_some_and(|w| w.eq_ignore_ascii_case("auto")) {
                    has_auto = true;
                } else {
                    num = Some(serialize(v, false));
                }
            }
            return Some(match (num, has_auto) {
                (Some(n), true) => format!("{n} auto"),
                (Some(n), false) => n,
                (None, true) => "auto".into(),
                (None, false) => return None,
            });
        }
    }
    if property == "line-clamp" && !is_global_value(value) && valid(property, value) {
        let mut items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            if items.len() == 1 && items[0].ident().is_some_and(|w| w.eq_ignore_ascii_case("none")) {
                return Some("none".into());
            }
            let legacy = items.last().is_some_and(|v| v.ident().is_some_and(|w| w.eq_ignore_ascii_case("-webkit-legacy")));
            if legacy {
                items.pop();
            }
            let mut num: Option<String> = None;
            let mut has_auto = false;
            let mut ellipsis: Option<String> = None;
            for v in &items {
                if v.ident().is_some_and(|w| w.eq_ignore_ascii_case("auto")) {
                    has_auto = true;
                } else if v.ident().is_some_and(|w| w.eq_ignore_ascii_case("no-ellipsis")) {
                    ellipsis = Some("no-ellipsis".into());
                } else if v.ident().is_some_and(|w| w.eq_ignore_ascii_case("ellipsis")) {
                    ellipsis = Some("ellipsis".into());
                } else if matches!(v, CV::Token(Token::Str(_))) {
                    ellipsis = Some(serialize(v, false));
                } else {
                    num = Some(serialize(v, false));
                }
            }
            let mut parts: Vec<String> = Vec::new();
            match (num, has_auto) {
                (Some(n), true) => {
                    parts.push(n);
                    parts.push("auto".into());
                }
                (Some(n), false) => parts.push(n),
                (None, _) => {
                    if ellipsis.as_deref() != Some("no-ellipsis") {
                        parts.push("auto".into());
                    }
                }
            }
            match ellipsis.as_deref() {
                Some("no-ellipsis") => parts.push("no-ellipsis".into()),
                Some("ellipsis") | None => {}
                Some(s) => parts.push(s.to_string()),
            }
            if legacy {
                parts.push("-webkit-legacy".into());
            }
            return Some(parts.join(" "));
        }
    }
    let value = percentages_as_numbers(property, value);
    let text = canonical_with(property, &value, &serialize);
    // `paint-order` leaves out the layers that follow in their usual order (SVG 2 §13.6).
    if property == "paint-order" {
        return text.map(|t| crate::svgprops::paint_order(&t));
    }
    if matches!(
        property,
        "background-image" | "mask-image" | "background" | "mask" | "-webkit-mask" | "border-image-source" | "border-image"
    ) {
        return text.map(|t| canonicalize_gradients_in_text(&t, false));
    }
    text
}

/// `opacity: 50%` and `scale: 150%` serialize as numbers (CSS Color 4
/// §15.1, Transforms 2 §5.1), as do the percentages of `scale()` and its
/// relatives in a transform list.
fn percentages_as_numbers(property: &str, value: &[CV]) -> Vec<CV> {
    const NUMBER_PROPS: [&str; 7] = ["opacity", "fill-opacity", "stroke-opacity", "flood-opacity", "stop-opacity", "scale", "shape-image-threshold"];
    fn convert(v: &CV) -> CV {
        match v {
            CV::Token(Token::Percentage(n)) => CV::Token(Token::Number(n / 100.0, false)),
            other => other.clone(),
        }
    }
    fn walk(v: &CV) -> CV {
        match v {
            CV::Function { name, values } if ["scale", "scalex", "scaley", "scalez", "scale3d"].iter().any(|f| name.eq_ignore_ascii_case(f)) => {
                CV::Function { name: name.clone(), values: values.iter().map(convert).collect() }
            }
            other => other.clone(),
        }
    }
    if NUMBER_PROPS.contains(&property) {
        value.iter().map(convert).collect()
    } else if property == "transform" {
        value.iter().map(walk).collect()
    } else {
        value.to_vec()
    }
}

/// Keyword orders and omitted defaults of the specified values the specs
/// (and WPT) give a canonical form, over the serialized parts.
fn canonical_order(property: &str, parts: Vec<String>) -> Vec<String> {
    let order = |list: &[&str], mut parts: Vec<String>| {
        if parts.iter().all(|p| list.contains(&p.as_str())) {
            parts.sort_by_key(|p| list.iter().position(|k| *k == p).unwrap_or(usize::MAX));
        }
        parts
    };
    match property {
        "text-decoration-line" => order(&["none", "spelling-error", "grammar-error", "underline", "overline", "line-through", "blink"], parts),
        "text-decoration" => {
            let line_order = ["underline", "overline", "line-through", "blink", "spelling-error", "grammar-error"];
            let mut lines = Vec::new();
            let mut thick = Vec::new();
            let mut style = Vec::new();
            let mut color = Vec::new();
            for p in parts {
                match p.as_str() {
                    "none" | "solid" | "auto" | "currentcolor" => {}
                    "underline" | "overline" | "line-through" | "blink" | "spelling-error" | "grammar-error" => lines.push(p),
                    "double" | "dotted" | "dashed" | "wavy" => style.push(p),
                    "from-font" => thick.push(p),
                    s if is_len_word(s) || s.ends_with('%') || s.starts_with("calc(") || s.starts_with("min(") || s.starts_with("max(") || s.starts_with("clamp(") => thick.push(p),
                    _ => color.push(p),
                }
            }
            lines.sort_by_key(|p| line_order.iter().position(|k| *k == p).unwrap_or(usize::MAX));
            let mut out = Vec::new();
            out.extend(lines);
            out.extend(thick);
            out.extend(style);
            out.extend(color);
            if out.is_empty() {
                out.push("none".into());
            }
            out
        }
        "text-underline-position" => order(&["auto", "from-font", "under", "left", "right"], parts),
        "text-decoration-skip-spaces" => order(&["none", "all", "start", "end"], parts),
        "text-decoration-inset" => {
            let mut p = parts;
            if p.len() == 2 && p[0] == p[1] {
                p.pop();
            }
            p
        }
        "text-emphasis-position" => {
            let mut p = order(&["auto", "over", "under", "right", "left"], parts);
            if p.len() == 2 && p[1] == "right" {
                p.pop();
            }
            p
        }
        "outline"
        | "border"
        | "border-top"
        | "border-right"
        | "border-bottom"
        | "border-left"
        | "border-block"
        | "border-inline"
        | "border-block-start"
        | "border-block-end"
        | "border-inline-start"
        | "border-inline-end" => {
            let rank = |p: &str| -> u8 {
                if matches!(p, "thin" | "medium" | "thick") || is_len_word(p) {
                    0
                } else if matches!(p, "auto" | "none" | "hidden" | "dotted" | "dashed" | "solid" | "double" | "groove" | "ridge" | "inset" | "outset") {
                    1
                } else {
                    2
                }
            };
            let mut p = parts;
            p.sort_by_key(|x| rank(x));
            p
        }
        "text-autospace" => order(&["normal", "no-autospace", "auto", "ideograph-alpha", "ideograph-numeric", "punctuation", "insert", "replace"], parts),
        "flex-wrap" => {
            let mut p = order(&["nowrap", "wrap", "wrap-reverse", "balance"], parts);
            if p.iter().any(|x| x == "balance") {
                p.retain(|x| x != "wrap");
            }
            p
        }
        "columns" => {
            let slash = parts.iter().position(|x| x == "/");
            let before = slash.map_or(parts.as_slice(), |i| &parts[..i]);
            let after = slash.map(|i| &parts[i + 1..]);
            let mut width: Option<String> = None;
            let mut count: Option<String> = None;
            for tok in before {
                if tok == "auto" {
                    continue;
                }
                if tok == "0" {
                    width = Some("0px".into());
                } else if tok.bytes().all(|b| b.is_ascii_digit()) {
                    count = Some(tok.clone());
                } else {
                    width = Some(tok.clone());
                }
            }
            let mut out = Vec::new();
            if let Some(w) = width {
                out.push(w);
            }
            if let Some(c) = count {
                out.push(c);
            }
            if out.is_empty() {
                out.push("auto".into());
            }
            if let Some([h]) = after {
                if h != "auto" {
                    out.push("/".into());
                    out.push(if h == "0" { "0px".into() } else { h.clone() });
                }
            }
            out
        }
        "flex-flow" => {
            let mut p = order(&["row", "row-reverse", "column", "column-reverse", "nowrap", "wrap", "wrap-reverse", "balance"], parts);
            p.retain(|x| x != "nowrap");
            if p.iter().any(|x| x == "balance") {
                p.retain(|x| x != "wrap");
            }
            if p.len() > 1 {
                p.retain(|x| x != "row");
            }
            if p.is_empty() {
                p.push("row".into());
            }
            p
        }
        "text-wrap" => {
            let mut p = order(&["wrap", "nowrap", "auto", "balance", "stable", "pretty", "avoid-orphans"], parts);
            p.retain(|x| x != "auto");
            if p.len() > 1 {
                p.retain(|x| x != "wrap");
            }
            if p.is_empty() {
                p.push("wrap".into());
            }
            p
        }
        // The axis comes before the angle, and axis vectors parallel to x/y/z
        // simplify per CSS Transforms 2 §5.1.
        "rotate" => canonical_rotate(parts),
        "scale" => canonical_scale(parts),
        "translate" => canonical_translate(parts),
        "transform-origin" => canonical_transform_origin(parts),
        // The box first; omit default `padding-box`, and omit `0px` beside a non-default box.
        "overflow-clip-margin" => {
            let is_box = |x: &str| x.ends_with("-box");
            let mut p = parts;
            if p.len() == 2 && is_box(&p[1]) {
                p.swap(0, 1);
            }
            if p.first().is_some_and(|b| b == "padding-box") {
                p.remove(0);
                if p.is_empty() {
                    p.push("0px".into());
                }
            } else if p.len() == 2 && is_box(&p[0]) && p[1] == "0px" {
                p.pop();
            }
            p
        }
        // `proximity` is the default strictness and omitted in shortest serialization (CSS Scroll Snap 1 §5.1).
        "scroll-snap-type" if parts.len() == 2 && parts[1] == "proximity" => vec![parts[0].clone()],
        // `border-image-slice` / `mask-border-slice`: shorten 1..4 numbers/percentages and put `fill` at the end.
        "border-image-slice" | "mask-border-slice" => {
            let mut fill = false;
            let mut nums = Vec::new();
            for p in parts {
                if p == "fill" {
                    fill = true;
                } else {
                    nums.push(p);
                }
            }
            if (2..=4).contains(&nums.len()) {
                let (t, r) = (&nums[0], &nums[1]);
                let b = nums.get(2).unwrap_or(t);
                let l = nums.get(3).unwrap_or(r);
                nums = if r == l {
                    if t == b {
                        if t == r { vec![t.clone()] } else { vec![t.clone(), r.clone()] }
                    } else {
                        vec![t.clone(), r.clone(), b.clone()]
                    }
                } else {
                    vec![t.clone(), r.clone(), b.clone(), l.clone()]
                };
            }
            if fill {
                nums.push("fill".into());
            }
            nums
        }
        // `<basic-shape>` before `<geometry-box>` (CSS Masking 1 §8.1 / CSS Shapes 1 §5.1).
        "clip-path" | "shape-outside" if parts.len() == 2 && parts[0].ends_with("-box") && parts[1].contains('(') => {
            let mut p = parts;
            p.swap(0, 1);
            p
        }
        "text-transform" => order(&["none", "math-auto", "capitalize", "uppercase", "lowercase", "full-width", "full-size-kana"], parts),
        "grid-auto-flow" => {
            let mut p = order(&["row", "column", "dense"], parts);
            if p.len() > 1 {
                p.retain(|x| x != "row");
            }
            p
        }
        "font-synthesis" => order(&["none", "weight", "style", "oblique-only", "small-caps", "position"], parts),
        "font-variant-east-asian" => order(
            &["normal", "jis78", "jis83", "jis90", "jis04", "simplified", "traditional", "full-width", "proportional-width", "ruby"],
            parts,
        ),
        "font-variant-ligatures" => order(
            &[
                "normal", "none", "common-ligatures", "no-common-ligatures",
                "discretionary-ligatures", "no-discretionary-ligatures",
                "historical-ligatures", "no-historical-ligatures", "contextual", "no-contextual",
            ],
            parts,
        ),
        "font-variant-numeric" => order(
            &[
                "normal", "lining-nums", "oldstyle-nums", "proportional-nums", "tabular-nums",
                "diagonal-fractions", "stacked-fractions", "ordinal", "slashed-zero",
            ],
            parts,
        ),
        "font-variant-alternates" => {
            let rank = |w: &str| -> u8 {
                let low = w.to_ascii_lowercase();
                if low.starts_with("stylistic(") {
                    0
                } else if low == "historical-forms" {
                    1
                } else if low.starts_with("styleset(") {
                    2
                } else if low.starts_with("character-variant(") {
                    3
                } else if low.starts_with("swash(") {
                    4
                } else if low.starts_with("ornaments(") {
                    5
                } else if low.starts_with("annotation(") {
                    6
                } else {
                    7
                }
            };
            let mut p: Vec<String> = parts
                .into_iter()
                .map(|w| {
                    if w.eq_ignore_ascii_case("normal") || w.eq_ignore_ascii_case("historical-forms") {
                        w.to_ascii_lowercase()
                    } else if let Some((fname, rest)) = w.split_once('(') {
                        format!("{}({rest}", fname.to_ascii_lowercase())
                    } else {
                        w
                    }
                })
                .collect();
            p.sort_by_key(|w| rank(w));
            p
        }
        "font-variant" => {
            let rank = |w: &str| -> u8 {
                if matches!(w, "common-ligatures" | "no-common-ligatures" | "discretionary-ligatures" | "no-discretionary-ligatures" | "historical-ligatures" | "no-historical-ligatures" | "contextual" | "no-contextual") {
                    0
                } else if w.starts_with("stylistic(") {
                    1
                } else if w == "historical-forms" {
                    2
                } else if w.starts_with("styleset(") {
                    3
                } else if w.starts_with("character-variant(") {
                    4
                } else if w.starts_with("swash(") {
                    5
                } else if w.starts_with("ornaments(") {
                    6
                } else if w.starts_with("annotation(") {
                    7
                } else if matches!(w, "small-caps" | "all-small-caps" | "petite-caps" | "all-petite-caps" | "unicase" | "titling-caps") {
                    8
                } else if matches!(w, "lining-nums" | "oldstyle-nums" | "proportional-nums" | "tabular-nums" | "diagonal-fractions" | "stacked-fractions" | "ordinal" | "slashed-zero") {
                    9
                } else if matches!(w, "jis78" | "jis83" | "jis90" | "jis04" | "simplified" | "traditional" | "full-width" | "proportional-width" | "ruby") {
                    10
                } else if matches!(w, "sub" | "super") {
                    11
                } else if matches!(w, "text" | "emoji" | "unicode") {
                    12
                } else {
                    13
                }
            };
            let mut p = parts;
            p.sort_by_key(|w| rank(w));
            p
        }
        "font-size-adjust" => {
            let mut p = parts;
            if p.len() == 2 && p[0] == "ex-height" {
                p.remove(0);
            }
            p
        }
        "scrollbar-gutter" => order(&["auto", "stable", "both-edges"], parts),
        "offset-rotate" => order(&["auto", "reverse"], parts),
        "font-style" => {
            if parts.len() == 2 && parts[0] == "oblique" && matches!(parts[1].as_str(), "0deg" | "0rad" | "0grad" | "0turn") {
                vec!["normal".into()]
            } else {
                parts
            }
        }
        "font-language-override" => {
            parts
                .into_iter()
                .map(|w| {
                    if let Some(inner) = w.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
                        format!("\"{}\"", inner.trim_end_matches(' '))
                    } else {
                        w
                    }
                })
                .collect()
        }
        "wrap-inside" => parts.into_iter().map(|w| w.to_ascii_lowercase()).collect(),
        "white-space-trim" => order(&["none", "discard-before", "discard-after", "discard-inner"], parts),
        "text-indent" => {
            let mut p = parts;
            p.sort_by_key(|w| match w.as_str() {
                "hanging" => 1u8,
                "each-line" => 2,
                _ => 0,
            });
            p
        }
        "hyphenate-limit-chars" => {
            let mut p = parts;
            if p.len() == 3 && p[2] == p[1] {
                p.pop();
            }
            if p.len() == 2 && p[0] == "auto" && p[1] == "auto" {
                p.pop();
            }
            p
        }
        "border-top-radius"
        | "border-right-radius"
        | "border-bottom-radius"
        | "border-left-radius"
        | "border-block-start-radius"
        | "border-block-end-radius"
        | "border-inline-start-radius"
        | "border-inline-end-radius" => {
            let shorten_two = |s: &[String]| -> Vec<String> {
                if s.len() == 2 && s[0] == s[1] { vec![s[0].clone()] } else { s.to_vec() }
            };
            if let Some(slash) = parts.iter().position(|p| p == "/") {
                let h = shorten_two(&parts[..slash]);
                let v = shorten_two(&parts[slash + 1..]);
                if h == v {
                    h
                } else {
                    let mut out = h;
                    out.push("/".into());
                    out.extend(v);
                    out
                }
            } else {
                shorten_two(&parts)
            }
        }
        "text-spacing" => {
            let mut p: Vec<String> = parts.into_iter().filter(|w| w != "normal").collect();
            if p.is_empty() {
                return vec!["normal".into()];
            }
            if p.len() == 2 && p.iter().any(|w| w == "space-all") && p.iter().any(|w| w == "no-autospace") {
                return vec!["none".into()];
            }
            let is_trim = |w: &str| matches!(w, "space-all" | "space-first" | "trim-start" | "trim-both" | "trim-all");
            p.sort_by_key(|w| if is_trim(w) { 0u8 } else { 1 });
            p
        }
        _ => parts,
    }
}

/// What `element.style[longhand]` reads after `shorthand: value` was set
/// (CSSOM 6.7.2 keeps longhands): the longhand's part of the expansion,
/// serialized canonically, or its initial value when the shorthand left it
/// out. `None` if the shorthand does not cover the longhand or the value is
/// not valid.
pub fn longhand_of(shorthand: &str, value: &[CV], longhand: &str) -> Option<String> {
    let sh_prop = property(shorthand)?;
    let covers = sh_prop.longhands.iter().any(|l| l == longhand);
    let sub_shorthand_covers = !covers
        && matches!(
            (shorthand, longhand),
            ("border", "border-top" | "border-right" | "border-bottom" | "border-left")
                | ("border-block", "border-block-start" | "border-block-end")
                | ("border-inline", "border-inline-start" | "border-inline-end")
        );
    if (!covers && !sub_shorthand_covers) || !valid(shorthand, value) {
        return None;
    }
    // CSS Variables §3: a shorthand containing var()/env()/attr() sets its
    // longhands (and sub-shorthands) to pending-substitution values, which
    // serialize as the empty string in CSSOM.
    if value.iter().any(has_substitution) {
        return Some(String::new());
    }
    if sub_shorthand_covers {
        return canonical(longhand, value);
    }
    let mut out = Vec::new();
    crate::props::expand(shorthand, value, &mut out);
    let text = |v: &[CV]| canonical(longhand, v).unwrap_or_else(|| solid(v).iter().map(|c| serialize_raw(c)).collect::<Vec<_>>().join(" "));
    match out.iter().rev().find(|(name, _)| *name == longhand) {
        Some((_, v)) if !(solid(v).len() == 1 && matches!(&solid(v)[0], CV::Token(Token::Ident(i)) if i.eq_ignore_ascii_case("initial")) && !is_global_value(value)) => Some(text(v)),
        _ if is_global_value(value) => Some(text(value)),
        _ => {
            let initial = &property(longhand)?.initial;
            let decls = slop_css::parser::parse_declarations(&format!("{longhand}: {initial}"));
            Some(decls.first().map_or_else(|| initial.clone(), |d| text(&d.value)))
        }
    }
}

fn is_global_value(value: &[CV]) -> bool {
    let items = solid(value);
    items.len() == 1 && matches!(&items[0], CV::Token(Token::Ident(i)) if ["inherit", "initial", "unset", "revert", "revert-layer"].iter().any(|g| i.eq_ignore_ascii_case(g)))
}

/// Canonical serialization of the `transition` shorthand (CSS Transitions 1/2):
/// `<property> <duration> <timing-function> <delay> <behavior>`, omitting defaults.
pub(crate) fn canonical_transition(value: &[CV], computed: bool) -> Option<String> {
    let fmt_time = |cv: &CV| -> (String, bool) {
        if let Some(ms) = crate::animation::parse_time(std::slice::from_ref(cv)) {
            if computed {
                let s = ms / 1000.0;
                let text = if s == 0.0 {
                    "0s".to_string()
                } else {
                    let r = (s * 1e6).round() / 1e6;
                    if r == r.trunc() { format!("{}s", r as i64) } else { format!("{r}s") }
                };
                return (text, ms == 0.0);
            }
            let text = serialize(cv, false);
            return (text, ms == 0.0);
        }
        (serialize(cv, false), false)
    };
    let mut layers = Vec::new();
    for part in value.split(|v| *v == CV::Token(Token::Comma)) {
        let toks = solid(part);
        if toks.is_empty() {
            return None;
        }
        let mut prop: Option<String> = None;
        let mut dur: Option<(String, bool)> = None;
        let mut ease: Option<String> = None;
        let mut delay: Option<(String, bool)> = None;
        let mut behavior: Option<String> = None;
        for v in &toks {
            let one = std::slice::from_ref(v);
            if let Some(ms) = if !matches!(v, CV::Token(Token::Number(..))) {
                crate::animation::parse_time(one)
            } else {
                None
            } {
                if dur.is_none() {
                    if ms < 0.0 {
                        return None;
                    }
                    dur = Some(fmt_time(v));
                } else if delay.is_none() {
                    delay = Some(fmt_time(v));
                } else {
                    return None;
                }
            } else if let Some(e) = crate::animation::Easing::parse(one) {
                if ease.is_some() {
                    return None;
                }
                ease = Some(e.css_text());
            } else if let Some(w) = v.ident().filter(|w| w.eq_ignore_ascii_case("normal") || w.eq_ignore_ascii_case("allow-discrete")) {
                if behavior.is_some() {
                    return None;
                }
                behavior = Some(w.to_ascii_lowercase());
            } else if let Some(w) = v.ident() {
                if prop.is_some() || is_wide_keyword(w) || w.eq_ignore_ascii_case("default") {
                    return None;
                }
                let lower = w.to_ascii_lowercase();
                prop = Some(if is_known(&lower) || lower == "all" || lower == "none" { lower } else { w.to_string() });
            } else {
                return None;
            }
        }
        let mut out = Vec::new();
        if let Some(p) = &prop {
            if p != "all" {
                out.push(p.clone());
            }
        }
        let delay_nonzero = delay.as_ref().is_some_and(|(_, z)| !*z);
        let dur_nonzero = dur.as_ref().is_some_and(|(_, z)| !*z);
        if dur_nonzero || delay_nonzero {
            out.push(dur.map(|(s, _)| s).unwrap_or_else(|| "0s".into()));
        }
        if let Some(e) = &ease {
            if e != "ease" {
                out.push(e.clone());
            }
        }
        if delay_nonzero {
            if let Some((d, _)) = delay {
                out.push(d);
            }
        }
        if behavior.as_deref() == Some("allow-discrete") {
            out.push("allow-discrete".into());
        }
        if out.is_empty() {
            out.push("all".into());
        }
        layers.push(out.join(" "));
    }
    Some(layers.join(", "))
}

pub(crate) fn parse_transition_property_canonical(value: &[CV]) -> Option<String> {
    let parts: Vec<&[CV]> = value.split(|v| *v == CV::Token(Token::Comma)).collect();
    if parts.is_empty() {
        return None;
    }
    let multi = parts.len() > 1;
    let mut out = Vec::with_capacity(parts.len());
    for part in parts {
        let toks = solid(part);
        if toks.len() != 1 {
            return None;
        }
        let CV::Token(Token::Ident(w)) = &toks[0] else {
            return None;
        };
        if is_wide_keyword(w) || w.eq_ignore_ascii_case("default") {
            return None;
        }
        let lower = w.to_ascii_lowercase();
        if lower == "none" {
            if multi {
                return None;
            }
            out.push("none".into());
        } else if lower == "all" || is_known(&lower) {
            out.push(lower);
        } else {
            out.push(w.clone());
        }
    }
    Some(out.join(", "))
}

pub(crate) fn parse_timing_function_canonical(value: &[CV], ctx: Option<&crate::values::Ctx>) -> Option<String> {
    let mut out = Vec::new();
    for part in value.split(|v| *v == CV::Token(Token::Comma)) {
        let toks = solid(part);
        if toks.len() != 1 {
            return None;
        }
        if let Some(e) = crate::animation::Easing::parse(&toks) {
            out.push(e.css_text());
            continue;
        }
        if let CV::Function { name, values } = &toks[0] {
            if name.eq_ignore_ascii_case("steps") {
                let args: Vec<&[CV]> = values.split(|v| *v == CV::Token(Token::Comma)).collect();
                if args.is_empty() || args.len() > 2 {
                    return None;
                }
                let a0 = solid(args[0]);
                if a0.len() != 1 || !matches!(&a0[0], CV::Function { name: f, .. } if is_math_function(f)) {
                    return None;
                }
                let pos: Option<&'static str> = if let Some(a1) = args.get(1) {
                    let t1 = solid(a1);
                    if t1.len() != 1 {
                        return None;
                    }
                    let w = t1[0].ident()?.to_ascii_lowercase();
                    match w.as_str() {
                        "start" => Some("start"),
                        "jump-start" => Some("jump-start"),
                        "end" | "jump-end" => None,
                        "jump-none" => Some("jump-none"),
                        "jump-both" => Some("jump-both"),
                        _ => return None,
                    }
                } else {
                    None
                };
                if let Some(c) = ctx {
                    if let Some((n, u)) = crate::values::fold_constant_ctx(&a0[0], c) {
                        if u.is_empty() && n.is_finite() {
                            let min = if pos == Some("jump-none") { 2 } else { 1 };
                            let k = (n.round() as i64).max(min);
                            out.push(match pos {
                                None => format!("steps({k})"),
                                Some(p) => format!("steps({k}, {p})"),
                            });
                            continue;
                        }
                    }
                }
                let count_txt = serialize(&a0[0], false);
                out.push(match pos {
                    None => format!("steps({count_txt})"),
                    Some(p) => format!("steps({count_txt}, {p})"),
                });
                continue;
            }
        }
        return None;
    }
    if out.is_empty() { None } else { Some(out.join(", ")) }
}

fn escape_css_ident(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for (i, ch) in s.chars().enumerate() {
        let ok = if i == 0 {
            ch.is_ascii_alphabetic() || ch == '_' || ch == '-' || !ch.is_ascii()
        } else {
            ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || !ch.is_ascii()
        };
        if ok {
            out.push(ch);
        } else {
            out.push('\\');
            out.push(ch);
        }
    }
    out
}

fn quote_css_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        if ch == '"' || ch == '\\' {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

pub(crate) fn parse_animation_name_canonical(value: &[CV]) -> Option<String> {
    let mut out = Vec::new();
    for part in value.split(|v| *v == CV::Token(Token::Comma)) {
        let toks = solid(part);
        if toks.len() != 1 {
            return None;
        }
        match &toks[0] {
            CV::Token(Token::Ident(s)) => {
                if is_wide_keyword(s) || s.eq_ignore_ascii_case("default") {
                    return None;
                }
                if s.eq_ignore_ascii_case("none") {
                    out.push("none".into());
                } else {
                    out.push(escape_css_ident(s));
                }
            }
            CV::Token(Token::Str(s)) => {
                if s.is_empty() {
                    return None;
                }
                if s.eq_ignore_ascii_case("none") || is_wide_keyword(s) || s.eq_ignore_ascii_case("default") {
                    out.push(quote_css_string(s));
                } else {
                    out.push(escape_css_ident(s));
                }
            }
            _ => return None,
        }
    }
    if out.is_empty() { None } else { Some(out.join(", ")) }
}

pub(crate) fn parse_animation_composition_canonical(value: &[CV]) -> Option<String> {
    let mut out = Vec::new();
    for part in value.split(|v| *v == CV::Token(Token::Comma)) {
        let toks = solid(part);
        if toks.len() != 1 {
            return None;
        }
        let w = toks[0].ident()?.to_ascii_lowercase();
        if !matches!(w.as_str(), "replace" | "add" | "accumulate") {
            return None;
        }
        out.push(w);
    }
    if out.is_empty() { None } else { Some(out.join(", ")) }
}

pub(crate) fn canonical_animation(value: &[CV], computed: bool) -> Option<String> {
    let fmt_time = |cv: &CV| -> (String, bool) {
        if let Some(ms) = crate::animation::parse_time(std::slice::from_ref(cv)) {
            if computed {
                let s = ms / 1000.0;
                let text = if s == 0.0 {
                    "0s".to_string()
                } else {
                    let r = (s * 1e6).round() / 1e6;
                    if r == r.trunc() { format!("{}s", r as i64) } else { format!("{r}s") }
                };
                return (text, ms == 0.0);
            }
            return (serialize(cv, false), ms == 0.0);
        }
        (serialize(cv, false), false)
    };
    let mut layers = Vec::new();
    for part in value.split(|v| *v == CV::Token(Token::Comma)) {
        let toks = solid(part);
        if toks.is_empty() {
            return None;
        }
        let mut dur: Option<(String, bool)> = None;
        let mut ease: Option<String> = None;
        let mut delay: Option<(String, bool)> = None;
        let mut iter: Option<String> = None;
        let mut dir: Option<String> = None;
        let mut fill: Option<String> = None;
        let mut state: Option<String> = None;
        let mut name: Option<String> = None;
        for v in &toks {
            let one = std::slice::from_ref(v);
            if let Some(ms) = if !matches!(v, CV::Token(Token::Number(..))) {
                crate::animation::parse_time(one)
            } else {
                None
            } {
                if dur.is_none() {
                    if ms < 0.0 {
                        return None;
                    }
                    dur = Some(fmt_time(v));
                } else if delay.is_none() {
                    delay = Some(fmt_time(v));
                } else {
                    return None;
                }
            } else if let Some(e) = crate::animation::Easing::parse(one) {
                if ease.is_some() {
                    return None;
                }
                ease = Some(e.css_text());
            } else if let CV::Token(Token::Number(n, _)) = v {
                if *n < 0.0 || iter.is_some() {
                    return None;
                }
                iter = Some(format_number(*n));
            } else if let CV::Token(Token::Str(s)) = v {
                if s.is_empty() || name.is_some() {
                    return None;
                }
                name = Some(if s.eq_ignore_ascii_case("none") || is_wide_keyword(s) || s.eq_ignore_ascii_case("default") {
                    quote_css_string(s)
                } else {
                    escape_css_ident(s)
                });
            } else if let Some(w) = v.ident() {
                let lower = w.to_ascii_lowercase();
                if is_wide_keyword(w) || lower == "default" {
                    return None;
                }
                if lower == "infinite" && iter.is_none() {
                    iter = Some("infinite".into());
                } else if matches!(lower.as_str(), "normal" | "reverse" | "alternate" | "alternate-reverse") && dir.is_none() {
                    dir = Some(lower);
                } else if matches!(lower.as_str(), "forwards" | "backwards" | "both") && fill.is_none() {
                    fill = Some(lower);
                } else if lower == "none" && name.is_none() {
                    name = Some("none".into());
                } else if lower == "none" && fill.is_none() {
                    fill = Some("none".into());
                } else if matches!(lower.as_str(), "running" | "paused") && state.is_none() {
                    state = Some(lower);
                } else if name.is_none() {
                    name = Some(escape_css_ident(w));
                } else {
                    return None;
                }
            } else {
                return None;
            }
        }
        let mut out = Vec::new();
        let delay_nz = delay.as_ref().is_some_and(|(_, z)| !*z);
        let dur_nz = dur.as_ref().is_some_and(|(_, z)| !*z);
        if dur_nz || delay_nz {
            out.push(dur.map(|(s, _)| s).unwrap_or_else(|| "0s".into()));
        }
        if let Some(e) = &ease {
            if e != "ease" {
                out.push(e.clone());
            }
        }
        if delay_nz {
            if let Some((d, _)) = delay {
                out.push(d);
            }
        }
        if let Some(it) = &iter {
            if it != "1" {
                out.push(it.clone());
            }
        }
        if let Some(d) = &dir {
            if d != "normal" {
                out.push(d.clone());
            }
        }
        if let Some(f) = &fill {
            if f != "none" {
                out.push(f.clone());
            }
        }
        if let Some(st) = &state {
            if st != "running" {
                out.push(st.clone());
            }
        }
        if let Some(nm) = &name {
            if nm != "none" {
                out.push(nm.clone());
            }
        }
        if out.is_empty() {
            out.push("none".into());
        }
        layers.push(out.join(" "));
    }
    Some(layers.join(", "))
}

fn is_range_name_kw(s: &str) -> bool {
    matches!(s.to_ascii_lowercase().as_str(), "cover" | "contain" | "entry" | "exit" | "entry-crossing" | "exit-crossing")
}

fn is_range_length_pct(v: &CV) -> bool {
    match v {
        CV::Token(Token::Percentage(_)) => true,
        CV::Token(Token::Number(n, _)) if *n == 0.0 => true,
        CV::Token(Token::Dimension(_, u)) => matches!(
            u.to_ascii_lowercase().as_str(),
            "px" | "em" | "rem" | "ex" | "rex" | "cap" | "rcap" | "ch" | "rch" | "ic" | "ric" | "lh" | "rlh"
                | "vw" | "vh" | "vi" | "vb" | "vmin" | "vmax"
                | "svw" | "svh" | "svi" | "svb" | "svmin" | "svmax"
                | "lvw" | "lvh" | "lvi" | "lvb" | "lvmin" | "lvmax"
                | "dvw" | "dvh" | "dvi" | "dvb" | "dvmin" | "dvmax"
                | "cqw" | "cqh" | "cqi" | "cqb" | "cqmin" | "cqmax"
                | "cm" | "mm" | "q" | "in" | "pt" | "pc"
        ),
        CV::Function { name, values } if is_math_function(name) => {
            fn ok_inner(vs: &[CV]) -> bool {
                vs.iter().all(|x| match x {
                    CV::Token(Token::Dimension(_, u)) => !matches!(u.to_ascii_lowercase().as_str(), "s" | "ms" | "deg" | "rad" | "grad" | "turn" | "hz" | "khz" | "dpi" | "dpcm" | "dppx" | "x"),
                    CV::Function { values, .. } => ok_inner(values),
                    CV::Block { values, .. } => ok_inner(values),
                    _ => true,
                })
            }
            ok_inner(values)
        }
        _ => false,
    }
}

fn fmt_range_offset(v: &CV, ctx: Option<&crate::values::Ctx>) -> String {
    if let Some(c) = ctx {
        let cctx = crate::color::ColorCtx { ctx: c, current: crate::color::Rich::from_color(crate::values::Color::BLACK), dark: false, accent: None };
        computed_item(v, true, false, c, crate::values::Color::BLACK, None, &cctx)
    } else {
        serialize(v, true)
    }
}

pub(crate) fn serialize_animation_range_pair(start_txt: &str, end_txt: &str) -> String {
    if start_txt == "normal" && end_txt == "normal" {
        return "normal".into();
    }
    let s_parts: Vec<&str> = start_txt.split_whitespace().collect();
    let e_parts: Vec<&str> = end_txt.split_whitespace().collect();
    let s_is_name_only = s_parts.len() == 1 && is_range_name_kw(s_parts[0]);
    let s_is_name_with_off = s_parts.len() >= 2 && is_range_name_kw(s_parts[0]);
    let e_is_name_only = e_parts.len() == 1 && is_range_name_kw(e_parts[0]);
    if s_is_name_only && e_is_name_only && s_parts[0] == e_parts[0] {
        return s_parts[0].to_string();
    }
    if s_is_name_with_off && end_txt == "normal" {
        return start_txt.to_string();
    }
    if !s_is_name_only && !s_is_name_with_off && start_txt != "normal" && (end_txt == "normal" || end_txt == "100%") {
        return start_txt.to_string();
    }
    format!("{start_txt} {end_txt}")
}

pub(crate) fn parse_animation_range_longhand_canonical(value: &[CV], is_end: bool, ctx: Option<&crate::values::Ctx>) -> Option<String> {
    let default_pct = if is_end { "100%" } else { "0%" };
    let mut out = Vec::new();
    for part in value.split(|v| *v == CV::Token(Token::Comma)) {
        let toks = solid(part);
        match toks.as_slice() {
            [a] if a.ident().is_some_and(|w| w.eq_ignore_ascii_case("normal")) => out.push("normal".into()),
            [a] if a.ident().is_some_and(is_range_name_kw) => out.push(a.ident().unwrap().to_ascii_lowercase()),
            [a] if is_range_length_pct(a) => out.push(fmt_range_offset(a, ctx)),
            [a, b] if a.ident().is_some_and(is_range_name_kw) && is_range_length_pct(b) => {
                let nm = a.ident().unwrap().to_ascii_lowercase();
                let off = fmt_range_offset(b, ctx);
                if off == default_pct {
                    out.push(nm);
                } else {
                    out.push(format!("{nm} {off}"));
                }
            }
            _ => return None,
        }
    }
    if out.is_empty() { None } else { Some(out.join(", ")) }
}

pub(crate) fn parse_animation_range_shorthand_canonical(value: &[CV], ctx: Option<&crate::values::Ctx>) -> Option<String> {
    let mut out = Vec::new();
    for part in value.split(|v| *v == CV::Token(Token::Comma)) {
        let toks = solid(part);
        if toks.is_empty() {
            return None;
        }
        let mut idx = 0usize;
        let (start_txt, start_name_only) = if toks[idx].ident().is_some_and(|w| w.eq_ignore_ascii_case("normal")) {
            idx += 1;
            ("normal".to_string(), None)
        } else if toks[idx].ident().is_some_and(is_range_name_kw) {
            let nm = toks[idx].ident().unwrap().to_ascii_lowercase();
            idx += 1;
            if idx < toks.len() && is_range_length_pct(&toks[idx]) {
                let off = fmt_range_offset(&toks[idx], ctx);
                idx += 1;
                if off == "0%" {
                    (nm.clone(), Some(nm))
                } else {
                    (format!("{nm} {off}"), None)
                }
            } else {
                (nm.clone(), Some(nm))
            }
        } else if is_range_length_pct(&toks[idx]) {
            let off = fmt_range_offset(&toks[idx], ctx);
            idx += 1;
            (off, None)
        } else {
            return None;
        };
        let end_txt = if idx == toks.len() {
            if let Some(nm) = start_name_only {
                nm
            } else {
                "normal".to_string()
            }
        } else if toks[idx].ident().is_some_and(|w| w.eq_ignore_ascii_case("normal")) {
            idx += 1;
            "normal".to_string()
        } else if toks[idx].ident().is_some_and(is_range_name_kw) {
            let nm = toks[idx].ident().unwrap().to_ascii_lowercase();
            idx += 1;
            if idx < toks.len() && is_range_length_pct(&toks[idx]) {
                let off = fmt_range_offset(&toks[idx], ctx);
                idx += 1;
                if off == "100%" { nm } else { format!("{nm} {off}") }
            } else {
                nm
            }
        } else if is_range_length_pct(&toks[idx]) {
            let off = fmt_range_offset(&toks[idx], ctx);
            idx += 1;
            off
        } else {
            return None;
        };
        if idx != toks.len() {
            return None;
        }
        out.push(serialize_animation_range_pair(&start_txt, &end_txt));
    }
    if out.is_empty() { None } else { Some(out.join(", ")) }
}

/// The computed value of a property the style engine does not keep, from
/// its specified value: colours become `rgb()`/`rgba()` (CSS Color 4
/// §14), lengths become px (CSS Values 4 §6.1.1), and math functions of
/// lengths alone are resolved. Percentages and keywords stay as written.
/// `None` if the value is not valid for the property.
pub fn computed(property: &str, value: &[CV], ctx: &crate::values::Ctx, current: crate::values::Color) -> Option<String> {
    computed_with_scheme(property, value, ctx, current, None, false)
}

/// Parse and canonically serialize `aspect-ratio: auto || <ratio>` (CSS Sizing 4 §5.1).
/// Always serializes `<ratio>` as `<n> / <d>` (defaulting `<d>` to `1`), with `auto` first.
fn parse_aspect_ratio_canonical(value: &[CV]) -> Option<String> {
    let items = solid(value);
    if items.is_empty() {
        return None;
    }
    if items.len() == 1 && items[0].ident().is_some_and(|w| w.eq_ignore_ascii_case("auto")) {
        return Some("auto".into());
    }
    let (has_auto, ratio_items): (bool, &[CV]) =
        if items[0].ident().is_some_and(|w| w.eq_ignore_ascii_case("auto")) {
            (true, &items[1..])
        } else if items.last().is_some_and(|x| x.ident().is_some_and(|w| w.eq_ignore_ascii_case("auto"))) {
            (true, &items[..items.len() - 1])
        } else {
            (false, &items[..])
        };
    let ratio_num = |v: &CV| -> Option<String> {
        match v {
            CV::Token(Token::Number(n, _)) if *n >= 0.0 => Some(format_number(*n)),
            _ => folded_math(v)
                .filter(|(n, u)| u.is_empty() && *n >= 0.0)
                .map(|(n, _)| format_number(n)),
        }
    };
    let ratio = match ratio_items {
        [a] => format!("{} / 1", ratio_num(a)?),
        [a, slash, b] if *slash == CV::Token(Token::Delim('/')) => {
            format!("{} / {}", ratio_num(a)?, ratio_num(b)?)
        }
        _ => return None,
    };
    Some(if has_auto { format!("auto {ratio}") } else { ratio })
}

/// Parse and canonically serialize `contain-intrinsic-{size,width,height,inline-size,block-size}`
/// (CSS Sizing 4 §4.1): `auto? [ none | <length [0,∞]> ]` (1 or 2 for `contain-intrinsic-size`,
/// collapsing identical pairs like `auto 1px auto 1px` -> `auto 1px`).
fn parse_contain_intrinsic_canonical(
    property: &str,
    value: &[CV],
    ctx: Option<&crate::values::Ctx>,
) -> Option<String> {
    let items = solid(value);
    if items.is_empty() {
        return None;
    }
    let fmt_one = |has_auto: bool, item: &CV| -> Option<String> {
        let core = if item.ident().is_some_and(|w| w.eq_ignore_ascii_case("none")) {
            "none".to_string()
        } else if let Some(ctx) = ctx {
            let l = crate::values::parse_length(std::slice::from_ref(item), ctx)?;
            if l.has_percentage() {
                return None;
            }
            format!("{}px", format_number(l.resolve(0.0).max(0.0)))
        } else {
            match item {
                CV::Token(Token::Dimension(n, u)) if *n >= 0.0 && is_length_unit(u) => {
                    format!("{}{}", format_number(*n), u.to_ascii_lowercase())
                }
                CV::Token(Token::Number(n, _)) if *n == 0.0 => "0px".to_string(),
                CV::Function { name, .. } if is_math_function(name) => {
                    let (n, u) = folded_math(item)?;
                    if u.is_empty() || u == "%" {
                        return None;
                    }
                    format_folded_math(n.max(0.0), u)
                }
                _ => return None,
            }
        };
        Some(if has_auto { format!("auto {core}") } else { core })
    };
    let mut parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < items.len() {
        if items[i].ident().is_some_and(|w| w.eq_ignore_ascii_case("auto")) {
            if i + 1 >= items.len() {
                return None;
            }
            parts.push(fmt_one(true, &items[i + 1])?);
            i += 2;
        } else {
            parts.push(fmt_one(false, &items[i])?);
            i += 1;
        }
    }
    if property == "contain-intrinsic-size" {
        match parts.as_slice() {
            [a] => Some(a.clone()),
            [a, b] if a == b => Some(a.clone()),
            [a, b] => Some(format!("{a} {b}")),
            _ => None,
        }
    } else if parts.len() == 1 {
        Some(parts.swap_remove(0))
    } else {
        None
    }
}

/// Parse and canonically serialize `contain` (CSS Containment 3 §2):
/// `none | strict | content | [ [ size | inline-size ] || layout || style || paint ]`.
/// When `computed` is true, `layout style paint` collapses to `content` and
/// `size layout style paint` collapses to `strict`.
fn parse_contain_canonical(value: &[CV], computed: bool) -> Option<String> {
    let items = solid(value);
    if items.is_empty() {
        return None;
    }
    let mut words: Vec<String> = Vec::with_capacity(items.len());
    for item in &items {
        let w = item.ident()?.to_ascii_lowercase();
        words.push(w);
    }
    if words.len() == 1 && matches!(words[0].as_str(), "none" | "strict" | "content") {
        return Some(words.swap_remove(0));
    }
    let mut size_kw: Option<&'static str> = None;
    let mut layout = false;
    let mut style = false;
    let mut paint = false;
    for w in &words {
        match w.as_str() {
            "size" => {
                if size_kw.is_some() {
                    return None;
                }
                size_kw = Some("size");
            }
            "inline-size" => {
                if size_kw.is_some() {
                    return None;
                }
                size_kw = Some("inline-size");
            }
            "layout" => {
                if layout {
                    return None;
                }
                layout = true;
            }
            "style" => {
                if style {
                    return None;
                }
                style = true;
            }
            "paint" => {
                if paint {
                    return None;
                }
                paint = true;
            }
            _ => return None,
        }
    }
    if computed && layout && style && paint {
        if size_kw == Some("size") {
            return Some("strict".into());
        }
        if size_kw.is_none() {
            return Some("content".into());
        }
    }
    let mut out: Vec<&'static str> = Vec::with_capacity(4);
    if let Some(s) = size_kw {
        out.push(s);
    }
    if layout {
        out.push("layout");
    }
    if style {
        out.push("style");
    }
    if paint {
        out.push("paint");
    }
    (!out.is_empty()).then(|| out.join(" "))
}

/// CSSOM §2.1 identifier serialization: escape characters not valid unescaped in
/// a CSS identifier (e.g. `!escaped` → `\!escaped`).
pub(crate) fn css_escape_ident(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        let code = c as u32;
        if code == 0 {
            out.push('\u{FFFD}');
        } else if (0x01..=0x1F).contains(&code)
            || code == 0x7F
            || (i == 0 && c.is_ascii_digit())
            || (i == 1 && chars[0] == '-' && c.is_ascii_digit())
        {
            out.push_str(&format!("\\{code:x} "));
        } else if i == 0 && c == '-' && chars.len() == 1 {
            out.push_str("\\-");
        } else if code >= 0x80 || c == '-' || c == '_' || c.is_ascii_alphanumeric() {
            out.push(c);
        } else {
            out.push('\\');
            out.push(c);
        }
    }
    out
}

/// CSS Will Change 1 §2: `will-change: auto | <animateable-feature>#`
/// where `<animateable-feature> = scroll-position | contents | <custom-ident>`
/// excluding CSS-wide keywords, `default`, `will-change`, `none`, `all`, and `auto`.
pub fn parse_will_change_canonical(value: &[CV]) -> Option<String> {
    let items = solid(value);
    if items.is_empty() {
        return None;
    }
    if items.len() == 1 {
        if let CV::Token(Token::Ident(s)) = &items[0] {
            if s.eq_ignore_ascii_case("auto") {
                return Some("auto".into());
            }
        }
    }
    let mut out = Vec::new();
    for seg in items.split(|v| matches!(v, CV::Token(Token::Comma))) {
        if seg.len() != 1 {
            return None;
        }
        let CV::Token(Token::Ident(s)) = &seg[0] else {
            return None;
        };
        if is_wide_keyword(s)
            || [
                "auto",
                "default",
                "revert-rule",
                "will-change",
                "none",
                "all",
            ]
            .iter()
            .any(|k| s.eq_ignore_ascii_case(k))
        {
            return None;
        }
        if s.eq_ignore_ascii_case("scroll-position") {
            out.push("scroll-position".to_string());
        } else if s.eq_ignore_ascii_case("contents") {
            out.push("contents".to_string());
        } else {
            out.push(s.clone());
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out.join(", "))
    }
}

/// CSS Conditional 5 §2.2: `container-name: none | <custom-ident>+`
/// (rejecting `none`, `and`, `not`, `or` as custom idents).
fn is_valid_counter_name(ident: &str) -> bool {
    !is_wide_keyword(ident) && !ident.eq_ignore_ascii_case("default") && !ident.eq_ignore_ascii_case("none")
}

/// CSS Values 4 §10.10.2: round a computed math `<integer>` to the nearest
/// integer, rounding halves toward +∞, clamped to `i32`.
fn round_css_integer(n: f32) -> i32 {
    if n.is_nan() {
        return 0;
    }
    if n.is_infinite() {
        return if n.is_sign_positive() { i32::MAX } else { i32::MIN };
    }
    let r = (n as f64 + 0.5).floor();
    r.clamp(i32::MIN as f64, i32::MAX as f64) as i32
}

/// CSS Lists 3 §5: canonical / computed serialization of `counter-reset`,
/// `counter-increment`, and `counter-set`.
fn parse_counter_prop_canonical(property: &str, value: &[CV], ctx: Option<&crate::values::Ctx>) -> Option<String> {
    let items = solid(value);
    if items.is_empty() {
        return None;
    }
    if items.len() == 1 && items[0].ident().is_some_and(|w| w.eq_ignore_ascii_case("none")) {
        return Some("none".into());
    }
    let allow_reversed = property == "counter-reset";
    let default_int = if property == "counter-increment" { "1" } else { "0" };
    let mut out = Vec::new();
    let mut i = 0;
    while i < items.len() {
        let (name, reversed) = match &items[i] {
            CV::Token(Token::Ident(id)) if is_valid_counter_name(id) => (id.clone(), false),
            CV::Function { name: fn_name, values } if allow_reversed && fn_name.eq_ignore_ascii_case("reversed") => {
                let inner = solid(values);
                if inner.len() == 1 {
                    if let CV::Token(Token::Ident(id)) = &inner[0] {
                        if is_valid_counter_name(id) {
                            (id.clone(), true)
                        } else {
                            return None;
                        }
                    } else {
                        return None;
                    }
                } else {
                    return None;
                }
            }
            _ => return None,
        };
        let escaped = css_escape_ident(&name);
        let head = if reversed { format!("reversed({escaped})") } else { escaped };
        let int_str = match items.get(i + 1) {
            Some(CV::Token(Token::Number(n, true))) => {
                i += 1;
                Some(format!("{}", (*n as f64).clamp(i32::MIN as f64, i32::MAX as f64) as i32))
            }
            Some(v @ CV::Function { name: fn_name, .. }) if is_math(fn_name) && math_matches_type(v, "number") => {
                i += 1;
                if let Some(c) = ctx {
                    if let Some((n, _)) = crate::values::fold_constant_ctx(v, c).filter(|(_, u)| u.is_empty()) {
                        Some(format!("{}", round_css_integer(n)))
                    } else if let Some((n, _)) = folded_math(v).filter(|(_, u)| u.is_empty()) {
                        Some(format!("{}", round_css_integer(n)))
                    } else {
                        Some(serialize(v, false))
                    }
                } else {
                    Some(serialize(v, false))
                }
            }
            _ => None,
        };
        match int_str {
            Some(s) => out.push(format!("{head} {s}")),
            None if reversed => out.push(head),
            None => out.push(format!("{head} {default_int}")),
        }
        i += 1;
    }
    (!out.is_empty()).then(|| out.join(" "))
}

fn parse_container_name_canonical(value: &[CV]) -> Option<String> {
    let items = solid(value);
    if items.is_empty() {
        return None;
    }
    if items.len() == 1 && items[0].ident().is_some_and(|w| w.eq_ignore_ascii_case("none")) {
        return Some("none".into());
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let ident = item.ident()?;
        if matches!(ident.to_ascii_lowercase().as_str(), "none" | "and" | "not" | "or" | "default") || is_wide_keyword(ident) {
            return None;
        }
        out.push(css_escape_ident(ident));
    }
    Some(out.join(" "))
}

pub(crate) fn parse_view_transition_name_canonical(value: &[CV]) -> Option<String> {
    let items = solid(value);
    if items.len() != 1 {
        return None;
    }
    let ident = items[0].ident()?;
    if is_wide_keyword(ident) || ident.eq_ignore_ascii_case("default") {
        return None;
    }
    let low = ident.to_ascii_lowercase();
    if matches!(low.as_str(), "none" | "auto" | "match-element") {
        return Some(low);
    }
    Some(css_escape_ident(ident))
}

pub(crate) fn parse_view_transition_class_canonical(value: &[CV]) -> Option<String> {
    let items = solid(value);
    if items.is_empty() {
        return None;
    }
    if items.len() == 1 && items[0].ident().is_some_and(|w| w.eq_ignore_ascii_case("none")) {
        return Some("none".into());
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let ident = item.ident()?;
        if is_wide_keyword(ident) || matches!(ident.to_ascii_lowercase().as_str(), "none" | "default") {
            return None;
        }
        out.push(css_escape_ident(ident));
    }
    Some(out.join(" "))
}

pub(crate) fn parse_view_transition_group_canonical(value: &[CV]) -> Option<String> {
    let items = solid(value);
    if items.len() != 1 {
        return None;
    }
    let ident = items[0].ident()?;
    if is_wide_keyword(ident) || ident.eq_ignore_ascii_case("default") {
        return None;
    }
    let low = ident.to_ascii_lowercase();
    if matches!(low.as_str(), "normal" | "contain" | "nearest") {
        return Some(low);
    }
    Some(css_escape_ident(ident))
}

fn parse_container_type_canonical(value: &[CV]) -> Option<String> {
    let items = solid(value);
    if items.is_empty() {
        return None;
    }
    if items.len() == 1 && items[0].ident().is_some_and(|w| w.eq_ignore_ascii_case("normal")) {
        return Some("normal".into());
    }
    let mut size: Option<&'static str> = None;
    let mut scroll_state = false;
    let mut anchored = false;
    for item in items {
        let w = item.ident()?.to_ascii_lowercase();
        match w.as_str() {
            "inline-size" if size.is_none() => size = Some("inline-size"),
            "size" if size.is_none() => size = Some("size"),
            "scroll-state" if !scroll_state => scroll_state = true,
            "anchored" if !anchored => anchored = true,
            _ => return None,
        }
    }
    let mut out = Vec::with_capacity(3);
    if let Some(s) = size {
        out.push(s);
    }
    if scroll_state {
        out.push("scroll-state");
    }
    if anchored {
        out.push("anchored");
    }
    (!out.is_empty()).then(|| out.join(" "))
}

/// CSS Conditional 5 §2.3: `container: <'container-name'> [ / <'container-type'> ]?`
/// Canonical serialization omits `/ normal`.
fn parse_container_canonical(value: &[CV]) -> Option<String> {
    let items = solid(value);
    if items.is_empty() {
        return None;
    }
    let mut slashes = items.iter().enumerate().filter(|(_, v)| **v == CV::Token(Token::Delim('/')));
    let slash_pos = slashes.next().map(|(i, _)| i);
    if slashes.next().is_some() {
        return None;
    }
    let (name_slice, type_slice) = match slash_pos {
        Some(pos) => (&items[..pos], Some(&items[pos + 1..])),
        None => (items.as_slice(), None),
    };
    let name_owned: Vec<CV> = name_slice.iter().map(|v| (*v).clone()).collect();
    let cname = parse_container_name_canonical(&name_owned)?;
    let Some(ts) = type_slice else {
        return Some(cname);
    };
    let type_owned: Vec<CV> = ts.iter().map(|v| (*v).clone()).collect();
    let ctype = parse_container_type_canonical(&type_owned)?;
    if ctype == "normal" {
        Some(cname)
    } else {
        Some(format!("{cname} / {ctype}"))
    }
}

fn parse_text_box_trim_word(w: &str) -> Option<&'static str> {
    if w.eq_ignore_ascii_case("none") {
        Some("none")
    } else if w.eq_ignore_ascii_case("trim-start") {
        Some("trim-start")
    } else if w.eq_ignore_ascii_case("trim-end") {
        Some("trim-end")
    } else if w.eq_ignore_ascii_case("trim-both") {
        Some("trim-both")
    } else {
        None
    }
}

/// CSS Inline 3 §3.2: `text-box-edge: auto | <text-edge>`
/// Returns the shortest canonical serialization.
pub(crate) fn parse_text_box_edge_words(words: &[&str]) -> Option<String> {
    match words.len() {
        1 => {
            let w = words[0];
            for kw in ["auto", "text", "ideographic", "ideographic-ink", "cap", "ex", "alphabetic"] {
                if w.eq_ignore_ascii_case(kw) {
                    return Some(kw.to_string());
                }
            }
            None
        }
        2 => {
            let over = ["text", "ideographic", "ideographic-ink", "cap", "ex"]
                .iter()
                .copied()
                .find(|kw| words[0].eq_ignore_ascii_case(kw))?;
            let under = ["text", "ideographic", "ideographic-ink", "alphabetic"]
                .iter()
                .copied()
                .find(|kw| words[1].eq_ignore_ascii_case(kw))?;
            Some(match (over, under) {
                (a, b) if a == b => a.to_string(),
                ("cap", "text") => "cap".to_string(),
                ("ex", "text") => "ex".to_string(),
                ("text", "alphabetic") => "alphabetic".to_string(),
                (a, b) => format!("{a} {b}"),
            })
        }
        _ => None,
    }
}

fn parse_text_box_edge_canonical(value: &[CV]) -> Option<String> {
    let items = solid(value);
    if items.is_empty() || items.len() > 2 {
        return None;
    }
    let mut words = Vec::with_capacity(items.len());
    for item in &items {
        words.push(item.ident()?);
    }
    parse_text_box_edge_words(&words)
}

/// CSS Filter Effects 1 §8 & Level 2 §3: `filter` / `backdrop-filter`.
/// Validates, normalizes defaults, rejects negative literals, clamps computed
/// values, and serializes in canonical CSSOM order.
fn parse_filter_canonical(
    value: &[CV],
    computed: Option<(&crate::values::Ctx, crate::values::Color, Option<crate::color::Rich>, bool)>,
) -> Option<String> {
    let items = solid(value);
    if items.is_empty() {
        return None;
    }
    if items.len() == 1 && items[0].ident().is_some_and(|w| w.eq_ignore_ascii_case("none")) {
        return Some("none".to_string());
    }
    let ctx = computed.map_or(&crate::values::NO_CTX, |(c, ..)| c);
    let is_length_unit = |u: &str| {
        matches!(
            u.to_ascii_lowercase().as_str(),
            "px" | "em" | "rem" | "ex" | "ch" | "cap" | "ic" | "lh" | "rlh"
                | "cm" | "mm" | "q" | "in" | "pt" | "pc"
                | "vw" | "vh" | "vi" | "vb" | "vmin" | "vmax"
                | "svw" | "svh" | "svi" | "svb" | "svmin" | "svmax"
                | "lvw" | "lvh" | "lvi" | "lvb" | "lvmin" | "lvmax"
                | "dvw" | "dvh" | "dvi" | "dvb" | "dvmin" | "dvmax"
                | "cqw" | "cqh" | "cqi" | "cqb" | "cqmin" | "cqmax"
        )
    };
    let parse_len_arg = |v: &CV, non_neg: bool| -> Option<String> {
        let one = std::slice::from_ref(v);
        match v {
            CV::Token(Token::Number(n, _)) if *n == 0.0 => Some("0px".to_string()),
            CV::Token(Token::Dimension(n, u)) if is_length_unit(u) => {
                if non_neg && *n < 0.0 {
                    return None;
                }
                if computed.is_some() {
                    let px = crate::values::parse_length(one, ctx)?.resolve(0.0);
                    let px = if non_neg { px.max(0.0) } else { px };
                    Some(format!("{}px", format_number(px)))
                } else {
                    Some(format!("{}{}", format_number(*n), u.to_ascii_lowercase()))
                }
            }
            CV::Function { name, .. } if is_math_function(name) => {
                let l = crate::values::parse_length(one, ctx)?;
                if l.has_percentage() {
                    return None;
                }
                if computed.is_some() {
                    let px = l.resolve(0.0);
                    let px = if non_neg { px.max(0.0) } else { px };
                    Some(format!("{}px", format_number(px)))
                } else if let Some((n, unit)) = folded_math(v) {
                    if unit == "%" || !n.is_finite() {
                        return None;
                    }
                    let n = if non_neg { n.max(0.0) } else { n };
                    if unit.is_empty() {
                        if n == 0.0 { Some("0px".to_string()) } else { None }
                    } else {
                        Some(format!("{}{}", format_number(n), unit))
                    }
                } else {
                    Some(token_text(v))
                }
            }
            _ => None,
        }
    };
    let parse_amount_arg = |args: &[CV], fn_name: &str, clamp_unit: bool| -> Option<String> {
        let a = solid(args);
        if a.is_empty() {
            return Some(format!("{fn_name}(1)"));
        }
        if a.len() != 1 {
            return None;
        }
        match &a[0] {
            CV::Token(Token::Number(n, _)) => {
                if *n < 0.0 {
                    return None;
                }
                if computed.is_some() {
                    let v = if clamp_unit { n.clamp(0.0, 1.0) } else { n.max(0.0) };
                    Some(format!("{fn_name}({})", format_number(v)))
                } else {
                    Some(format!("{fn_name}({})", format_number(*n)))
                }
            }
            CV::Token(Token::Percentage(p)) => {
                if *p < 0.0 {
                    return None;
                }
                if computed.is_some() {
                    let v = if clamp_unit { (p / 100.0).clamp(0.0, 1.0) } else { (p / 100.0).max(0.0) };
                    Some(format!("{fn_name}({})", format_number(v)))
                } else {
                    Some(format!("{fn_name}({}%)", format_number(*p)))
                }
            }
            CV::Function { name, .. } if is_math_function(name) => {
                let (n, unit) = crate::values::fold_constant_ctx(&a[0], ctx)?;
                if unit != "%" && !unit.is_empty() {
                    return None;
                }
                if computed.is_some() {
                    let raw = if unit == "%" { n / 100.0 } else { n };
                    let v = if clamp_unit { raw.clamp(0.0, 1.0) } else { raw.max(0.0) };
                    Some(format!("{fn_name}({})", format_number(v)))
                } else if unit == "%" {
                    Some(format!("{fn_name}(calc({}%))", format_number(n)))
                } else {
                    Some(format!("{fn_name}(calc({}))", format_number(n)))
                }
            }
            _ => None,
        }
    };
    let mut parts = Vec::with_capacity(items.len());
    for item in &items {
        match item {
            CV::Token(Token::Url(u)) => parts.push(format!("url({})", escape_string(u))),
            CV::Function { name, values: args } if name.eq_ignore_ascii_case("url") => {
                let a = solid(args);
                if a.len() != 1 {
                    return None;
                }
                match &a[0] {
                    CV::Token(Token::Str(s)) | CV::Token(Token::Url(s)) => parts.push(format!("url({})", escape_string(s))),
                    _ => return None,
                }
            }
            CV::Function { name, values: args } => {
                let lower = name.to_ascii_lowercase();
                let rendered = match lower.as_str() {
                    "blur" => {
                        let a = solid(args);
                        if a.is_empty() {
                            "blur(0px)".to_string()
                        } else if a.len() == 1 {
                            format!("blur({})", parse_len_arg(&a[0], true)?)
                        } else {
                            return None;
                        }
                    }
                    "brightness" | "contrast" | "saturate" => parse_amount_arg(args, &lower, false)?,
                    "grayscale" | "sepia" | "invert" | "opacity" => parse_amount_arg(args, &lower, true)?,
                    "hue-rotate" => {
                        let a = solid(args);
                        if a.is_empty() {
                            "hue-rotate(0deg)".to_string()
                        } else if a.len() == 1 {
                            match &a[0] {
                                CV::Token(Token::Number(n, _)) if *n == 0.0 => "hue-rotate(0deg)".to_string(),
                                CV::Token(Token::Dimension(n, u)) => {
                                    let ul = u.to_ascii_lowercase();
                                    let deg = match ul.as_str() {
                                        "deg" => *n,
                                        "rad" => n.to_degrees(),
                                        "grad" => *n * 0.9,
                                        "turn" => *n * 360.0,
                                        _ => return None,
                                    };
                                    if computed.is_some() {
                                        format!("hue-rotate({}deg)", format_number(deg))
                                    } else {
                                        format!("hue-rotate({}{})", format_number(*n), ul)
                                    }
                                }
                                CV::Function { name: fname, .. } if is_math_function(fname) => {
                                    let deg = crate::values::parse_angle(&a[0])?;
                                    if computed.is_some() {
                                        format!("hue-rotate({}deg)", format_number(deg))
                                    } else {
                                        format!("hue-rotate(calc({}deg))", format_number(deg))
                                    }
                                }
                                _ => return None,
                            }
                        } else {
                            return None;
                        }
                    }
                    "drop-shadow" => {
                        if args.iter().any(|c| *c == CV::Token(Token::Comma)) {
                            return None;
                        }
                        let a = solid(args);
                        if a.len() < 2 || a.len() > 4 {
                            return None;
                        }
                        let mut lengths: Vec<String> = Vec::with_capacity(3);
                        let mut lengths_ended = false;
                        let mut color_str: Option<String> = None;
                        for tok in &a {
                            if tok.ident().is_some_and(|w| w.eq_ignore_ascii_case("inset")) {
                                return None;
                            }
                            let is_blur = lengths.len() == 2;
                            if let Some(len_s) = parse_len_arg(tok, is_blur) {
                                if lengths_ended || lengths.len() >= 3 {
                                    return None;
                                }
                                lengths.push(len_s);
                            } else {
                                if color_str.is_some() {
                                    return None;
                                }
                                if !lengths.is_empty() {
                                    lengths_ended = true;
                                }
                                let one = std::slice::from_ref(tok);
                                if let Some((c_ctx, current, current_rich, dark)) = computed {
                                    let cctx = crate::color::ColorCtx {
                                        ctx: c_ctx,
                                        current: current_rich.unwrap_or_else(|| crate::color::Rich::from_color(current)),
                                        dark,
                                        accent: None,
                                    };
                                    if let Some(t) = modern_color_computed(tok, &cctx) {
                                        color_str = Some(t);
                                    } else {
                                        match crate::values::parse_color_scheme(one, dark)? {
                                            crate::values::ColorValue::Color(c) => color_str = Some(color_text(c)),
                                            crate::values::ColorValue::CurrentColor => {
                                                color_str = Some(current_rich.map(crate::color::to_css_computed).unwrap_or_else(|| color_text(current)));
                                            }
                                        }
                                    }
                                } else if let Some(t) = modern_color_specified(tok) {
                                    color_str = Some(t);
                                } else {
                                    match crate::values::parse_color(one)? {
                                        crate::values::ColorValue::Color(c) => color_str = Some(color_text(c)),
                                        crate::values::ColorValue::CurrentColor => color_str = Some("currentcolor".to_string()),
                                    }
                                }
                            }
                        }
                        if lengths.len() < 2 {
                            return None;
                        }
                        if let Some((_, current, current_rich, _)) = computed {
                            let col = color_str.unwrap_or_else(|| {
                                current_rich.map(crate::color::to_css_computed).unwrap_or_else(|| color_text(current))
                            });
                            if lengths.len() == 2 {
                                lengths.push("0px".to_string());
                            }
                            format!("drop-shadow({col} {} {} {})", lengths[0], lengths[1], lengths[2])
                        } else if let Some(col) = color_str {
                            format!("drop-shadow({col} {})", lengths.join(" "))
                        } else {
                            format!("drop-shadow({})", lengths.join(" "))
                        }
                    }
                    _ => return None,
                };
                parts.push(rendered);
            }
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// CSS Fonts 4 §8.1 / §8.4: `font-palette: normal | light | dark | <dashed-ident> | palette-mix(...)`
fn parse_font_palette_canonical(value: &[CV], ctx: Option<&crate::values::Ctx>) -> Option<String> {
    let items = solid(value);
    if items.len() != 1 {
        return None;
    }
    parse_font_palette_item(&items[0], ctx)
}

fn parse_font_palette_item(v: &CV, ctx: Option<&crate::values::Ctx>) -> Option<String> {
    match v {
        CV::Token(Token::Ident(id)) => {
            if id.starts_with("--") {
                Some(id.clone())
            } else {
                let low = id.to_ascii_lowercase();
                if matches!(low.as_str(), "normal" | "light" | "dark") {
                    Some(low)
                } else {
                    None
                }
            }
        }
        CV::Function { name, values } if name.eq_ignore_ascii_case("palette-mix") => {
            parse_palette_mix_canonical(values, ctx)
        }
        _ => None,
    }
}

/// CSS Fonts 4 §8.4: `palette-mix( [ in <color-interpolation-method> , ]? [ <font-palette-value> && <percentage [0,100]>? ]# )`
fn parse_palette_mix_canonical(values: &[CV], ctx: Option<&crate::values::Ctx>) -> Option<String> {
    let segments: Vec<Vec<&CV>> = values
        .split(|v| *v == CV::Token(Token::Comma))
        .map(|seg| seg.iter().filter(|v| !v.is_whitespace()).collect())
        .collect();
    if segments.is_empty() || segments.iter().any(|s| s.is_empty()) {
        return None;
    }
    let mut idx = 0usize;
    let mut color_space: Option<&'static str> = None;
    let mut hue_method: Option<&'static str> = None;
    if segments[0][0].ident().is_some_and(|w| w.eq_ignore_ascii_case("in")) {
        let seg = &segments[0];
        if seg.len() < 2 {
            return None;
        }
        let sp = seg[1].ident()?.to_ascii_lowercase();
        let (canonical_sp, polar) = match sp.as_str() {
            "srgb" => ("srgb", false),
            "srgb-linear" => ("srgb-linear", false),
            "display-p3" => ("display-p3", false),
            "display-p3-linear" => ("display-p3-linear", false),
            "a98-rgb" => ("a98-rgb", false),
            "prophoto-rgb" => ("prophoto-rgb", false),
            "rec2020" => ("rec2020", false),
            "lab" => ("lab", false),
            "oklab" => ("oklab", false),
            "xyz" | "xyz-d65" => ("xyz-d65", false),
            "xyz-d50" => ("xyz-d50", false),
            "hsl" => ("hsl", true),
            "hwb" => ("hwb", true),
            "lch" => ("lch", true),
            "oklch" => ("oklch", true),
            _ => return None,
        };
        if seg.len() == 2 {
            // No hue method.
        } else if polar && seg.len() == 4 && seg[3].ident().is_some_and(|w| w.eq_ignore_ascii_case("hue")) {
            let m = seg[2].ident()?.to_ascii_lowercase();
            hue_method = Some(match m.as_str() {
                "shorter" => "shorter",
                "longer" => "longer",
                "increasing" => "increasing",
                "decreasing" => "decreasing",
                _ => return None,
            });
        } else {
            return None;
        }
        color_space = Some(canonical_sp);
        idx = 1;
    }
    if idx >= segments.len() {
        return None;
    }
    enum MixPct {
        None,
        Literal(f64),
        Expr(String),
    }
    let parse_pct = |v: &CV| -> Option<MixPct> {
        match v {
            CV::Token(Token::Percentage(p)) => {
                if *p >= 0.0 && *p <= 100.0 && p.is_finite() {
                    Some(MixPct::Literal(*p as f64))
                } else {
                    None
                }
            }
            CV::Function { name, .. } if is_math_function(name) => {
                if let Some(c) = ctx {
                    if let Some((n, "%")) = crate::values::fold_constant_ctx(v, c) {
                        if n.is_finite() {
                            return Some(MixPct::Literal((n as f64).clamp(0.0, 100.0)));
                        }
                    }
                }
                Some(MixPct::Expr(serialize(v, false)))
            }
            _ => None,
        }
    };
    let mut items: Vec<(String, MixPct)> = Vec::with_capacity(segments.len() - idx);
    for seg in &segments[idx..] {
        match seg.as_slice() {
            [a] => {
                let pal = parse_font_palette_item(a, ctx)?;
                items.push((pal, MixPct::None));
            }
            [a, b] => {
                if let (Some(pal), Some(pct)) = (parse_font_palette_item(a, ctx), parse_pct(b)) {
                    items.push((pal, pct));
                } else if let (Some(pct), Some(pal)) = (parse_pct(a), parse_font_palette_item(b, ctx)) {
                    items.push((pal, pct));
                } else {
                    return None;
                }
            }
            _ => return None,
        }
    }
    let n = items.len();
    let has_expr = items.iter().any(|(_, p)| matches!(p, MixPct::Expr(_)));
    let pct_texts: Vec<Option<String>> = if has_expr {
        items
            .iter()
            .map(|(_, p)| match p {
                MixPct::None => None,
                MixPct::Literal(x) => Some(format!("{}%", format_number(*x as f32))),
                MixPct::Expr(s) => Some(s.clone()),
            })
            .collect()
    } else {
        let mut vals: Vec<Option<f64>> = items
            .iter()
            .map(|(_, p)| match p {
                MixPct::Literal(x) => Some(*x),
                _ => None,
            })
            .collect();
        let spec_sum: f64 = vals.iter().filter_map(|x| *x).sum();
        let unspec = vals.iter().filter(|x| x.is_none()).count();
        if unspec > 0 && unspec < n {
            let fill = ((100.0 - spec_sum) / unspec as f64).max(0.0);
            for v in &mut vals {
                if v.is_none() {
                    *v = Some(fill);
                }
            }
        }
        let omit_all = if vals.iter().all(|x| x.is_none()) {
            true
        } else if n == 1 {
            vals[0].is_some_and(|x| (x - 100.0).abs() < 1e-6)
        } else if n == 2 {
            vals.iter().all(|x| x.is_some_and(|v| (v - 50.0).abs() < 1e-6))
        } else {
            false
        };
        if omit_all {
            vec![None; n]
        } else {
            vals.into_iter()
                .map(|v| v.map(|x| format!("{}%", format_number(x as f32))))
                .collect()
        }
    };
    let mut out = String::from("palette-mix(");
    if let Some(sp) = color_space.filter(|s| *s != "oklab") {
        out.push_str("in ");
        out.push_str(sp);
        if let Some(m) = hue_method.filter(|m| *m != "shorter") {
            out.push(' ');
            out.push_str(m);
            out.push_str(" hue");
        }
        out.push_str(", ");
    }
    for (i, ((pal, _), pct)) in items.iter().zip(pct_texts).enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(pal);
        if let Some(p) = pct {
            out.push(' ');
            out.push_str(&p);
        }
    }
    out.push(')');
    Some(out)
}

/// CSS Inline 3 §6.3: `text-box: normal | <'text-box-trim'> || <'text-box-edge'>`
/// Returns `(trim_kw, canonical_edge)` for shorthand expansion and serialization.
pub(crate) fn parse_text_box_shorthand_parts(value: &[CV]) -> Option<(&'static str, String)> {
    let items = solid(value);
    if items.is_empty() || items.len() > 3 {
        return None;
    }
    let mut words = Vec::with_capacity(items.len());
    for item in &items {
        words.push(item.ident()?);
    }
    if words.len() == 1 && words[0].eq_ignore_ascii_case("normal") {
        return Some(("none", "auto".to_string()));
    }
    if let Some(trim) = parse_text_box_trim_word(words[0]) {
        if words.len() == 1 {
            return Some((trim, "auto".to_string()));
        }
        let edge = parse_text_box_edge_words(&words[1..])?;
        return Some((trim, edge));
    }
    if words.len() >= 2 {
        if let Some(trim) = parse_text_box_trim_word(words[words.len() - 1]) {
            let edge = parse_text_box_edge_words(&words[..words.len() - 1])?;
            return Some((trim, edge));
        }
    }
    let edge = parse_text_box_edge_words(&words)?;
    Some(("trim-both", edge))
}

fn parse_text_box_canonical(value: &[CV]) -> Option<String> {
    let (trim, edge) = parse_text_box_shorthand_parts(value)?;
    Some(match (trim, edge.as_str()) {
        ("none", "auto") => "normal".to_string(),
        ("trim-both", "auto") => "trim-both".to_string(),
        ("trim-both", _) => edge,
        (_, "auto") => trim.to_string(),
        _ => format!("{trim} {edge}"),
    })
}

pub fn computed_with_scheme(
    property: &str,
    value: &[CV],
    ctx: &crate::values::Ctx,
    current: crate::values::Color,
    current_rich: Option<crate::color::Rich>,
    dark: bool,
) -> Option<String> {
    computed_with_accent(property, value, ctx, current, current_rich, dark, None)
}

pub fn computed_with_accent(
    property: &str,
    value: &[CV],
    ctx: &crate::values::Ctx,
    current: crate::values::Color,
    current_rich: Option<crate::color::Rich>,
    dark: bool,
    accent: Option<crate::values::Color>,
) -> Option<String> {
    if let Some(r) = crate::anchor::canonical(property, value, true) {
        return r;
    }
    if crate::gaps::is_gap_property(property) && !solid(value).iter().any(has_substitution) {
        if let Some(r) = crate::gaps::computed(property, value, ctx, current, dark) {
            return r;
        }
    }
    if let Some(r) = crate::corner_shape::computed(property, value, ctx) {
        return r;
    }
    if property == "transition" && !is_global_value(value) && valid(property, value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            if let Some(s) = canonical_transition(value, true) {
                return Some(s);
            }
        }
    }
    if property == "transition-property" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_transition_property_canonical(value);
        }
    }
    if matches!(property, "transition-timing-function" | "animation-timing-function") && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_timing_function_canonical(value, Some(ctx));
        }
    }
    if property == "animation" && !is_global_value(value) && valid(property, value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            if let Some(s) = canonical_animation(value, true) {
                return Some(s);
            }
        }
    }
    if property == "animation-name" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_animation_name_canonical(value);
        }
    }
    if property == "animation-composition" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_animation_composition_canonical(value);
        }
    }
    if matches!(property, "animation-range-start" | "animation-range-end") && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_animation_range_longhand_canonical(value, property == "animation-range-end", Some(ctx));
        }
    }
    if property == "animation-range" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_animation_range_shorthand_canonical(value, Some(ctx));
        }
    }
    if property == "display" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return crate::parse_display_canonical(value).map(str::to_string);
        }
    }
    if property == "contain" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_contain_canonical(value, true);
        }
    }
    if property == "aspect-ratio" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_aspect_ratio_canonical(value);
        }
    }
    if matches!(
        property,
        "contain-intrinsic-size"
            | "contain-intrinsic-width"
            | "contain-intrinsic-height"
            | "contain-intrinsic-inline-size"
            | "contain-intrinsic-block-size"
    ) && !is_global_value(value)
    {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            if let Some(s) = parse_contain_intrinsic_canonical(property, value, Some(ctx)) {
                return Some(s);
            }
        }
    }
    if property == "will-change" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_will_change_canonical(value);
        }
    }
    if property == "container-name" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_container_name_canonical(value);
        }
    }
    if property == "container-type" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_container_type_canonical(value);
        }
    }
    if property == "view-transition-name" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_view_transition_name_canonical(value);
        }
    }
    if property == "view-transition-class" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_view_transition_class_canonical(value);
        }
    }
    if property == "view-transition-group" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_view_transition_group_canonical(value);
        }
    }
    if property == "container" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_container_canonical(value);
        }
    }
    if property == "text-box-edge" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_text_box_edge_canonical(value);
        }
    }
    if property == "text-box" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_text_box_canonical(value);
        }
    }
    if property == "ruby-overhang" && !is_global_value(value) {
        let items = solid(value);
        if items.len() == 1 && !items.iter().any(has_substitution) {
            if let Some(k) = items[0].ident() {
                return match k.to_ascii_lowercase().as_str() {
                    "auto" => Some("auto".into()),
                    "spaces" | "none" => Some("spaces".into()),
                    _ => None,
                };
            }
            return None;
        }
    }
    if property == "ruby-position" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            let mut alt = false;
            let mut pos: Option<&str> = None;
            let mut ic = false;
            for v in &items {
                let k = v.ident()?.to_ascii_lowercase();
                match k.as_str() {
                    "alternate" => {
                        if alt || ic { return None; }
                        alt = true;
                    }
                    "over" => {
                        if pos.is_some() || ic { return None; }
                        pos = Some("over");
                    }
                    "under" => {
                        if pos.is_some() || ic { return None; }
                        pos = Some("under");
                    }
                    "inter-character" => {
                        if items.len() != 1 { return None; }
                        ic = true;
                    }
                    _ => return None,
                }
            }
            if ic {
                return Some("inter-character".into());
            }
            return match (alt, pos) {
                (true, None) | (true, Some("over")) => Some("alternate".into()),
                (true, Some("under")) => Some("alternate under".into()),
                (false, Some("over")) => Some("over".into()),
                (false, Some("under")) => Some("under".into()),
                _ => None,
            };
        }
    }
    if property == "margin-trim" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            if items.len() == 1 {
                let k = items[0].ident()?.to_ascii_lowercase();
                return match k.as_str() {
                    "none" => Some("none".into()),
                    "block" => Some("block".into()),
                    "block-start" => Some("block-start".into()),
                    "block-end" => Some("block-end".into()),
                    _ => None,
                };
            }
            if items.len() == 2 {
                let a = items[0].ident()?.to_ascii_lowercase();
                let b = items[1].ident()?.to_ascii_lowercase();
                if (a == "block-start" && b == "block-end") || (a == "block-end" && b == "block-start") {
                    return Some("block".into());
                }
            }
            return None;
        }
    }
    if matches!(property, "counter-reset" | "counter-increment" | "counter-set") && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_counter_prop_canonical(property, value, Some(ctx));
        }
    }
    if property == "font-palette" && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_font_palette_canonical(value, Some(ctx));
        }
    }
    if matches!(property, "filter" | "backdrop-filter" | "-webkit-backdrop-filter") && !is_global_value(value) {
        let items = solid(value);
        if !items.is_empty() && !items.iter().any(has_substitution) {
            return parse_filter_canonical(value, Some((ctx, current, current_rich, dark)));
        }
    }
    let colors = takes_color_keywords(property);
    let cctx = crate::color::ColorCtx {
        ctx,
        current: current_rich.unwrap_or_else(|| crate::color::Rich::from_color(current)),
        dark,
        accent: accent.map(crate::color::Rich::from_color),
    };
    let item = |v: &CV, zero_px: bool| computed_item(v, zero_px, colors, ctx, current, current_rich, &cctx);
    let text = canonical_with(property, &percentages_as_numbers(property, value), &item)?;
    // Shadows compute with every length and a colour (CSS Backgrounds 3 §7.1).
    let text = match property {
        "box-shadow" | "text-shadow" if !is_global_value(value) => {
            let count = if property == "box-shadow" { 4 } else { 3 };
            let current = color_text(current);
            per_layer(&text, &|w| canonical_shadow(w, Some((&current, count))))
        }
        "caret-color" if !is_global_value(value) => {
            let cur = color_text(current);
            let mut toks = split_top(&text, ' ');
            if toks.len() == 2 && toks[1] == "auto" {
                toks.pop();
            }
            for t in &mut toks {
                if t == "auto" {
                    *t = cur.clone();
                }
            }
            toks.join(" ")
        }
        "font-size-adjust" if !is_global_value(value) => {
            let toks: Vec<&str> = text.split_ascii_whitespace().collect();
            match toks.as_slice() {
                ["none"] => "none".to_string(),
                [v] | [_, v] => {
                    let metric = if toks.len() == 2 { toks[0] } else { "ex-height" };
                    let num_str = if *v == "from-font" {
                        let ratio = match metric {
                            "ex-height" | "cap-height" => {
                                if ctx.ex > 0.0 && ctx.font_size > 0.0 {
                                    ctx.ex / ctx.font_size
                                } else {
                                    0.5
                                }
                            }
                            "ch-width" => {
                                if ctx.ch > 0.0 && ctx.font_size > 0.0 {
                                    ctx.ch / ctx.font_size
                                } else {
                                    0.5
                                }
                            }
                            "ic-width" | "ic-height" => 1.0,
                            _ => 0.5,
                        };
                        format_number(ratio.max(0.0))
                    } else if let Ok(n) = v.parse::<f32>() {
                        format_number(n.max(0.0))
                    } else {
                        clamp_non_negative_token(v)
                    };
                    if metric == "ex-height" {
                        num_str
                    } else {
                        format!("{metric} {num_str}")
                    }
                }
                _ => text,
            }
        }
        _ => text,
    };
    Some(computed_shape(property, text))
}

/// Computed forms that differ from the specified one in shape, not only
/// in units: positions as percentages (CSS Backgrounds 3 §3.6), `scale`
/// with its repeated values dropped (Transforms 2 §5.1).
fn computed_shape(property: &str, text: String) -> String {
    let position_word = |w: &str| match w {
        "left" | "top" => Some("0%"),
        "center" => Some("50%"),
        "right" | "bottom" => Some("100%"),
        _ => None,
    };
    match property {
        "object-position" => {
            let words: Vec<&str> = text.split(' ').collect();
            let kw_pct = |w: &str| match w {
                "left" | "top" | "x-start" | "y-start" => Some(0.0_f32),
                "center" => Some(50.0_f32),
                "right" | "bottom" | "x-end" | "y-end" => Some(100.0_f32),
                _ => None,
            };
            let resolve_edge = |edge: &str, off: &str| -> String {
                let from_end = matches!(edge, "right" | "bottom" | "x-end" | "y-end");
                if !from_end {
                    return off.to_string();
                }
                if let Some(p) = off.strip_suffix('%').and_then(|s| s.parse::<f32>().ok()) {
                    format!("{}%", format_number(100.0 - p))
                } else if let Some(neg) = off.strip_prefix('-') {
                    format!("calc(100% + {neg})")
                } else {
                    format!("calc(100% - {off})")
                }
            };
            match words.as_slice() {
                [a] => {
                    if matches!(*a, "top" | "bottom" | "y-start" | "y-end") {
                        format!("50% {}%", format_number(kw_pct(a).unwrap_or(50.0)))
                    } else if let Some(p) = kw_pct(a) {
                        format!("{}% 50%", format_number(p))
                    } else {
                        format!("{a} 50%")
                    }
                }
                [a, b] => {
                    let xa = kw_pct(a).map(|p| format!("{}%", format_number(p))).unwrap_or_else(|| (*a).to_string());
                    let yb = kw_pct(b).map(|p| format!("{}%", format_number(p))).unwrap_or_else(|| (*b).to_string());
                    format!("{xa} {yb}")
                }
                [e1, o1, e2, o2] => format!("{} {}", resolve_edge(e1, o1), resolve_edge(e2, o2)),
                _ => text,
            }
        }
        "background-position" | "mask-position" => {
            let is_vert = |w: &str| matches!(w, "top" | "bottom" | "y-start" | "y-end");
            let is_horiz = |w: &str| matches!(w, "left" | "right" | "x-start" | "x-end");
            let kw_pct = |w: &str| match w {
                "left" | "top" | "x-start" | "y-start" => Some("0%"),
                "center" => Some("50%"),
                "right" | "bottom" | "x-end" | "y-end" => Some("100%"),
                _ => None,
            };
            let resolve_edge = |edge: &str, off: &str| -> String {
                let from_end = matches!(edge, "right" | "bottom" | "x-end" | "y-end");
                if !from_end {
                    return off.to_string();
                }
                if let Some(p) = off.strip_suffix('%').and_then(|s| s.parse::<f32>().ok()) {
                    format!("{}%", format_number(100.0 - p))
                } else if let Some(neg) = off.strip_prefix('-') {
                    format!("calc(100% + {neg})")
                } else {
                    format!("calc(100% - {off})")
                }
            };
            let layers: Vec<String> = split_top(&text, ',')
                .into_iter()
                .map(|layer| {
                    let words = split_top(&layer, ' ');
                    let ws: Vec<&str> = words.iter().map(String::as_str).collect();
                    match ws.as_slice() {
                        [a] => {
                            if is_vert(a) {
                                format!("50% {}", kw_pct(a).unwrap_or(a))
                            } else {
                                format!("{} 50%", kw_pct(a).unwrap_or(a))
                            }
                        }
                        [a, b] => {
                            let (x, y) = if is_vert(a) || is_horiz(b) { (*b, *a) } else { (*a, *b) };
                            format!("{} {}", kw_pct(x).unwrap_or(x), kw_pct(y).unwrap_or(y))
                        }
                        [a, b, c] => {
                            if is_horiz(a) && kw_pct(b).is_none() {
                                format!("{} {}", resolve_edge(a, b), kw_pct(c).unwrap_or(c))
                            } else if is_vert(a) && kw_pct(b).is_none() {
                                format!("{} {}", kw_pct(c).unwrap_or(c), resolve_edge(a, b))
                            } else if is_horiz(b) && kw_pct(c).is_none() {
                                format!("{} {}", resolve_edge(b, c), kw_pct(a).unwrap_or(a))
                            } else if is_vert(b) && kw_pct(c).is_none() {
                                format!("{} {}", kw_pct(a).unwrap_or(a), resolve_edge(b, c))
                            } else {
                                layer
                            }
                        }
                        [e1, o1, e2, o2] => {
                            if is_vert(e1) && is_horiz(e2) {
                                format!("{} {}", resolve_edge(e2, o2), resolve_edge(e1, o1))
                            } else {
                                format!("{} {}", resolve_edge(e1, o1), resolve_edge(e2, o2))
                            }
                        }
                        _ => layer,
                    }
                })
                .collect();
            layers.join(", ")
        }
        "offset-position" | "offset-anchor" => {
            if matches!(text.as_str(), "auto" | "normal") {
                text
            } else {
                let words = split_top(&text, ' ');
                let is_vert = |w: &str| matches!(w, "top" | "bottom" | "y-start" | "y-end");
                let is_horiz = |w: &str| matches!(w, "left" | "right" | "x-start" | "x-end");
                let kw_pct = |w: &str| match w {
                    "left" | "top" | "x-start" | "y-start" => Some("0%"),
                    "center" => Some("50%"),
                    "right" | "bottom" | "x-end" | "y-end" => Some("100%"),
                    _ => None,
                };
                let resolve_edge = |edge: &str, off: &str| -> String {
                    let from_end = matches!(edge, "right" | "bottom" | "x-end" | "y-end");
                    if !from_end {
                        return off.to_string();
                    }
                    if let Some(p) = off.strip_suffix('%').and_then(|s| s.parse::<f32>().ok()) {
                        format!("{}%", format_number(100.0 - p))
                    } else if let Some(neg) = off.strip_prefix('-') {
                        format!("calc(100% + {neg})")
                    } else {
                        format!("calc(100% - {off})")
                    }
                };
                let ws: Vec<&str> = words.iter().map(String::as_str).collect();
                match ws.as_slice() {
                    [a] => {
                        if is_vert(a) {
                            format!("50% {}", kw_pct(a).unwrap_or(a))
                        } else {
                            format!("{} 50%", kw_pct(a).unwrap_or(a))
                        }
                    }
                    [a, b] => {
                        let (x, y) = if is_vert(a) || is_horiz(b) { (*b, *a) } else { (*a, *b) };
                        format!("{} {}", kw_pct(x).unwrap_or(x), kw_pct(y).unwrap_or(y))
                    }
                    [a, b, c] => {
                        if is_horiz(a) && kw_pct(b).is_none() {
                            format!("{} {}", resolve_edge(a, b), kw_pct(c).unwrap_or(c))
                        } else if is_vert(a) && kw_pct(b).is_none() {
                            format!("{} {}", kw_pct(c).unwrap_or(c), resolve_edge(a, b))
                        } else if is_horiz(b) && kw_pct(c).is_none() {
                            format!("{} {}", resolve_edge(b, c), kw_pct(a).unwrap_or(a))
                        } else if is_vert(b) && kw_pct(c).is_none() {
                            format!("{} {}", kw_pct(a).unwrap_or(a), resolve_edge(b, c))
                        } else {
                            text
                        }
                    }
                    [e1, o1, e2, o2] => {
                        if is_vert(e1) && is_horiz(e2) {
                            format!("{} {}", resolve_edge(e2, o2), resolve_edge(e1, o1))
                        } else {
                            format!("{} {}", resolve_edge(e1, o1), resolve_edge(e2, o2))
                        }
                    }
                    _ => text,
                }
            }
        }
        "offset-rotate" => {
            let words: Vec<&str> = text.split_ascii_whitespace().collect();
            match words.as_slice() {
                ["reverse"] => "auto 180deg".to_string(),
                ["reverse", ang] => {
                    if let Some(deg) = ang.strip_suffix("deg").and_then(|s| s.parse::<f32>().ok()) {
                        let sum = deg + 180.0;
                        if sum == 0.0 {
                            "auto".to_string()
                        } else {
                            format!("auto {}deg", format_number(sum))
                        }
                    } else {
                        text
                    }
                }
                ["auto", "0deg"] => "auto".to_string(),
                _ => text,
            }
        }
        "background-position-x" | "background-position-y" | "mask-position-x" | "mask-position-y" => {
            split_top(&text, ',')
                .into_iter()
                .map(|layer| {
                    let words = split_top(&layer, ' ');
                    let ws: Vec<&str> = words.iter().map(String::as_str).collect();
                    match ws.as_slice() {
                        [w] => position_word(w).unwrap_or(w).to_string(),
                        [edge, off] => {
                            let from_end = matches!(*edge, "right" | "bottom" | "x-end" | "y-end");
                            if !from_end {
                                (*off).to_string()
                            } else if let Some(p) = off.strip_suffix('%').and_then(|s| s.parse::<f32>().ok()) {
                                format!("{}%", format_number(100.0 - p))
                            } else if let Some(neg) = off.strip_prefix('-') {
                                format!("calc(100% + {neg})")
                            } else {
                                format!("calc(100% - {off})")
                            }
                        }
                        _ => layer,
                    }
                })
                .collect::<Vec<_>>()
                .join(", ")
        }
        "background-size" | "mask-size" => per_layer(&text, &|words| words.iter().map(|w| clamp_non_negative_token(w)).collect()),
        "background-image" | "mask-image" | "background" | "mask" | "-webkit-mask" | "border-image-source" | "border-image" => canonicalize_gradients_in_text(&text, true),
        "clip-path" | "offset-path" | "object-view-box" => computed_clip_path(&text, false),
        "shape-outside" => {
            let low = text.to_ascii_lowercase();
            if low.contains("linear-gradient(") || low.contains("radial-gradient(") || low.contains("conic-gradient(") {
                canonicalize_gradients_in_text(&text, true)
            } else {
                computed_clip_path(&text, true)
            }
        }
        "border-shape" => computed_border_shape(&text),
        "shape-image-threshold" => {
            if let Ok(n) = text.trim().parse::<f32>() {
                format_number(n.clamp(0.0, 1.0))
            } else {
                text
            }
        }
        "text-justify" if text == "distribute" => "inter-character".into(),
        "text-fit" => {
            let words: Vec<&str> = text.split(' ').filter(|w| *w != "consistent").collect();
            words.join(" ")
        }
        "hyphenate-limit-chars" => {
            let mut parts: Vec<String> = text
                .split(' ')
                .map(|w| {
                    if let Ok(n) = w.parse::<f64>() {
                        if n.is_finite() {
                            return format!("{}", (n + 0.5).floor() as i64);
                        }
                    }
                    w.to_string()
                })
                .collect();
            if parts.len() == 3 && parts[2] == parts[1] {
                parts.pop();
            }
            if parts.len() == 2 && parts[0] == "auto" && parts[1] == "auto" {
                parts.pop();
            }
            parts.join(" ")
        }
        "hyphenate-limit-lines" => {
            if let Ok(n) = text.trim().parse::<f64>() {
                if n.is_finite() {
                    format!("{}", ((n + 0.5).floor() as i64).max(0))
                } else {
                    text
                }
            } else {
                text
            }
        }
        // `oblique 0deg` is `normal`, and oblique angles clamp to [-90deg, 90deg] (CSS Fonts 4 §2.4).
        "font-style" => {
            if let Some(rest) = text.strip_prefix("oblique ") {
                if let Some(deg) = rest.strip_suffix("deg").and_then(|n| n.parse::<f32>().ok()) {
                    let c = deg.clamp(-90.0, 90.0);
                    return if c == 0.0 { "normal".into() } else { format!("oblique {}deg", format_number(c)) };
                }
            }
            text
        }
        "font-width" | "font-stretch" => match text.as_str() {
            "ultra-condensed" => "50%".into(),
            "extra-condensed" => "62.5%".into(),
            "condensed" => "75%".into(),
            "semi-condensed" => "87.5%".into(),
            "normal" => "100%".into(),
            "semi-expanded" => "112.5%".into(),
            "expanded" => "125%".into(),
            "extra-expanded" => "150%".into(),
            "ultra-expanded" => "200%".into(),
            _ => clamp_non_negative_token(&text),
        },
        "font-feature-settings" if text != "normal" => {
            let mut map: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
            for entry in text.split(", ") {
                let entry = entry.trim();
                let mut it = entry.split(' ');
                let tag = it.next().unwrap_or(entry);
                let norm = match it.next() {
                    Some("1") | Some("on") | None => tag.to_string(),
                    Some("off") => format!("{tag} 0"),
                    Some(v) => format!("{tag} {v}"),
                };
                map.insert(tag.to_string(), norm);
            }
            map.into_values().collect::<Vec<_>>().join(", ")
        }
        "font-variation-settings" if text != "normal" => {
            let mut map: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
            for entry in text.split(", ") {
                let entry = entry.trim();
                let tag = entry.split(' ').next().unwrap_or(entry).to_string();
                map.insert(tag, entry.to_string());
            }
            map.into_values().collect::<Vec<_>>().join(", ")
        }
        // A math function's result is clamped to the property's range
        // (CSS Values 4 §10.12): sizes, paddings and gaps are never negative.
        p if NON_NEGATIVE.contains(&p) => clamp_non_negative_tokens(&text),
        "flex-line-count" | "orphans" | "widows" | "column-count" => {
            if let Ok(n) = text.trim().parse::<f64>() {
                if n.is_finite() {
                    format!("{}", ((n + 0.5).floor() as i64).max(1))
                } else {
                    "1".into()
                }
            } else {
                text
            }
        }
        "z-index" | "order" | "line-clamp" | "max-lines" | "reading-order" => {
            if let Ok(n) = text.trim().parse::<f64>() {
                if n.is_finite() {
                    format!("{}", (n + 0.5).floor() as i64)
                } else {
                    text
                }
            } else {
                text
            }
        }
        "scale" => {
            let parts: Vec<String> = text
                .split(' ')
                .map(|w| {
                    if let Some(p) = w.strip_suffix('%').and_then(|n| n.parse::<f32>().ok()) {
                        format_number(p / 100.0)
                    } else {
                        w.to_string()
                    }
                })
                .collect();
            canonical_scale(parts).join(" ")
        }
        "translate" => canonical_translate(split_top(&text, ' ')).join(" "),
        "rotate" => canonical_rotate(split_top(&text, ' ')).join(" "),
        _ => text,
    }
}

fn clamp_non_negative_tokens(text: &str) -> String {
    text.split(", ")
        .map(|layer| {
            layer
                .split(' ')
                .map(|w| {
                    if w.starts_with('-') && w.ends_with("px") && w[1..w.len() - 2].parse::<f32>().is_ok() {
                        "0px"
                    } else if w.starts_with('-') && w.ends_with('%') && w[1..w.len() - 1].parse::<f32>().is_ok() {
                        "0%"
                    } else if w.starts_with('-') && w[1..].parse::<f32>().is_ok() {
                        "0"
                    } else {
                        w
                    }
                })
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Whether bare words in the property's value can be colour names, as
/// opposed to font families, animation names, grid areas and the like.
fn takes_color_keywords(property: &str) -> bool {
    const PARTS: [&str; 14] = ["color", "shadow", "border", "outline", "background", "text-decoration", "text-emphasis", "column-rule", "fill", "stroke", "caret", "scrollbar", "flood", "lighting"];
    PARTS.iter().any(|p| property.contains(p)) && !property.ends_with("-style") && !property.ends_with("-width") && property != "background-image" && !property.starts_with("border-image")
}

fn color_text(c: crate::values::Color) -> String {
    if c.a == 255 {
        format!("rgb({}, {}, {})", c.r, c.g, c.b)
    } else {
        format!("rgba({}, {}, {}, {})", c.r, c.g, c.b, format_alpha(c.a))
    }
}

fn computed_item(
    v: &CV,
    zero_px: bool,
    colors: bool,
    ctx: &crate::values::Ctx,
    current: crate::values::Color,
    current_rich: Option<crate::color::Rich>,
    cctx: &crate::color::ColorCtx<'_>,
) -> String {
    use crate::values::{parse_color_scheme, parse_length, ColorValue, Length};
    let one = std::slice::from_ref(v);
    let color_like = match v {
        CV::Token(Token::Ident(_)) => colors,
        CV::Token(Token::Hash(..)) => true,
        CV::Function { name, .. } => !is_math_function(name),
        _ => false,
    };
    if color_like {
        if let Some(text) = modern_color_computed(v, cctx) {
            return text;
        }
        if let CV::Token(Token::Ident(name)) = v {
            if name.eq_ignore_ascii_case("accentcolor") || name.eq_ignore_ascii_case("accentcolortext") {
                if let Some(r) = crate::color::parse_rich_ctx(v, cctx) {
                    return color_text(r.to_color());
                }
            }
        }
        match parse_color_scheme(one, cctx.dark) {
            Some(ColorValue::Color(c)) => return color_text(c),
            Some(ColorValue::CurrentColor) => {
                return current_rich.map(crate::color::to_css_computed).unwrap_or_else(|| color_text(current));
            }
            None => {}
        }
    }
    if let CV::Token(Token::Dimension(n, u)) = v {
        match u.to_ascii_lowercase().as_str() {
            "x" | "dppx" => return format!("{}dppx", format_number(*n)),
            "dpi" => return format!("{}dppx", format_number(*n / 96.0)),
            "dpcm" => return format!("{}dppx", format_number(*n * (2.54 / 96.0))),
            "s" => return format!("{}s", format_number(*n)),
            "ms" => return format!("{}s", format_number(*n / 1000.0)),
            _ => {}
        }
    }
    // Angles compute to degrees, math functions of angles included.
    let angle_like = match v {
        CV::Token(Token::Dimension(_, u)) => ["grad", "rad", "turn"].iter().any(|a| u.eq_ignore_ascii_case(a)),
        CV::Function { name, .. } => is_math_function(name),
        _ => false,
    };
    if angle_like && !matches!(v, CV::Token(Token::Number(..))) {
        if let Some(deg) = crate::values::parse_angle_in(v, ctx).filter(|_| crate::values::parse_length(one, ctx).is_none()) {
            return format!("{}deg", format_number(deg));
        }
    }
    if let Some((n, unit)) = folded_math(v) {
        if unit != "%" && n.is_finite() {
            if unit.eq_ignore_ascii_case("ms") {
                return format!("{}s", format_number(n / 1000.0));
            }
            return format!("{}{unit}", format_number(n));
        }
    }
    if matches!(v, CV::Function { name, .. } if is_math_function(name)) {
        if let Some((n, unit)) = crate::values::fold_constant_ctx(v, ctx) {
            if unit != "%" {
                let finite = if n.is_nan() {
                    0.0
                } else if n.is_infinite() {
                    if n > 0.0 { 3.40282e38_f32 } else { -3.40282e38_f32 }
                } else {
                    n
                };
                if unit.eq_ignore_ascii_case("ms") {
                    return format!("{}s", format_number(finite / 1000.0));
                }
                return format!("{}{unit}", format_number(finite));
            } else if n.is_nan() {
                return "0%".into();
            } else if n.is_infinite() {
                let finite = if n > 0.0 { 3.40282e38_f32 } else { -3.40282e38_f32 };
                return format!("{}%", format_number(finite));
            }
        }
    }
    let length_like = match v {
        CV::Token(Token::Dimension(..)) => true,
        CV::Function { name, .. } => is_math_function(name),
        _ => false,
    };
    if length_like {
        if let Some(Length::Lin(l)) = parse_length(one, ctx) {
            if !l.has_pct && l.pct == 0.0 {
                return format!("{}px", format_number(l.px));
            }
            if l.px == 0.0 {
                return format!("{}%", format_number(l.pct));
            }
            return if l.px < 0.0 {
                format!("calc({}% - {}px)", format_number(l.pct), format_number(-l.px))
            } else {
                format!("calc({}% + {}px)", format_number(l.pct), format_number(l.px))
            };
        }
        if let CV::Function { name, values } = v {
            if name.eq_ignore_ascii_case("min")
                || name.eq_ignore_ascii_case("max")
                || name.eq_ignore_ascii_case("clamp")
            {
                let parts: Vec<&[CV]> = values.split(|x| *x == CV::Token(Token::Comma)).collect();
                let fmt_arg = |arg: &[CV]| -> String {
                    let wrapped = [CV::Function { name: "calc".into(), values: arg.to_vec() }];
                    if let Some(Length::Lin(l)) = parse_length(&wrapped, ctx) {
                        if !l.has_pct && l.pct == 0.0 {
                            return format!("{}px", format_number(l.px));
                        }
                        if l.px == 0.0 {
                            return format!("{}%", format_number(l.pct));
                        }
                        return if l.px < 0.0 {
                            format!("{}% - {}px", format_number(l.pct), format_number(-l.px))
                        } else {
                            format!("{}% + {}px", format_number(l.pct), format_number(l.px))
                        };
                    }
                    serialize_math_arg(arg)
                };
                if parts.len() == 1 && !name.eq_ignore_ascii_case("clamp") {
                    return format!("calc({})", fmt_arg(parts[0]));
                }
                let args: Vec<String> = parts.iter().map(|p| fmt_arg(p)).collect();
                return format!("{}({})", name.to_ascii_lowercase(), args.join(", "));
            }
        }
    }
    match v {
        CV::Function { name, values } if name.eq_ignore_ascii_case("image-set") || name.eq_ignore_ascii_case("-webkit-image-set") => {
            let mut out = String::from("image-set(");
            for (idx, chunk) in values.split(|x| *x == CV::Token(Token::Comma)).enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                let items: Vec<&CV> = chunk.iter().filter(|x| !x.is_whitespace()).collect();
                let Some(&first) = items.first() else { continue };
                if let CV::Token(Token::Str(s)) = first {
                    out.push_str("url(\"");
                    for ch in s.chars() {
                        if ch == '"' || ch == '\\' {
                            out.push('\\');
                        }
                        out.push(ch);
                    }
                    out.push_str("\")");
                } else {
                    out.push_str(&computed_item(first, false, true, ctx, current, current_rich, cctx));
                }
                let mut res: Option<&CV> = None;
                let mut ty: Option<&CV> = None;
                for &inner in &items[1..] {
                    if matches!(inner, CV::Function { name, .. } if name.eq_ignore_ascii_case("type")) {
                        ty = Some(inner);
                    } else {
                        res = Some(inner);
                    }
                }
                out.push(' ');
                if let Some(r) = res {
                    let s = computed_item(r, false, true, ctx, current, current_rich, cctx);
                    if s.strip_suffix("dppx").and_then(|v| v.parse::<f32>().ok()).is_some_and(|n| n < 0.0) {
                        out.push_str("0dppx");
                    } else {
                        out.push_str(&s);
                    }
                } else {
                    out.push_str("1dppx");
                }
                if let Some(t) = ty {
                    out.push(' ');
                    out.push_str(&computed_item(t, false, true, ctx, current, current_rich, cctx));
                }
            }
            out.push(')');
            out
        }
        CV::Function { name, values } if name.eq_ignore_ascii_case("image") => {
            let mut out = String::from("image(");
            for (idx, chunk) in values.split(|x| *x == CV::Token(Token::Comma)).enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                let items: Vec<&CV> = chunk.iter().filter(|x| !x.is_whitespace()).collect();
                for (j, &inner) in items.iter().enumerate() {
                    if j > 0 {
                        out.push(' ');
                    }
                    if let CV::Token(Token::Str(s)) = inner {
                        out.push_str("url(\"");
                        for ch in s.chars() {
                            if ch == '"' || ch == '\\' {
                                out.push('\\');
                            }
                            out.push(ch);
                        }
                        out.push_str("\")");
                    } else {
                        out.push_str(&computed_item(inner, false, true, ctx, current, current_rich, cctx));
                    }
                }
            }
            out.push(')');
            out
        }
        CV::Function { name, values } if name.eq_ignore_ascii_case("cross-fade") => {
            let mut out = String::from("cross-fade(");
            for (idx, chunk) in values.split(|x| *x == CV::Token(Token::Comma)).enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                let items: Vec<&CV> = chunk.iter().filter(|x| !x.is_whitespace()).collect();
                let mut pct_str: Option<String> = None;
                let mut img_str: Option<String> = None;
                for &inner in &items {
                    let as_pct: Option<f32> = match inner {
                        CV::Token(Token::Percentage(p)) => Some(*p),
                        CV::Function { .. } => crate::values::fold_constant_ctx(inner, ctx)
                            .and_then(|(v, u)| (u == "%").then_some(v)),
                        _ => None,
                    };
                    if let Some(p) = as_pct {
                        let clamped = p.clamp(0.0, 100.0);
                        pct_str = Some(format!("{}%", format_number(clamped)));
                    } else {
                        img_str = Some(computed_item(inner, false, true, ctx, current, current_rich, cctx));
                    }
                }
                if let Some(img) = img_str {
                    out.push_str(&img);
                    if let Some(p) = pct_str {
                        out.push(' ');
                        out.push_str(&p);
                    }
                } else if let Some(p) = pct_str {
                    out.push_str(&p);
                }
            }
            out.push(')');
            out
        }
        CV::Function { name, values } if name.eq_ignore_ascii_case("src") => {
            let items: Vec<&CV> = values.iter().filter(|x| !x.is_whitespace()).collect();
            let resolved: Option<String> = match items.as_slice() {
                [CV::Token(Token::Str(s))] => Some(s.clone()),
                [CV::Function { name: fname, values: fvals }] if fname.eq_ignore_ascii_case("string") => {
                    let mut buf = String::new();
                    let mut ok = false;
                    for item in fvals.iter().filter(|x| !x.is_whitespace()) {
                        if let CV::Token(Token::Str(s)) = item {
                            buf.push_str(s);
                            ok = true;
                        } else {
                            ok = false;
                            break;
                        }
                    }
                    ok.then_some(buf)
                }
                _ => None,
            };
            if let Some(s) = resolved {
                let mut out = String::from("url(\"");
                for ch in s.chars() {
                    if ch == '"' || ch == '\\' {
                        out.push('\\');
                    }
                    out.push(ch);
                }
                out.push_str("\")");
                return out;
            }
            serialize(v, zero_px)
        }
        // Inside gradients, shadows lists and the like: the same, item by item.
        CV::Function { name, values } if !name.eq_ignore_ascii_case("url") && !is_math_function(name) => {
            let shape_zero_px = ["inset", "circle", "ellipse", "polygon", "rect", "xywh", "shape"].iter().any(|f| name.eq_ignore_ascii_case(f));
            let mut out = format!("{}(", function_name(name));
            let mut pending_space = false;
            for inner in values {
                match inner {
                    CV::Token(Token::Whitespace) => pending_space = true,
                    CV::Token(Token::Comma) => {
                        out.push_str(", ");
                        pending_space = false;
                    }
                    other => {
                        if pending_space && !out.ends_with('(') && !out.ends_with(", ") {
                            out.push(' ');
                        }
                        pending_space = false;
                        out.push_str(&computed_item(other, shape_zero_px, true, ctx, current, current_rich, cctx));
                    }
                }
            }
            out.push(')');
            out
        }
        other => serialize(other, zero_px),
    }
}

fn is_math_function(name: &str) -> bool {
    [
        "calc",
        "min",
        "max",
        "clamp",
        "round",
        "mod",
        "rem",
        "abs",
        "sign",
        "sin",
        "cos",
        "tan",
        "asin",
        "acos",
        "atan",
        "atan2",
        "pow",
        "sqrt",
        "hypot",
        "log",
        "exp",
        "sibling-index",
        "sibling-count",
    ]
    .iter()
    .any(|f| name.eq_ignore_ascii_case(f))
}

fn canonical_with(property: &str, value: &[CV], item: &dyn Fn(&CV, bool) -> String) -> Option<String> {
    if property.starts_with("--") || value.len() > MAX_CHECKED || !valid(property, value) {
        return None;
    }
    let items = solid(value);
    if items.iter().any(has_substitution) {
        return None;
    }
    let zero_px = LENGTH_ZERO.contains(&property);
    let mut parts: Vec<String> = Vec::new();
    let mut seps: Vec<&str> = Vec::new();
    let mut prev_sep = true;
    for v in value {
        match v {
            CV::Token(Token::Whitespace) => {
                if !prev_sep {
                    seps.push(" ");
                    prev_sep = true;
                }
            }
            CV::Token(Token::Comma) => {
                if let Some(last) = seps.last_mut().filter(|_| prev_sep && !parts.is_empty()) {
                    *last = ", ";
                } else {
                    seps.push(", ");
                }
                prev_sep = true;
            }
            CV::Token(Token::Delim('/')) => {
                if let Some(last) = seps.last_mut().filter(|_| prev_sep && !parts.is_empty()) {
                    *last = " / ";
                } else {
                    seps.push(" / ");
                }
                prev_sep = true;
            }
            other => {
                if !prev_sep && !parts.is_empty() {
                    seps.push(" ");
                }
                if parts.len() > seps.len() {
                    seps.push(" ");
                }
                parts.push(item(other, zero_px));
                prev_sep = false;
            }
        }
    }
    // Separators sit between parts.
    seps.truncate(parts.len().saturating_sub(1));
    while seps.len() < parts.len().saturating_sub(1) {
        seps.push(" ");
    }
    let simple = seps.iter().all(|s| *s == " ");
    if simple && PAIRS.contains(&property) && parts.len() == 2 && parts[0] == parts[1] {
        parts.pop();
    }
    if simple && SIDES4.contains(&property) && (2..=4).contains(&parts.len()) {
        let p = parts.clone();
        let (t, r) = (&p[0], &p[1]);
        let b = p.get(2).unwrap_or(t);
        let l = p.get(3).unwrap_or(r);
        parts = if r == l {
            if t == b {
                if t == r { vec![t.clone()] } else { vec![t.clone(), r.clone()] }
            } else {
                vec![t.clone(), r.clone(), b.clone()]
            }
        } else {
            vec![t.clone(), r.clone(), b.clone(), l.clone()]
        };
    }
    if matches!(
        property,
        "border-top-radius"
            | "border-right-radius"
            | "border-bottom-radius"
            | "border-left-radius"
            | "border-block-start-radius"
            | "border-block-end-radius"
            | "border-inline-start-radius"
            | "border-inline-end-radius"
    ) {
        let shorten_two = |s: &[String]| -> Vec<String> {
            if s.len() == 2 && s[0] == s[1] { vec![s[0].clone()] } else { s.to_vec() }
        };
        if let Some(k) = seps.iter().position(|s| s.contains('/')) {
            let h = shorten_two(&parts[..=k]);
            let v = shorten_two(&parts[k + 1..]);
            if h == v {
                parts = h;
                seps = vec![" "; parts.len().saturating_sub(1)];
            } else {
                let hlen = h.len();
                parts = h;
                parts.extend(v);
                seps = vec![" "; parts.len().saturating_sub(1)];
                if hlen > 0 && hlen - 1 < seps.len() {
                    seps[hlen - 1] = " / ";
                }
            }
        } else {
            parts = shorten_two(&parts);
            seps = vec![" "; parts.len().saturating_sub(1)];
        }
    } else if simple {
        parts = canonical_order(property, parts);
    }
    // `font` leaves out what is `normal` (CSSOM serializes the shortest
    // form): style, variant, weight and width before the size, and the
    // line height after it. A `normal` with more parts after it is one of
    // those, unless it sits in the family list.
    if property == "font" && !is_global_value(value) && parts.len() > 1 {
        let mut kept: Vec<(String, &str)> = Vec::new();
        for (i, p) in parts.iter().enumerate() {
            let sep = if i > 0 { seps.get(i - 1).copied().unwrap_or(" ") } else { "" };
            if p == "normal" && i + 1 < parts.len() && sep != ", " {
                continue;
            }
            kept.push((p.clone(), sep));
        }
        // Sort pre-size font subproperties into CSS Fonts 4 canonical order:
        // style (0), variant (1), weight (2), stretch (3).
        let mut pre: Vec<(u8, String)> = Vec::new();
        let mut idx = 0;
        while idx < kept.len() && kept[idx].1 != " / " && kept[idx].1 != ", " {
            let p = kept[idx].0.as_str();
            if p == "italic" {
                pre.push((0, kept[idx].0.clone()));
                idx += 1;
            } else if p == "oblique" {
                let mut s = kept[idx].0.clone();
                if let Some((next, nsep)) = kept.get(idx + 1) {
                    if *nsep == " " && (next.ends_with("deg") || next.ends_with("rad") || next.ends_with("grad") || next.ends_with("turn")) {
                        s.push(' ');
                        s.push_str(next);
                        idx += 1;
                    }
                }
                pre.push((0, s));
                idx += 1;
            } else if p == "small-caps" {
                pre.push((1, kept[idx].0.clone()));
                idx += 1;
            } else if matches!(p, "bold" | "bolder" | "lighter") || (p.parse::<f32>().is_ok() && !p.starts_with('-') && p != "0") {
                pre.push((2, kept[idx].0.clone()));
                idx += 1;
            } else if matches!(
                p,
                "ultra-condensed" | "extra-condensed" | "condensed" | "semi-condensed"
                    | "semi-expanded" | "expanded" | "extra-expanded" | "ultra-expanded"
            ) {
                pre.push((3, kept[idx].0.clone()));
                idx += 1;
            } else {
                break;
            }
        }
        pre.sort_by_key(|(r, _)| *r);
        let mut out = String::new();
        for (_, p) in &pre {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(p);
        }
        for (p, sep) in &kept[idx..] {
            if !out.is_empty() {
                out.push_str(if *sep == " / " || *sep == ", " { sep } else { " " });
            }
            out.push_str(p);
        }
        return Some(out);
    }
    // CSS Align 3 §4.1: `first baseline` serializes as `baseline`.
    if matches!(property, "align-content" | "align-items" | "align-self" | "justify-items" | "justify-self")
        && parts.len() == 2 && parts[0] == "first" && parts[1] == "baseline"
    {
        parts.remove(0);
    }
    // `justify-items: left legacy` is written `legacy left`.
    if property == "justify-items" && parts.len() == 2 && parts[1] == "legacy" {
        parts.swap(0, 1);
    }
    // CSS Grid 1 §8.4: canonical `<grid-line>` and shortest serialization for `grid-row`, `grid-column`, `grid-area`.
    if matches!(property, "grid-row" | "grid-column" | "grid-area" | "grid-row-start" | "grid-row-end" | "grid-column-start" | "grid-column-end") && !is_global_value(value) {
        let canonical_grid_line = |clause: &str| -> String {
            let toks = split_top(clause.trim(), ' ');
            if toks.len() == 1 && toks[0].eq_ignore_ascii_case("auto") {
                return "auto".into();
            }
            let mut has_span = false;
            let mut num: Option<String> = None;
            let mut ident: Option<String> = None;
            for t in toks {
                if t.eq_ignore_ascii_case("span") {
                    has_span = true;
                } else if t.parse::<i64>().is_ok() || t.contains('(') {
                    num = Some(t);
                } else {
                    ident = Some(t);
                }
            }
            let mut out = Vec::new();
            if has_span {
                out.push("span".into());
                if let Some(n) = num {
                    if !(ident.is_some() && n == "1") {
                        out.push(n);
                    }
                }
                if let Some(id) = ident {
                    out.push(id);
                }
            } else {
                if let Some(n) = num {
                    out.push(n);
                }
                if let Some(id) = ident {
                    out.push(id);
                }
            }
            out.join(" ")
        };
        let mut slash_parts: Vec<String> = Vec::new();
        let mut cur = String::new();
        for (i, p) in parts.iter().enumerate() {
            if i > 0 {
                let sep = seps.get(i - 1).copied().unwrap_or(" ");
                if sep == " / " {
                    slash_parts.push(canonical_grid_line(&std::mem::take(&mut cur)));
                } else {
                    cur.push_str(sep);
                }
            }
            cur.push_str(p);
        }
        if !cur.is_empty() {
            slash_parts.push(canonical_grid_line(&cur));
        }
        let is_custom_ident = |s: &str| {
            !s.is_empty()
                && !s.contains(' ')
                && !s.eq_ignore_ascii_case("auto")
                && s.parse::<i64>().is_err()
        };
        let redundant = |end: &str, start: &str| {
            if is_custom_ident(start) {
                end == start
            } else {
                end.eq_ignore_ascii_case("auto")
            }
        };
        if property == "grid-area" {
            if slash_parts.len() == 4 && redundant(&slash_parts[3], &slash_parts[1]) {
                slash_parts.pop();
            }
            if slash_parts.len() == 3 && redundant(&slash_parts[2], &slash_parts[0]) {
                slash_parts.pop();
            }
            if slash_parts.len() == 2 && redundant(&slash_parts[1], &slash_parts[0]) {
                slash_parts.pop();
            }
        } else if matches!(property, "grid-row" | "grid-column") && slash_parts.len() == 2 && redundant(&slash_parts[1], &slash_parts[0]) {
            slash_parts.pop();
        }
        return Some(slash_parts.join(" / "));
    }
    let mut out = String::new();
    for (i, p) in parts.iter().enumerate() {
        if i > 0 {
            out.push_str(seps.get(i - 1).copied().unwrap_or(" "));
        }
        out.push_str(p);
    }
    Some(if is_global_value(value) { out } else { layered_shape(property, out) })
}

/// One component value as text, as written (whitespace kept as a space).
pub fn serialize_raw(v: &CV) -> String {
    token_text(v)
}

/// One component value in a custom property (`--*`), preserving unquoted
/// `url(...)` tokens as written rather than adding quotes (CSS Variables 1 §2).
pub fn serialize_custom(v: &CV) -> String {
    match v {
        CV::Token(Token::Url(s)) => format!("url({s})"),
        CV::Function { name, values } => {
            let inner: String = values.iter().map(serialize_custom).collect();
            format!("{}({inner})", function_name(name))
        }
        CV::Block { open, values } => {
            let close = match open {
                '(' => ')',
                '[' => ']',
                _ => '}',
            };
            let inner: String = values.iter().map(serialize_custom).collect();
            format!("{open}{inner}{close}")
        }
        other => token_text(other),
    }
}

/// A number as CSS serializes it.
pub(crate) fn number_text(n: f32) -> String {
    format_number(n)
}

/// Whether `items` are exactly one value of the type `name` (`length`,
/// `percentage`, `length-percentage`, ...), whitespace aside.
pub(crate) fn matches_type(name: &str, items: &[CV]) -> bool {
    let items = solid(items);
    items.len() == 1 && Matcher::default().typed(name, None, &items, 0).contains(&1)
}

fn format_number(n: f32) -> String {
    if !n.is_finite() {
        return if n.is_nan() { "NaN".into() } else if n > 0.0 { "infinity".into() } else { "-infinity".into() };
    }
    if n == 0.0 {
        return "0".into();
    }
    if n.abs() < 1e15 {
        let short = format!("{n}");
        if !short.contains(['e', 'E']) {
            let frac_len = short.split_once('.').map_or(0, |(_, f)| f.len());
            if frac_len <= 6 {
                return short;
            }
        }
    }
    let r = (n as f64 * 1_000_000.0).round() / 1_000_000.0;
    if r == r.trunc() && r.abs() < 1e15 {
        format!("{}", r as i64)
    } else {
        let s = format!("{r:.6}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

/// Alpha as the shortest decimal that maps back to the same byte.
fn format_alpha(a: u8) -> String {
    for places in [2, 3] {
        let f = 10f64.powi(places);
        let v = (a as f64 / 255.0 * f).round() / f;
        if (v * 255.0).round() as u8 == a {
            return format_number(v as f32);
        }
    }
    format_number(a as f32 / 255.0)
}

/// A math function whose value depends only on context-free constants and
/// canonical absolute units (`px`/`pt`/`pc`/`in`/`cm`/`mm`/`q`,
/// `deg`/`grad`/`rad`/`turn`, `s`/`ms`, `dppx`/`x`/`dpi`/`dpcm`, `hz`/`khz`,
/// pure `%`, or pure numbers), folded to `(value, canonical_unit)` as CSS
/// Values 4 §10.12 specifies.
fn folded_math(v: &CV) -> Option<(f32, &'static str)> {
    let CV::Function { name, values } = v else { return None };
    if !is_math_function(name) {
        return None;
    }
    fn is_abs_unit(u: &str) -> bool {
        matches!(
            u,
            "px" | "pt" | "pc" | "in" | "cm" | "mm" | "q"
                | "deg" | "grad" | "rad" | "turn"
                | "s" | "ms"
                | "dppx" | "x" | "dpi" | "dpcm"
                | "hz" | "khz"
        )
    }
    fn check(values: &[CV], has_pct: &mut bool, has_len: &mut bool, has_minmax: &mut bool) -> bool {
        values.iter().all(|v| match v {
            CV::Token(Token::Dimension(_, u)) => {
                let low = u.to_ascii_lowercase();
                if !is_abs_unit(&low) {
                    return false;
                }
                if matches!(low.as_str(), "px" | "pt" | "pc" | "in" | "cm" | "mm" | "q") {
                    *has_len = true;
                }
                true
            }
            CV::Token(Token::Percentage(_)) => {
                *has_pct = true;
                true
            }
            CV::Token(Token::Ident(id)) => {
                let low = id.to_ascii_lowercase();
                matches!(low.as_str(), "e" | "pi" | "infinity" | "-infinity" | "nan" | "nearest" | "up" | "down" | "to-zero" | "none")
            }
            CV::Function { name, values } => {
                let low = name.to_ascii_lowercase();
                if low == "sibling-index" || low == "sibling-count" {
                    return false;
                }
                if low == "sign" {
                    let inner_solid: Vec<&CV> = values.iter().filter(|x| !x.is_whitespace()).collect();
                    if matches!(inner_solid.as_slice(), [CV::Token(Token::Dimension(n, _))] if *n == 0.0) {
                        return true;
                    }
                }
                if matches!(low.as_str(), "min" | "max" | "clamp")
                    && values.iter().any(|x| *x == CV::Token(Token::Comma))
                {
                    *has_minmax = true;
                }
                is_math_function(&low) && check(values, has_pct, has_len, has_minmax)
            }
            CV::Block { values, .. } => check(values, has_pct, has_len, has_minmax),
            _ => true,
        })
    }
    let (mut has_pct, mut has_len, mut has_minmax) = (false, false, false);
    if (name.eq_ignore_ascii_case("min") || name.eq_ignore_ascii_case("max") || name.eq_ignore_ascii_case("clamp"))
        && values.iter().any(|x| *x == CV::Token(Token::Comma))
    {
        has_minmax = true;
    }
    if name.eq_ignore_ascii_case("sign") {
        let inner_solid: Vec<&CV> = values.iter().filter(|x| !x.is_whitespace()).collect();
        if matches!(inner_solid.as_slice(), [CV::Token(Token::Dimension(n, _))] if *n == 0.0) {
            return crate::values::fold_constant(v);
        }
    }
    if !check(values, &mut has_pct, &mut has_len, &mut has_minmax) {
        return None;
    }
    if has_pct && (has_len || has_minmax) {
        return None;
    }
    crate::values::fold_constant(v)
}

fn format_folded_math(n: f32, unit: &str) -> String {
    if n.is_nan() {
        if unit.is_empty() { "calc(NaN)".into() } else { format!("calc(NaN * 1{unit})") }
    } else if n.is_infinite() {
        let inf = if n > 0.0 { "infinity" } else { "-infinity" };
        if unit.is_empty() { format!("calc({inf})") } else { format!("calc({inf} * 1{unit})") }
    } else {
        format!("calc({}{unit})", format_number(n))
    }
}

fn canonical_dim_unit(n: f64, u: &str) -> (f64, String) {
    let low = u.to_ascii_lowercase();
    match low.as_str() {
        "px" => (n, "px".into()),
        "pt" => (n * (96.0 / 72.0), "px".into()),
        "pc" => (n * 16.0, "px".into()),
        "in" => (n * 96.0, "px".into()),
        "cm" => (n * (96.0 / 2.54), "px".into()),
        "mm" => (n * (96.0 / 25.4), "px".into()),
        "q" => (n * (96.0 / 101.6), "px".into()),
        "deg" => (n, "deg".into()),
        "grad" => (n * 0.9, "deg".into()),
        "rad" => (n.to_degrees(), "deg".into()),
        "turn" => (n * 360.0, "deg".into()),
        "s" => (n, "s".into()),
        "ms" => (n / 1000.0, "s".into()),
        "hz" => (n, "hz".into()),
        "khz" => (n * 1000.0, "hz".into()),
        "dppx" | "x" => (n, "dppx".into()),
        "dpi" => (n / 96.0, "dppx".into()),
        "dpcm" => (n * (2.54 / 96.0), "dppx".into()),
        _ => (n, low),
    }
}

/// CSS Values 4 §10.12: simplify and canonically sort a linear `calc()` sum
/// of numeric, percentage, and dimension terms (combining like units, converting
/// canonical absolute units, flattening nested `calc()`, and distributing scalar
/// multiplication/division over numeric sums).
fn simplify_calc_linear_sum(values: &[CV]) -> Option<String> {
    #[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
    enum UnitKey {
        Num,
        Pct,
        Dim(String),
    }
    fn parse_sum(vals: &[CV], depth: u8) -> Option<Vec<(UnitKey, f64)>> {
        if depth > 16 {
            return None;
        }
        let items: Vec<&CV> = vals.iter().filter(|x| !x.is_whitespace()).collect();
        if items.is_empty() {
            return None;
        }
        let mut i = 0usize;
        let mut terms = parse_prod(&items, &mut i, depth)?;
        while let Some(CV::Token(Token::Delim(op @ ('+' | '-')))) = items.get(i) {
            i += 1;
            let sign = if *op == '+' { 1.0 } else { -1.0 };
            let rhs = parse_prod(&items, &mut i, depth)?;
            for (k, v) in rhs {
                terms.push((k, v * sign));
            }
        }
        (i == items.len()).then_some(terms)
    }
    fn parse_prod(items: &[&CV], i: &mut usize, depth: u8) -> Option<Vec<(UnitKey, f64)>> {
        let mut acc = parse_atom(items.get(*i)?, depth)?;
        *i += 1;
        while let Some(CV::Token(Token::Delim(op @ ('*' | '/')))) = items.get(*i) {
            *i += 1;
            let rhs = parse_atom(items.get(*i)?, depth)?;
            *i += 1;
            let is_scalar = |v: &[(UnitKey, f64)]| -> Option<f64> {
                if v.iter().all(|(k, _)| *k == UnitKey::Num) {
                    Some(v.iter().map(|(_, x)| *x).sum())
                } else {
                    None
                }
            };
            if *op == '*' {
                if let Some(s) = is_scalar(&rhs) {
                    for (_, v) in &mut acc {
                        *v *= s;
                    }
                } else if let Some(s) = is_scalar(&acc) {
                    acc = rhs.into_iter().map(|(k, v)| (k, v * s)).collect();
                } else {
                    return None;
                }
            } else if let Some(s) = is_scalar(&rhs) {
                if s == 0.0 {
                    return None;
                }
                for (_, v) in &mut acc {
                    *v /= s;
                }
            } else {
                return None;
            }
        }
        Some(acc)
    }
    fn parse_atom(v: &CV, depth: u8) -> Option<Vec<(UnitKey, f64)>> {
        match v {
            CV::Token(Token::Number(n, _)) if n.is_finite() => Some(vec![(UnitKey::Num, *n as f64)]),
            CV::Token(Token::Percentage(p)) if p.is_finite() => Some(vec![(UnitKey::Pct, *p as f64)]),
            CV::Token(Token::Dimension(n, u)) if n.is_finite() => {
                let (val, unit) = canonical_dim_unit(*n as f64, u);
                Some(vec![(UnitKey::Dim(unit), val)])
            }
            CV::Block { open: '(', values } => parse_sum(values, depth + 1),
            CV::Function { name, values } if name.eq_ignore_ascii_case("calc") => parse_sum(values, depth + 1),
            _ => None,
        }
    }
    let raw = parse_sum(values, 0)?;
    if raw.is_empty() || raw.iter().any(|(_, v)| !v.is_finite()) {
        return None;
    }
    let mut combined: Vec<(UnitKey, f64)> = Vec::new();
    for (k, v) in raw {
        if let Some(slot) = combined.iter_mut().find(|(ek, _)| *ek == k) {
            slot.1 += v;
        } else {
            combined.push((k, v));
        }
    }
    combined.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = String::new();
    for (idx, (k, v)) in combined.into_iter().enumerate() {
        let unit = match &k {
            UnitKey::Num => "",
            UnitKey::Pct => "%",
            UnitKey::Dim(u) => u.as_str(),
        };
        let fv = v as f32;
        if idx == 0 {
            out.push_str(&format_number(fv));
            out.push_str(unit);
        } else if fv < 0.0 {
            out.push_str(" - ");
            out.push_str(&format_number(-fv));
            out.push_str(unit);
        } else {
            out.push_str(" + ");
            out.push_str(&format_number(fv));
            out.push_str(unit);
        }
    }
    Some(out)
}

/// Simplify a linear `calc-size()` expression of `%`, absolute lengths (`px`),
/// and `size` into CSS Values 5 canonical order (`<pct> + <px> + (<k> * size)`).
fn simplify_calc_size_linear(values: &[CV]) -> Option<String> {
    #[derive(Clone, Copy, Default)]
    struct LinSize {
        pct: f64,
        has_pct: bool,
        px: f64,
        has_px: bool,
        sz: f64,
        has_sz: bool,
        sz_scaled: bool,
        num: f64,
        is_num: bool,
    }
    fn parse_sum(vals: &[CV], depth: u8) -> Option<LinSize> {
        if depth > 16 {
            return None;
        }
        let items: Vec<&CV> = vals.iter().filter(|x| !x.is_whitespace()).collect();
        if items.is_empty() {
            return None;
        }
        let mut i = 0usize;
        let mut acc = parse_prod(&items, &mut i, depth)?;
        while let Some(CV::Token(Token::Delim(op @ ('+' | '-')))) = items.get(i) {
            i += 1;
            let sign = if *op == '+' { 1.0 } else { -1.0 };
            let rhs = parse_prod(&items, &mut i, depth)?;
            if acc.is_num != rhs.is_num {
                return None;
            }
            if acc.is_num {
                acc.num += sign * rhs.num;
            } else {
                acc.pct += sign * rhs.pct;
                acc.has_pct |= rhs.has_pct;
                acc.px += sign * rhs.px;
                acc.has_px |= rhs.has_px;
                acc.sz += sign * rhs.sz;
                acc.has_sz |= rhs.has_sz;
                acc.sz_scaled |= rhs.sz_scaled || (sign < 0.0 && rhs.has_sz);
            }
        }
        (i == items.len()).then_some(acc)
    }
    fn parse_prod(items: &[&CV], i: &mut usize, depth: u8) -> Option<LinSize> {
        let mut acc = parse_atom(items.get(*i)?, depth)?;
        *i += 1;
        while let Some(CV::Token(Token::Delim(op @ ('*' | '/')))) = items.get(*i) {
            *i += 1;
            let rhs = parse_atom(items.get(*i)?, depth)?;
            *i += 1;
            if *op == '*' {
                if acc.is_num && rhs.is_num {
                    acc.num *= rhs.num;
                } else if rhs.is_num {
                    let s = rhs.num;
                    acc.pct *= s;
                    acc.px *= s;
                    acc.sz *= s;
                    if acc.has_sz {
                        acc.sz_scaled = true;
                    }
                } else if acc.is_num {
                    let s = acc.num;
                    acc = rhs;
                    acc.pct *= s;
                    acc.px *= s;
                    acc.sz *= s;
                    if acc.has_sz {
                        acc.sz_scaled = true;
                    }
                } else {
                    return None;
                }
            } else if rhs.is_num && rhs.num != 0.0 {
                let s = rhs.num;
                if acc.is_num {
                    acc.num /= s;
                } else {
                    acc.pct /= s;
                    acc.px /= s;
                    acc.sz /= s;
                    if acc.has_sz {
                        acc.sz_scaled = true;
                    }
                }
            } else {
                return None;
            }
        }
        Some(acc)
    }
    fn parse_atom(v: &CV, depth: u8) -> Option<LinSize> {
        match v {
            CV::Token(Token::Number(n, _)) if n.is_finite() => Some(LinSize { num: *n as f64, is_num: true, ..Default::default() }),
            CV::Token(Token::Percentage(p)) if p.is_finite() => Some(LinSize { pct: *p as f64, has_pct: true, ..Default::default() }),
            CV::Token(Token::Dimension(n, u)) if n.is_finite() => {
                let low = u.to_ascii_lowercase();
                if !matches!(low.as_str(), "px" | "pt" | "pc" | "in" | "cm" | "mm" | "q") {
                    return None;
                }
                let (val, _) = canonical_dim_unit(*n as f64, &low);
                Some(LinSize { px: val, has_px: true, ..Default::default() })
            }
            CV::Token(Token::Ident(id)) if id.eq_ignore_ascii_case("size") => {
                Some(LinSize { sz: 1.0, has_sz: true, ..Default::default() })
            }
            CV::Block { open: '(', values } => parse_sum(values, depth + 1),
            CV::Function { name, values } if name.eq_ignore_ascii_case("calc") => parse_sum(values, depth + 1),
            _ => None,
        }
    }
    let res = parse_sum(values, 0)?;
    if res.is_num || !res.pct.is_finite() || !res.px.is_finite() || !res.sz.is_finite() {
        return None;
    }
    let snap = |v: f64| -> f32 {
        let r = (v * 1e4).round() / 1e4;
        if (v - r).abs() < 2e-6 * v.abs().max(1.0) { r as f32 } else { v as f32 }
    };
    let mut parts: Vec<String> = Vec::new();
    if res.has_pct {
        parts.push(format!("{}%", format_number(snap(res.pct))));
    }
    if res.has_px {
        parts.push(format!("{}px", format_number(snap(res.px))));
    }
    if res.has_sz {
        let multi = !parts.is_empty();
        if (res.sz - 1.0).abs() < 1e-6 && !res.sz_scaled {
            parts.push("size".into());
        } else {
            let s = format!("{} * size", format_number(snap(res.sz)));
            parts.push(if multi { format!("({s})") } else { s });
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join(" + "))
}

/// Serialize one argument inside `min()`, `max()`, or `clamp()` (CSS Values 4 §10.12):
/// unwrap nested `calc()`, simplify linear sums, and canonicalize `NaN`/`infinity` dimension products.
fn serialize_math_arg(arg: &[CV]) -> String {
    let items: Vec<&CV> = arg.iter().filter(|x| !x.is_whitespace()).collect();
    if let [CV::Function { name, values }] = items.as_slice() {
        if name.eq_ignore_ascii_case("calc") {
            return serialize_math_arg(values);
        }
    }
    if let Some(s) = simplify_calc_linear_sum(arg) {
        return s;
    }
    // Canonicalize `NaN * 2px` / `4em * NaN` -> `NaN * 1px` / `NaN * 1em` (and ±infinity).
    if let [a, CV::Token(Token::Delim('*')), b] = items.as_slice() {
        let special = |v: &CV| -> Option<&'static str> {
            match v {
                CV::Token(Token::Ident(id)) if id.eq_ignore_ascii_case("nan") => Some("NaN"),
                CV::Token(Token::Ident(id)) if id.eq_ignore_ascii_case("infinity") => Some("infinity"),
                CV::Token(Token::Ident(id)) if id.eq_ignore_ascii_case("-infinity") => Some("-infinity"),
                _ => None,
            }
        };
        if let (Some(kw), CV::Token(Token::Dimension(n, u))) = (special(a), b) {
            let (_, unit) = canonical_dim_unit(*n as f64, u);
            return format!("{kw} * 1{unit}");
        }
        if let (CV::Token(Token::Dimension(n, u)), Some(kw)) = (a, special(b)) {
            let (_, unit) = canonical_dim_unit(*n as f64, u);
            return format!("{kw} * 1{unit}");
        }
    }
    let mut out = String::new();
    let mut pending_space = false;
    for v in arg {
        if v.is_whitespace() {
            pending_space = true;
            continue;
        }
        if pending_space && !out.is_empty() {
            out.push(' ');
        }
        pending_space = false;
        out.push_str(&serialize(v, false));
    }
    out
}

/// Canonical serialization for `calc-size(<basis>, <expr>)` (CSS Values 5 §10.10).
fn serialize_calc_size(values: &[CV]) -> String {
    let parts: Vec<&[CV]> = values.split(|x| *x == CV::Token(Token::Comma)).collect();
    if parts.len() != 2 {
        return format!("calc-size({})", values.iter().map(token_text).collect::<String>());
    }
    let basis_items: Vec<&CV> = parts[0].iter().filter(|x| !x.is_whitespace()).collect();
    let basis_str = match basis_items.as_slice() {
        [CV::Token(Token::Ident(w))] => w.to_ascii_lowercase(),
        [CV::Token(Token::Dimension(n, u))] => {
            let (val, unit) = canonical_dim_unit(*n as f64, u);
            format!("{}{}", format_number(val as f32), unit)
        }
        [single] => serialize(single, false),
        _ => parts[0].iter().map(token_text).collect::<String>().trim().to_string(),
    };
    let expr_str = if let Some(s) = simplify_calc_size_linear(parts[1]) {
        s
    } else if let Some(s) = simplify_calc_linear_sum(parts[1]) {
        s
    } else {
        // Canonicalize `size * N` -> `N * size`, `size / N` -> `(1/N) * size`,
        // wrapping multi-factor products inside sums in `(...)`.
        let items: Vec<&CV> = parts[1].iter().filter(|x| !x.is_whitespace()).collect();
        let mut terms: Vec<(char, Vec<&CV>)> = Vec::new();
        let mut cur: Vec<&CV> = Vec::new();
        let mut cur_sign = '+';
        for item in items {
            if let CV::Token(Token::Delim(op @ ('+' | '-'))) = item {
                terms.push((cur_sign, std::mem::take(&mut cur)));
                cur_sign = *op;
            } else {
                cur.push(item);
            }
        }
        if !cur.is_empty() {
            terms.push((cur_sign, cur));
        }
        let multi_term = terms.len() > 1;
        let fmt_prod = |prod: &[&CV]| -> String {
            match prod {
                [CV::Token(Token::Ident(id)), CV::Token(Token::Delim('*')), CV::Token(Token::Number(n, _))]
                    if id.eq_ignore_ascii_case("size") =>
                {
                    let inner = format!("{} * size", format_number(*n));
                    if multi_term { format!("({inner})") } else { inner }
                }
                [CV::Token(Token::Ident(id)), CV::Token(Token::Delim('/')), CV::Token(Token::Number(n, _))]
                    if id.eq_ignore_ascii_case("size") && *n != 0.0 =>
                {
                    let inner = format!("{} * size", format_number(1.0 / *n));
                    if multi_term { format!("({inner})") } else { inner }
                }
                [CV::Token(Token::Number(n, _)), CV::Token(Token::Delim('*')), CV::Token(Token::Ident(id))]
                    if id.eq_ignore_ascii_case("size") =>
                {
                    let inner = format!("{} * size", format_number(*n));
                    if multi_term { format!("({inner})") } else { inner }
                }
                [CV::Token(Token::Dimension(n, u))] => {
                    let (val, unit) = canonical_dim_unit(*n as f64, u);
                    format!("{}{}", format_number(val as f32), unit)
                }
                [one] => serialize(one, false),
                _ => prod.iter().map(|x| serialize(x, false)).collect::<Vec<_>>().join(" "),
            }
        };
        let mut out = String::new();
        for (idx, (sign, prod)) in terms.iter().enumerate() {
            if idx > 0 {
                out.push(' ');
                out.push(*sign);
                out.push(' ');
            } else if *sign == '-' {
                out.push('-');
            }
            out.push_str(&fmt_prod(prod));
        }
        out
    };
    format!("calc-size({basis_str}, {expr_str})")
}

pub(crate) fn serialize(v: &CV, zero_px: bool) -> String {
    if let CV::Function { name, values } = v {
        if crate::anchor::is_anchor_fn(name) {
            return crate::anchor::serialize_fn(name, values, &|x| serialize(x, true));
        }
        if name.eq_ignore_ascii_case("calc") && crate::anchor::has_anchor_fn(values) {
            return crate::anchor::serialize_calc(values, &|x| serialize(x, true));
        }
    }
    if let Some((n, unit)) = folded_math(v) {
        return format_folded_math(n, unit);
    }
    if let CV::Function { name, values } = v {
        if name.eq_ignore_ascii_case("calc-size") {
            return serialize_calc_size(values);
        }
        if name.eq_ignore_ascii_case("sibling-index") || name.eq_ignore_ascii_case("sibling-count") {
            return format!("{}()", name.to_ascii_lowercase());
        }
        if name.eq_ignore_ascii_case("calc") {
            let solid_items: Vec<&CV> = values.iter().filter(|x| !x.is_whitespace()).collect();
            if let [CV::Function { name: inner, values: inner_vals }] = solid_items.as_slice() {
                if (inner.eq_ignore_ascii_case("sibling-index") || inner.eq_ignore_ascii_case("sibling-count"))
                    && inner_vals.iter().all(|x| x.is_whitespace())
                {
                    return format!("{}()", inner.to_ascii_lowercase());
                }
            }
            if let Some(s) = simplify_calc_linear_sum(values) {
                return format!("calc({s})");
            }
            fn canonical_calc_seq<'a>(values: &'a [CV]) -> Option<String> {
                let items: Vec<&CV> = values.iter().filter(|x| !x.is_whitespace()).collect();
                // CSS Values 4 §10.12: canonical sum order puts `<percentage>` before `<dimension>`
                // (e.g. `calc(2em + 3%)` -> `calc(3% + 2em)`), numbers before channel idents,
                // and canonical product order puts numeric/dimension/percentage factors before
                // function/ident/block terms.
                // Unwrap nested `calc(inner)` -> `inner` when `inner` is a single token.
                let unwrap_single = |c: &'a CV| -> &'a CV {
                    if let CV::Function { name, values } = c {
                        if name.eq_ignore_ascii_case("calc") {
                            let s: Vec<&CV> = values.iter().filter(|x| !x.is_whitespace()).collect();
                            if s.len() == 1 {
                                return s[0];
                            }
                        }
                    }
                    c
                };
                if items.len() == 3 {
                    let a = unwrap_single(items[0]);
                    let b = unwrap_single(items[2]);
                    if let CV::Token(Token::Delim('+')) = items[1] {
                        if let (CV::Token(Token::Dimension(n, u)), CV::Token(Token::Percentage(_))) = (a, b) {
                            if *n < 0.0 {
                                return Some(format!("{} - {}{}", token_text(b), format_number(-*n), u.to_ascii_lowercase()));
                            }
                            return Some(format!("{} + {}", token_text(b), token_text(a)));
                        }
                        if let (CV::Token(Token::Percentage(_)), CV::Token(Token::Dimension(n, u))) = (a, b) {
                            if *n < 0.0 {
                                return Some(format!("{} - {}{}", token_text(a), format_number(-*n), u.to_ascii_lowercase()));
                            }
                        }
                        if matches!(a, CV::Token(Token::Ident(_))) && matches!(b, CV::Token(Token::Number(..) | Token::Dimension(..) | Token::Percentage(..))) {
                            return Some(format!("{} + {}", token_text(b), token_text(a)));
                        }
                    } else if let CV::Token(Token::Delim('-')) = items[1] {
                        if matches!(a, CV::Token(Token::Ident(_))) {
                            if let CV::Token(Token::Number(n, _)) = b {
                                return Some(format!("{} + {}", format_number(-*n), token_text(a)));
                            }
                        }
                    } else if let CV::Token(Token::Delim('/')) = items[1] {
                        if matches!(a, CV::Token(Token::Ident(_))) {
                            if let CV::Token(Token::Number(n, _)) = b {
                                if *n != 0.0 {
                                    return Some(format!("{} * {}", crate::color::fmt_channel(1.0 / (*n as f64)), token_text(a)));
                                }
                            }
                        }
                    }
                }
                if let [a @ (CV::Function { .. } | CV::Token(Token::Ident(_)) | CV::Block { open: '(', .. }), CV::Token(Token::Delim('*')), b @ CV::Token(Token::Number(..) | Token::Dimension(..) | Token::Percentage(..))] = items.as_slice() {
                    return Some(format!("{} * {}", token_text(b), serialize(a, false)));
                }
                // Canonicalize sums/differences of relative-colour channel products,
                // e.g. `g * .5 + g * .5` -> `(0.5 * g) + (0.5 * g)`.
                if items.len() >= 5 {
                    let mut terms: Vec<&[&CV]> = Vec::new();
                    let mut ops: Vec<char> = Vec::new();
                    let mut start = 0usize;
                    for (idx, item) in items.iter().enumerate() {
                        if let CV::Token(Token::Delim(op @ ('+' | '-'))) = item {
                            terms.push(&items[start..idx]);
                            ops.push(*op);
                            start = idx + 1;
                        }
                    }
                    terms.push(&items[start..]);
                    let has_ident_prod = terms.len() >= 2
                        && terms.iter().any(|t| {
                            t.len() == 3
                                && matches!(t[1], CV::Token(Token::Delim('*' | '/')))
                                && (matches!(t[0], CV::Token(Token::Ident(_))) || matches!(t[2], CV::Token(Token::Ident(_))))
                        });
                    if has_ident_prod {
                        let mut formatted = Vec::with_capacity(terms.len());
                        let mut all_ok = true;
                        for &t in &terms {
                            match t {
                                [a @ CV::Token(Token::Ident(_)), CV::Token(Token::Delim('*')), b @ CV::Token(Token::Number(..))] => {
                                    formatted.push(format!("({} * {})", token_text(b), token_text(a)));
                                }
                                [a @ CV::Token(Token::Number(..)), CV::Token(Token::Delim('*')), b @ CV::Token(Token::Ident(_))] => {
                                    formatted.push(format!("({} * {})", token_text(a), token_text(b)));
                                }
                                [a @ CV::Token(Token::Ident(_)), CV::Token(Token::Delim('/')), CV::Token(Token::Number(n, _))] if *n != 0.0 => {
                                    formatted.push(format!("({} * {})", crate::color::fmt_channel(1.0 / (*n as f64)), token_text(a)));
                                }
                                [one] => formatted.push(serialize(one, false)),
                                _ => {
                                    all_ok = false;
                                    break;
                                }
                            }
                        }
                        if all_ok {
                            let mut s = formatted[0].clone();
                            for (op, term) in ops.iter().zip(&formatted[1..]) {
                                s.push(' ');
                                s.push(*op);
                                s.push(' ');
                                s.push_str(term);
                            }
                            return Some(s);
                        }
                    }
                }
                // Canonicalize unit conversions in `calc(<angle|time> * sibling-index()/count())`
                // and `calc(sibling-index() * 2rad * pi)` -> `calc(360deg * sibling-index())`.
                if items.iter().any(|x| matches!(x, CV::Function { name, .. } if name.eq_ignore_ascii_case("sibling-index") || name.eq_ignore_ascii_case("sibling-count")))
                    && items.iter().enumerate().all(|(i, x)| i % 2 == 0 || *x == &CV::Token(Token::Delim('*')))
                    && items.len() >= 3
                {
                    let mut sib_fn: Option<String> = None;
                    let mut factor_toks: Vec<CV> = Vec::new();
                    for (i, item) in items.iter().enumerate() {
                        if i % 2 == 1 { continue; }
                        if let CV::Function { name, values: iv } = item {
                            if (name.eq_ignore_ascii_case("sibling-index") || name.eq_ignore_ascii_case("sibling-count"))
                                && iv.iter().all(|x| x.is_whitespace())
                                && sib_fn.is_none()
                            {
                                sib_fn = Some(format!("{}()", name.to_ascii_lowercase()));
                                continue;
                            }
                        }
                        if !factor_toks.is_empty() {
                            factor_toks.push(CV::Token(Token::Whitespace));
                            factor_toks.push(CV::Token(Token::Delim('*')));
                            factor_toks.push(CV::Token(Token::Whitespace));
                        }
                        factor_toks.push((*item).clone());
                    }
                    if let Some(sf) = sib_fn && !factor_toks.is_empty() {
                        let calc_f = CV::Function { name: "calc".into(), values: factor_toks.clone() };
                        if let Some(deg) = crate::values::parse_angle(&calc_f) {
                            return Some(format!("{}deg * {sf}", format_number(deg)));
                        }
                        if let [CV::Token(Token::Dimension(n, u))] = factor_toks.as_slice() {
                            if u.eq_ignore_ascii_case("ms") {
                                return Some(format!("{}s * {sf}", format_number(*n * 0.001)));
                            }
                            if u.eq_ignore_ascii_case("s") {
                                return Some(format!("{}s * {sf}", format_number(*n)));
                            }
                        }
                        return Some(format!("{} * {sf}", factor_toks.iter().map(|x| serialize(x, false)).collect::<String>().trim()));
                    }
                }
                let mut changed = false;
                let mut out = String::new();
                for item in values {
                    if let CV::Block { open: '(', values: inner } = item {
                        if let Some(s) = canonical_calc_seq(inner) {
                            changed = true;
                            out.push('(');
                            out.push_str(&s);
                            out.push(')');
                            continue;
                        }
                    }
                    if matches!(item, CV::Function { .. }) {
                        let s = serialize(item, false);
                        let raw = token_text(item);
                        if s != raw {
                            changed = true;
                        }
                        out.push_str(&s);
                        continue;
                    }
                    out.push_str(&token_text(item));
                }
                changed.then_some(out)
            }
            if let Some(s) = canonical_calc_seq(values) {
                return format!("calc({s})");
            }
        }
        if name.eq_ignore_ascii_case("min")
            || name.eq_ignore_ascii_case("max")
            || name.eq_ignore_ascii_case("clamp")
        {
            let parts: Vec<&[CV]> = values.split(|x| *x == CV::Token(Token::Comma)).collect();
            if parts.len() == 1 && !name.eq_ignore_ascii_case("clamp") {
                return format!("calc({})", serialize_math_arg(parts[0]));
            }
            let args: Vec<String> = parts.iter().map(|p| serialize_math_arg(p)).collect();
            return format!("{}({})", name.to_ascii_lowercase(), args.join(", "));
        }
    }
    match v {
        // Keywords serialize in lower case; generic font families and system colours are keywords.
        CV::Token(Token::Ident(i)) if i.eq_ignore_ascii_case("currentcolor") || is_system_color(v) || GENERIC_FAMILIES.iter().any(|g| i.eq_ignore_ascii_case(g)) => i.to_ascii_lowercase(),
        CV::Token(Token::Number(n, _)) if *n == 0.0 && zero_px => "0px".into(),
        CV::Function { .. } if modern_color_specified(v).is_some() => modern_color_specified(v).unwrap_or_default(),
        CV::Token(Token::Hash(..)) | CV::Function { .. } if is_legacy_color(v) => {
            match crate::values::parse_color(std::slice::from_ref(v)) {
                Some(crate::values::ColorValue::Color(c)) if c.a == 255 => format!("rgb({}, {}, {})", c.r, c.g, c.b),
                Some(crate::values::ColorValue::Color(c)) => format!("rgba({}, {}, {}, {})", c.r, c.g, c.b, format_alpha(c.a)),
                _ => token_text(v),
            }
        }
        CV::Function { name, values } if name.eq_ignore_ascii_case("image-set") || name.eq_ignore_ascii_case("-webkit-image-set") => {
            let mut out = String::from("image-set(");
            for (idx, chunk) in values.split(|x| *x == CV::Token(Token::Comma)).enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                let items: Vec<&CV> = chunk.iter().filter(|x| !x.is_whitespace()).collect();
                let Some(&first) = items.first() else { continue };
                if let CV::Token(Token::Str(s)) = first {
                    out.push_str("url(\"");
                    for ch in s.chars() {
                        if ch == '"' || ch == '\\' {
                            out.push('\\');
                        }
                        out.push(ch);
                    }
                    out.push_str("\")");
                } else {
                    out.push_str(&serialize(first, false));
                }
                let mut res: Option<&CV> = None;
                let mut ty: Option<&CV> = None;
                for &inner in &items[1..] {
                    if matches!(inner, CV::Function { name, .. } if name.eq_ignore_ascii_case("type")) {
                        ty = Some(inner);
                    } else {
                        res = Some(inner);
                    }
                }
                out.push(' ');
                if let Some(r) = res {
                    out.push_str(&serialize(r, false));
                } else {
                    out.push_str("1x");
                }
                if let Some(t) = ty {
                    out.push(' ');
                    out.push_str(&serialize(t, false));
                }
            }
            out.push(')');
            out
        }
        CV::Function { name, values } if name.eq_ignore_ascii_case("light-dark") => {
            let mut out = String::from("light-dark(");
            for (idx, chunk) in values.split(|x| *x == CV::Token(Token::Comma)).enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                let items = solid(chunk);
                for (j, item) in items.iter().enumerate() {
                    if j > 0 {
                        out.push(' ');
                    }
                    out.push_str(&serialize(item, false));
                }
            }
            out.push(')');
            out
        }
        CV::Function { name, values }
            if [
                "inset", "circle", "ellipse", "polygon", "rect", "xywh", "shape",
                "rotate", "rotatex", "rotatey", "rotatez", "rotate3d",
                "scale", "scalex", "scaley", "scalez", "scale3d",
                "skew", "skewx", "skewy",
                "translate", "translatex", "translatey", "translatez", "translate3d",
                "perspective", "matrix", "matrix3d",
            ]
            .iter()
            .any(|f| name.eq_ignore_ascii_case(f)) =>
        {
            let shape_zero_px = ["inset", "circle", "ellipse", "polygon", "rect", "xywh", "shape"].iter().any(|f| name.eq_ignore_ascii_case(f));
            let mut out = format!("{}(", function_name(name));
            let mut pending_space = false;
            for inner in values {
                match inner {
                    CV::Token(Token::Whitespace) => pending_space = true,
                    CV::Token(Token::Comma) => {
                        out.push_str(", ");
                        pending_space = false;
                    }
                    CV::Token(Token::Delim('/')) => {
                        out.push_str(" / ");
                        pending_space = false;
                    }
                    other => {
                        if pending_space && !out.ends_with('(') && !out.ends_with(", ") && !out.ends_with("/ ") {
                            out.push(' ');
                        }
                        pending_space = false;
                        out.push_str(&serialize(other, shape_zero_px));
                    }
                }
            }
            out.push(')');
            out
        }
        other => token_text(other),
    }
}

const GENERIC_FAMILIES: [&str; 14] = ["serif", "sans-serif", "monospace", "cursive", "fantasy", "system-ui", "math", "emoji", "fangsong", "ui-serif", "ui-sans-serif", "ui-monospace", "ui-rounded", "generic(kai)"];

/// Whether a component value tree contains a font-, viewport-, or container-relative
/// length unit that cannot be resolved at parse / specified-value time.
fn has_relative_unit(v: &CV) -> bool {
    match v {
        CV::Token(Token::Dimension(_, u)) => {
            let l = u.to_ascii_lowercase();
            matches!(
                l.as_str(),
                "em" | "rem" | "ex" | "rex" | "cap" | "rcap" | "ch" | "rch" | "ic" | "ric" | "lh" | "rlh"
                    | "vw" | "vh" | "vi" | "vb" | "vmin" | "vmax" | "svw" | "svh" | "svi" | "svb" | "svmin" | "svmax"
                    | "lvw" | "lvh" | "lvi" | "lvb" | "lvmin" | "lvmax" | "dvw" | "dvh" | "dvi" | "dvb" | "dvmin" | "dvmax"
                    | "cqw" | "cqh" | "cqi" | "cqb" | "cqmin" | "cqmax"
            )
        }
        CV::Function { values, .. } | CV::Block { values, .. } => values.iter().any(has_relative_unit),
        _ => false,
    }
}

/// `#hex`, `rgb()`, `rgba()`, `hsl()`, `hsla()`, `hwb()`: the colours
/// specified values serialize as `rgb()`.
fn is_legacy_color(v: &CV) -> bool {
    match v {
        CV::Token(Token::Hash(h, _)) => matches!(h.len(), 3 | 4 | 6 | 8) && h.chars().all(|c| c.is_ascii_hexdigit()),
        CV::Function { name, values } => {
            ["rgb", "rgba", "hsl", "hsla", "hwb"].iter().any(|f| name.eq_ignore_ascii_case(f))
                && !values.iter().any(|v| matches!(v, CV::Token(Token::Ident(i)) if i.eq_ignore_ascii_case("from") || i.eq_ignore_ascii_case("none")))
                // Math functions only when they can be resolved at parse time (no relative units).
                && !values.iter().any(|v| matches!(v, CV::Function { .. }) && (has_relative_unit(v) || crate::values::scalar(v).is_none()))
        }
        _ => false,
    }
}

fn escape_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\a "),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => out.push_str(&format!("\\{:x} ", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn token_text(v: &CV) -> String {
    match v {
        CV::Token(t) => match t {
            Token::Ident(s) => s.clone(),
            Token::Function(s) => format!("{s}("),
            Token::AtKeyword(s) => format!("@{s}"),
            Token::Hash(s, _) => format!("#{s}"),
            Token::Str(s) => escape_string(s),
            Token::Url(s) => format!("url({})", escape_string(s)),
            Token::Delim(c) => c.to_string(),
            Token::Number(n, _) => format_number(*n),
            Token::Percentage(n) => format!("{}%", format_number(*n)),
            Token::Dimension(n, u) => {
                let ul = u.to_ascii_lowercase();
                if ul == "rad" && n.is_finite() && n.fract() != 0.0 {
                    format!("{n}{ul}")
                } else {
                    format!("{}{}", format_number(*n), ul)
                }
            }
            Token::UnicodeRange(a, b) => if a == b { format!("U+{a:X}") } else { format!("U+{a:X}-{b:X}") },
            Token::Whitespace => " ".into(),
            Token::Colon => ":".into(),
            Token::Semicolon => ";".into(),
            Token::Comma => ",".into(),
            Token::LBracket => "[".into(),
            Token::RBracket => "]".into(),
            Token::LParen => "(".into(),
            Token::RParen => ")".into(),
            Token::LBrace => "{".into(),
            Token::RBrace => "}".into(),
            Token::Cdo => "<!--".into(),
            Token::Cdc => "-->".into(),
            Token::BadString | Token::BadUrl => String::new(),
        },
        CV::Function { name, values } => {
            let inner = inner_text(values);
            if name.eq_ignore_ascii_case("url") {
                return format!("url({inner})");
            }
            format!("{}({inner})", function_name(name))
        }
        CV::Block { open, values } => {
            let close = match open {
                '(' => ')',
                '[' => ']',
                _ => '}',
            };
            format!("{open}{}{close}", inner_text(values))
        }
    }
}

/// A function's name as specifications write it (the parser keeps names in
/// lower case): `translateY`, `rotate3d`.
fn function_name(name: &str) -> String {
    const MIXED: &[&str] = &[
        "translateX", "translateY", "translateZ", "translate3d", "scale3d", "rotateX", "rotateY", "rotateZ", "rotate3d", "matrix3d",
    ];
    MIXED.iter().find(|m| m.eq_ignore_ascii_case(name)).map_or_else(|| name.to_ascii_lowercase(), |m| m.to_string())
}

/// The text inside a function or block: single spaces, `, ` after commas.
fn inner_text(values: &[CV]) -> String {
    let mut out = String::new();
    let mut space = false;
    for v in values {
        match v {
            CV::Token(Token::Whitespace) => space = !out.is_empty(),
            CV::Token(Token::Comma) => {
                out.push_str(", ");
                space = false;
            }
            other => {
                if space && !out.ends_with(' ') {
                    out.push(' ');
                }
                space = false;
                // Inside functions a bare 0 is left alone (it may be a number).
                out.push_str(&serialize(other, false));
            }
        }
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod canonical_tests {
    use super::*;

    fn canon(property: &str, value: &str) -> Option<String> {
        let decls = slop_css::parser::parse_declarations(&format!("{property}: {value}"));
        decls.first().and_then(|d| canonical(property, &d.value))
    }

    #[test]
    fn specified_values_serialize_canonically() {
        assert_eq!(canon("background-color", "#00FF00").as_deref(), Some("rgb(0, 255, 0)"));
        assert_eq!(canon("color", "rgba(255,0,0,.5)").as_deref(), Some("rgba(255, 0, 0, 0.5)"));
        assert_eq!(canon("color", "red").as_deref(), Some("red"));
        assert_eq!(canon("column-gap", "0").as_deref(), Some("0px"));
        assert_eq!(canon("gap", "10px 10px").as_deref(), Some("10px"));
        assert_eq!(canon("margin", "1px 2px 1px 2px").as_deref(), Some("1px 2px"));
        assert_eq!(canon("justify-items", "left legacy").as_deref(), Some("legacy left"));
        assert_eq!(canon("font-family", "\"Segoe UI\",sans-serif").as_deref(), Some("\"Segoe UI\", sans-serif"));
        assert_eq!(canon("background-position", "left 0 top 10%").as_deref(), Some("left 0px top 10%"));
        assert_eq!(canon("width", "calc(100% - 2px)").as_deref(), Some("calc(100% - 2px)"));
        assert_eq!(canon("grid-area", "a / b").as_deref(), Some("a / b"));
        assert_eq!(canon("opacity", ".5").as_deref(), Some("0.5"));
        assert_eq!(canon("color", "12px"), None);
        assert_eq!(canon("opacity", "50%").as_deref(), Some("0.5"));
        assert_eq!(canon("transform", "scale(250%)").as_deref(), Some("scale(2.5)"));
        assert_eq!(canon("flex-flow", "nowrap column").as_deref(), Some("column"));
        assert_eq!(canon("flex-flow", "wrap row-reverse").as_deref(), Some("row-reverse wrap"));
        assert_eq!(canon("text-wrap", "balance nowrap").as_deref(), Some("nowrap balance"));
        assert_eq!(canon("text-decoration-line", "overline underline").as_deref(), Some("underline overline"));
        assert_eq!(canon("rotate", "400grad x").as_deref(), Some("x 400grad"));
        assert_eq!(canon("background-color", "currentColor").as_deref(), Some("currentcolor"));
        assert_eq!(canon("font-family", "Serif").as_deref(), Some("serif"));
        assert_eq!(canon("font", "normal normal normal 12px/normal Arial, serif").as_deref(), Some("12px Arial, serif"));
        assert_eq!(canon("font", "normal normal xx-large / 1.2 cursive").as_deref(), Some("xx-large / 1.2 cursive"));
        assert_eq!(canon("opacity", "calc(0.5 + 1)").as_deref(), Some("calc(1.5)"));
        // CSS Color 4/5 colours keep their own form.
        assert_eq!(canon("color", "lab(50% 50% -20%)").as_deref(), Some("lab(50 62.5 -25)"));
        assert_eq!(canon("color", "lch(0.5 -20% -20)").as_deref(), Some("lch(0.5 0 340)"));
        assert_eq!(canon("color", "color(xyz 10% none 0 / 50%)").as_deref(), Some("color(xyz-d65 0.1 none 0 / 0.5)"));
        assert_eq!(canon("color", "oklab(calc(0.5 * 3) 0 0)").as_deref(), Some("oklab(calc(1.5) 0 0)"));
        assert_eq!(canon("color", "color-mix(in oklab, 25% red, blue)").as_deref(), Some("color-mix(red 25%, blue 75%)"));
        assert_eq!(canon("color", "color-mix(in hsl shorter hue, red 50%, blue)").as_deref(), Some("color-mix(in hsl, red, blue)"));
        assert_eq!(canon("color", "rgba(from #f00 r g b)").as_deref(), Some("rgb(from rgb(255, 0, 0) r g b)"));
        assert_eq!(canon("color", "rgb(20% none none)").as_deref(), Some("color(srgb 0.2 none none)"));
        assert_eq!(canon("color", "hsl(120 none 50)").as_deref(), Some("hsl(120 none 50%)"));
        // Positions, sizes, repeats and shadows in canonical order.
        assert_eq!(canon("background-position", "top left, center, 10%").as_deref(), Some("left top, center center, 10% center"));
        assert_eq!(canon("mask-position", "bottom 10% right 20%").as_deref(), Some("right 20% bottom 10%"));
        assert_eq!(canon("background-position", "top 15px center").as_deref(), Some("center top 15px"));
        assert_eq!(canon("background-size", "1px, auto auto, contain").as_deref(), Some("1px auto, auto, contain"));
        assert_eq!(canon("background-repeat", "repeat no-repeat").as_deref(), Some("repeat-x"));
        assert_eq!(canon("box-shadow", "inset 1px -2px, -3px 4px 0 red").as_deref(), Some("1px -2px inset, red -3px 4px 0px"));
        // background and mask: initial parts left out.
        assert_eq!(canon("background", "no-repeat url(/favicon.ico)").as_deref(), Some("url(\"/favicon.ico\") no-repeat"));
        assert_eq!(canon("background", "url(a.png) 0% 0% / 10rem").as_deref(), Some("url(\"a.png\") 0% 0% / 10rem auto"));
        assert_eq!(canon("background", "padding-box border-box").as_deref(), Some("none"));
        assert_eq!(canon("background", "repeat red").as_deref(), Some("red"));
        assert_eq!(canon("background", "url(a.png), none, url(a.png) center / 100% 100% fixed content-box").as_deref(), Some("url(\"a.png\"), none, url(\"a.png\") center center / 100% 100% fixed content-box"));
        assert_eq!(canon("mask", "top left").as_deref(), Some("left top"));
        assert_eq!(canon("mask", "url(a.png) alpha add border-box").as_deref(), Some("url(\"a.png\") alpha"));
    }

    #[test]
    fn computed_values_resolve_colors_and_lengths() {
        let ctx = crate::values::Ctx { font_size: 20.0, root_font_size: 16.0, viewport_width: 800.0, viewport_height: 600.0, container_width: 800.0, container_height: 600.0, line_height: 0.0, ch: 0.0, ex: 0.0, zoom: 1.0 };
        let current = crate::values::Color::rgb(1, 2, 3);
        let comp = |property: &str, value: &str| {
            let decls = slop_css::parser::parse_declarations(&format!("{property}: {value}"));
            decls.first().and_then(|d| computed(property, &d.value, &ctx, current))
        };
        assert_eq!(comp("caret-color", "blue").as_deref(), Some("rgb(0, 0, 255)"));
        assert_eq!(comp("caret-color", "currentcolor").as_deref(), Some("rgb(1, 2, 3)"));
        assert_eq!(comp("caret-color", "auto").as_deref(), Some("rgb(1, 2, 3)"));
        assert_eq!(comp("outline-offset", "1em").as_deref(), Some("20px"));
        assert_eq!(comp("outline-offset", "calc(2rem + 1px)").as_deref(), Some("33px"));
        assert_eq!(comp("text-decoration-thickness", "10%").as_deref(), Some("10%"));
        assert_eq!(comp("box-shadow", "1em 2px red").as_deref(), Some("rgb(255, 0, 0) 20px 2px 0px 0px"));
        assert_eq!(
            comp("background-image", "linear-gradient(to left, red, #00f)").as_deref(),
            Some("linear-gradient(to left, rgb(255, 0, 0), rgb(0, 0, 255))")
        );
        // Words that are not colours here stay words.
        assert_eq!(comp("font-family", "red").as_deref(), Some("red"));
        assert_eq!(comp("caret-color", "12px"), None);
        assert_eq!(comp("box-shadow", "1px 2px").as_deref(), Some("rgb(1, 2, 3) 1px 2px 0px 0px"));
        assert_eq!(comp("box-shadow", "inset 1em 0 red").as_deref(), Some("rgb(255, 0, 0) 20px 0px 0px 0px inset"));
        assert_eq!(comp("color", "rgb(from red r g b / 50%)").as_deref(), Some("color(srgb 1 0 0 / 0.5)"));
        assert_eq!(comp("color", "oklch(0.5 0.1 380deg)").as_deref(), Some("oklch(0.5 0.1 20)"));
        assert_eq!(comp("color", "lab(calc(50 * 3) 0 0 / calc(0.5))").as_deref(), Some("lab(100 0 0 / 0.5)"));
        assert_eq!(comp("color", "color-mix(in srgb, red, blue)").as_deref(), Some("color(srgb 0.5 0 0.5)"));
        assert_eq!(comp("color", "color-mix(in lch, lch(10 20 none), lch(50 60 70deg))").as_deref(), Some("lch(30 40 70)"));
        assert_eq!(comp("color", "hsl(from hsl(120 20% 50%) h s none)").as_deref(), Some("hsl(120 20% none)"));
    }

    #[test]
    fn gradient_interpolation_method_position_and_compositing() {
        let ctx = crate::values::Ctx { font_size: 16.0, root_font_size: 16.0, viewport_width: 800.0, viewport_height: 600.0, container_width: 800.0, container_height: 600.0, line_height: 0.0, ch: 0.0, ex: 0.0, zoom: 1.0 };
        let current = crate::values::Color::BLACK;
        let canon = |property: &str, value: &str| {
            let decls = slop_css::parser::parse_declarations(&format!("{property}: {value}"));
            decls.first().and_then(|d| canonical(property, &d.value))
        };
        let comp = |property: &str, value: &str| {
            let decls = slop_css::parser::parse_declarations(&format!("{property}: {value}"));
            decls.first().and_then(|d| computed(property, &d.value, &ctx, current))
        };
        let is_valid = |property: &str, value: &str| {
            let decls = slop_css::parser::parse_declarations(&format!("{property}: {value}"));
            decls.first().is_some_and(|d| valid(property, &d.value))
        };

        // Gradient interpolation method valid & canonical serialization.
        assert_eq!(canon("background-image", "linear-gradient(in srgb, red, blue)").as_deref(), Some("linear-gradient(red, blue)"));
        assert_eq!(canon("background-image", "linear-gradient(in oklab, color(srgb 1 0 0), blue)").as_deref(), Some("linear-gradient(color(srgb 1 0 0), blue)"));
        assert_eq!(canon("background-image", "linear-gradient(in srgb, color(srgb 1 0 0), blue)").as_deref(), Some("linear-gradient(in srgb, color(srgb 1 0 0), blue)"));
        assert_eq!(canon("background-image", "linear-gradient(in xyz 30deg, red, blue)").as_deref(), Some("linear-gradient(30deg in xyz-d65, red, blue)"));
        assert_eq!(canon("background-image", "linear-gradient(in oklch shorter hue to right bottom, red, blue)").as_deref(), Some("linear-gradient(to right bottom in oklch, red, blue)"));
        assert_eq!(canon("background-image", "linear-gradient(in hsl longer hue 30deg, red, blue)").as_deref(), Some("linear-gradient(30deg in hsl longer hue, red, blue)"));
        assert_eq!(canon("background-image", "radial-gradient(in lab ellipse 50% 40em, red, blue)").as_deref(), Some("radial-gradient(50% 40em in lab, red, blue)"));
        assert_eq!(comp("background-image", "radial-gradient(in lab ellipse 50% 40em, red, blue)").as_deref(), Some("radial-gradient(50% 640px in lab, rgb(255, 0, 0), rgb(0, 0, 255))"));
        assert_eq!(comp("background-image", "radial-gradient(at right center in lab, red, blue)").as_deref(), Some("radial-gradient(at 100% 50% in lab, rgb(255, 0, 0), rgb(0, 0, 255))"));
        assert_eq!(comp("background-image", "conic-gradient(in lab at left 10px top 50em, red, blue)").as_deref(), Some("conic-gradient(at 10px 800px in lab, rgb(255, 0, 0), rgb(0, 0, 255))"));

        // Invalid gradient interpolation methods.
        assert!(!is_valid("background-image", "linear-gradient(, red, blue)"));
        assert!(!is_valid("background-image", "linear-gradient(in, red, blue)"));
        assert!(!is_valid("background-image", "linear-gradient(in srgb shorter hue, red, blue)"));
        assert!(!is_valid("background-image", "linear-gradient(in shorter hue hsl, red, blue)"));
        assert!(!is_valid("background-image", "linear-gradient(90deg in hsl longer, black, transparent)"));

        // Gradient positions (valid, invalid, computed).
        assert_eq!(canon("background-image", "radial-gradient(at bottom right, red, blue)").as_deref(), Some("radial-gradient(at right bottom, red, blue)"));
        assert_eq!(canon("background-image", "radial-gradient(at bottom 10% right 20%, red, blue)").as_deref(), Some("radial-gradient(at right 20% bottom 10%, red, blue)"));
        assert_eq!(comp("background-image", "radial-gradient(at bottom 10% right 20%, red, blue)").as_deref(), Some("radial-gradient(at 80% 90%, rgb(255, 0, 0), rgb(0, 0, 255))"));
        assert_eq!(comp("background-image", "conic-gradient(at right 10px top 20px, red, blue)").as_deref(), Some("conic-gradient(at calc(100% - 10px) 20px, rgb(255, 0, 0), rgb(0, 0, 255))"));
        assert!(!is_valid("background-image", "radial-gradient(at top 0px, red, blue)"));
        assert!(!is_valid("background-image", "radial-gradient(at 10px 20% circle closest-side, red, blue)"));

        // Compositing & image-orientation parsing.
        for m in ["normal", "multiply", "screen", "overlay", "darken", "lighten", "color-dodge", "color-burn", "hard-light", "soft-light", "difference", "exclusion", "hue", "saturation", "color", "luminosity", "plus-lighter"] {
            assert!(is_valid("mix-blend-mode", m), "mix-blend-mode: {m}");
            assert!(is_valid("background-blend-mode", m), "background-blend-mode: {m}");
        }
        assert!(is_valid("image-orientation", "from-image"));
        assert!(is_valid("image-orientation", "none"));
        assert!(!is_valid("image-orientation", "30deg"));
        assert!(!is_valid("image-orientation", "flip"));
    }
}

// ----- Colours of CSS Color 4 and 5, serialized (CSS Color 4 §15) --------------------------

fn is_from(values: &[CV]) -> bool {
    values.iter().find(|v| !v.is_whitespace()).is_some_and(|f| matches!(f, CV::Token(Token::Ident(i)) if i.eq_ignore_ascii_case("from")))
}

fn has_none(values: &[CV]) -> bool {
    values.iter().any(|v| matches!(v, CV::Token(Token::Ident(i)) if i.eq_ignore_ascii_case("none")))
}

/// A math function's value as a specified colour channel keeps it:
/// `calc(150)`, `calc(50%)`, `calc(40deg)`, `calc(infinity)`.
fn calc_channel(v: &CV) -> String {
    use crate::values::Scalar;
    if has_relative_unit(v) {
        return serialize(v, false);
    }
    let num = |n: f32| {
        if n.is_nan() {
            "NaN".to_string()
        } else if n.is_infinite() {
            if n > 0.0 { "infinity".into() } else { "-infinity".into() }
        } else {
            crate::color::fmt_channel(n as f64)
        }
    };
    match crate::values::scalar(v) {
        Some(Scalar::Num(n)) => format!("calc({})", num(n)),
        Some(Scalar::Pct(p)) => format!("calc({}%)", num(p)),
        Some(Scalar::Deg(d)) => format!("calc({}deg)", num(d)),
        None => serialize(v, false),
    }
}

/// One channel of an absolute colour function, specified: numbers and
/// percentages resolved and clamped, math functions folded but kept.
fn spec_channel(v: &CV, kind: crate::color::Ch, clamp: &dyn Fn(f64) -> f64) -> Option<String> {
    use crate::color::Ch;
    Some(match v {
        CV::Token(Token::Ident(i)) if i.eq_ignore_ascii_case("none") => "none".into(),
        CV::Token(Token::Number(n, _)) => crate::color::fmt_channel(clamp(*n as f64)),
        CV::Token(Token::Percentage(p)) => match kind {
            Ch::Pct(of) => crate::color::fmt_channel(clamp(*p as f64 / 100.0 * of)),
            Ch::Hue => return None,
        },
        CV::Token(Token::Dimension(..)) => crate::color::fmt_channel(clamp(crate::values::parse_angle(v)? as f64)),
        CV::Function { .. } => calc_channel(v),
        _ => return None,
    })
}

/// The `/ alpha` part, specified: left out when it is 1.
fn spec_alpha(v: Option<&CV>) -> Option<String> {
    let Some(v) = v else { return Some(String::new()) };
    let text = match v {
        CV::Token(Token::Ident(i)) if i.eq_ignore_ascii_case("none") => "none".into(),
        CV::Token(Token::Number(n, _)) => crate::color::fmt_channel((*n as f64).clamp(0.0, 1.0)),
        CV::Token(Token::Percentage(p)) => crate::color::fmt_channel((*p as f64 / 100.0).clamp(0.0, 1.0)),
        CV::Function { .. } => calc_channel(v),
        _ => return None,
    };
    Some(if text == "1" { String::new() } else { format!(" / {text}") })
}

/// `lab()`, `lch()`, `oklab()`, `oklch()`, `color()`, and unresolved
/// `rgb()`/`hsl()`/`hwb()` as specified values.
fn absolute_color_specified(name: &str, values: &[CV]) -> Option<String> {
    use crate::color::Space;
    let has_commas = values.iter().any(|v| matches!(v, CV::Token(Token::Comma)));
    let is_legacy_fn = matches!(name, "rgb" | "rgba" | "hsl" | "hsla" | "hwb");
    if has_commas && !matches!(name, "rgb" | "rgba" | "hsl" | "hsla") {
        return None;
    }
    let mut items: Vec<&CV> = values.iter().filter(|v| !v.is_whitespace() && !matches!(v, CV::Token(Token::Comma))).collect();
    let first = if name == "color" { items.first().and_then(|v| v.ident()) } else { None };
    let (space, kinds, _, _) = crate::color::function_space(name, first)?;
    if name == "color" {
        items.remove(0);
    }
    let alpha = match items.iter().position(|v| matches!(v, CV::Token(Token::Delim('/')))) {
        Some(_) if has_commas => return None,
        Some(i) if items.len() == i + 2 => {
            let a = items[i + 1];
            items.truncate(i);
            Some(a)
        }
        Some(_) => return None,
        None if has_commas && items.len() == 4 => items.pop(),
        None => None,
    };
    if items.len() != 3 {
        return None;
    }
    let lightness_max = match space {
        Space::Lab | Space::Lch => Some(100.0),
        Space::Oklab | Space::Oklch => Some(1.0),
        _ => None,
    };
    let polar = matches!(space, Space::Lch | Space::Oklch);
    let mut parts = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let clamp = |v: f64| match (i, lightness_max) {
            (0, Some(max)) => v.clamp(0.0, max),
            (1, _) if polar => v.max(0.0),
            (2, _) if polar => v.rem_euclid(360.0),
            (_, _) if is_legacy_fn && space == Space::Srgb => v.clamp(0.0, 255.0),
            (0, _) if matches!(space, Space::Hsl | Space::Hwb) => v.rem_euclid(360.0),
            (1, _) if space == Space::Hsl => v.max(0.0),
            _ => v,
        };
        parts.push(spec_channel(item, kinds[i], &clamp)?);
    }
    let alpha = spec_alpha(alpha)?;
    let body = format!("{}{alpha}", parts.join(" "));
    let out_name = match name {
        "rgba" => "rgb",
        "hsla" => "hsl",
        n => n,
    };
    Some(if name == "color" { format!("color({} {body})", crate::color::space_name(space)) } else { format!("{out_name}({body})") })
}

/// A relative colour as a specified value: as written, with the origin
/// colour serialized and `rgba`/`hsla` named `rgb`/`hsl`.
fn relative_color_specified(name: &str, values: &[CV]) -> Option<String> {
    let name = match name {
        "rgba" => "rgb",
        "hsla" => "hsl",
        n => n,
    };
    let mut out = Vec::new();
    for (idx, v) in values.iter().filter(|v| !v.is_whitespace()).enumerate() {
        out.push(match v {
            CV::Token(Token::Ident(i)) => {
                let low = i.to_ascii_lowercase();
                if name == "color" && idx == 2 && low == "xyz" {
                    "xyz-d65".to_string()
                } else {
                    low
                }
            }
            CV::Token(Token::Comma) => return None,
            other => serialize(other, false),
        });
    }
    Some(format!("{name}({})", out.join(" ")))
}

/// `color-layers([<blend-mode>,]? <color>#)` as a specified value (CSS Color 6):
/// omits `normal` blend mode and serializes each layer colour.
fn color_layers_specified(values: &[CV]) -> Option<String> {
    let parts = crate::color::color_layers_parts(values)?;
    let mut out = String::from("color-layers(");
    if parts.blend_mode != crate::color::BlendMode::Normal {
        out.push_str(parts.blend_mode.as_str());
        out.push_str(", ");
    }
    for (i, layer) in parts.layers.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(&serialize(layer, false));
    }
    out.push(')');
    Some(out)
}

/// `color-mix()` as a specified value (CSS Color 5 §2.5): variadic (1+ items),
/// the default space and hue method left out, percentages after their colours,
/// and omitted when all items have equal percentages >= 100% / N.
fn color_mix_specified(values: &[CV]) -> Option<String> {
    use crate::color::{fmt_channel, mix_parts, space_name, Space};
    let parts = mix_parts(values)?;
    let mut out = String::from("color-mix(");
    if let Some(space) = parts.space.filter(|s| *s != Space::Oklab) {
        out.push_str("in ");
        out.push_str(space_name(space));
        if let Some(m) = parts.method.filter(|m| *m != "shorter") {
            out.push(' ');
            out.push_str(m);
            out.push_str(" hue");
        }
        out.push_str(", ");
    }
    let plain = |p: Option<&CV>| match p {
        Some(CV::Token(Token::Percentage(x))) => Some(*x as f64),
        _ => None,
    };
    let n = parts.sides.len();
    let has_math_pct = parts.sides.iter().any(|(_, p)| p.is_some() && plain(*p).is_none());
    let pct_str = |x: f64| format!("{}%", fmt_channel(x));
    let pct_texts: Vec<Option<String>> = if has_math_pct {
        parts.sides.iter().map(|(_, p)| p.map(|pv| serialize(pv, false))).collect()
    } else {
        let mut vals: Vec<Option<f64>> = parts.sides.iter().map(|(_, p)| plain(*p)).collect();
        let spec_sum: f64 = vals.iter().filter_map(|x| *x).sum();
        let unspec = vals.iter().filter(|x| x.is_none()).count();
        if unspec > 0 && unspec < n {
            let fill = ((100.0 - spec_sum) / unspec as f64).max(0.0);
            for v in &mut vals {
                if v.is_none() {
                    *v = Some(fill);
                }
            }
        }
        let all_none = vals.iter().all(|x| x.is_none());
        let equal_ge_share = if !all_none && vals.iter().all(|x| x.is_some()) {
            let first = vals[0].unwrap();
            let share = 100.0 / n as f64;
            first + 1e-9 >= share && vals.iter().all(|x| (x.unwrap() - first).abs() < 1e-9)
        } else {
            false
        };
        if all_none || equal_ge_share {
            vec![None; n]
        } else {
            vals.into_iter().map(|v| v.map(pct_str)).collect()
        }
    };
    for (i, ((c, _), t)) in parts.sides.iter().zip(pct_texts).enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(&serialize(c, false));
        if let Some(t) = t {
            out.push(' ');
            out.push_str(&t);
        }
    }
    out.push(')');
    Some(out)
}

/// The specified value of a CSS Color 4/5 colour that does not serialize
/// as legacy `rgb()`, or `None`.
fn modern_color_specified(v: &CV) -> Option<String> {
    let CV::Function { name, values } = v else { return None };
    let n = name.to_ascii_lowercase();
    match n.as_str() {
        "color-mix" => color_mix_specified(values),
        "color-layers" => color_layers_specified(values),
        "alpha" if is_from(values) => relative_color_specified("alpha", values),
        "rgb" | "rgba" | "hsl" | "hsla" | "hwb" | "lab" | "lch" | "oklab" | "oklch" | "color" if is_from(values) => relative_color_specified(&n, values),
        "lab" | "lch" | "oklab" | "oklch" | "color" => absolute_color_specified(&n, values),
        // Legacy colours with a missing channel can't be rgb().
        "rgb" | "rgba" | "hsl" | "hsla" | "hwb" if has_none(values) => {
            let r = crate::color::parse_rich(v, crate::values::Color::BLACK)?;
            // hsl() and hwb() keep their form (CSS Color 4 §15.3); rgb() has none.
            Some(crate::color::to_css(r))
        }
        // Legacy colours with unresolved relative-unit math keep modern syntax.
        "rgb" | "rgba" | "hsl" | "hsla" | "hwb" if values.iter().any(|x| matches!(x, CV::Function { .. }) && has_relative_unit(x)) => {
            absolute_color_specified(&n, values)
        }
        _ => None,
    }
}

/// The computed value of a CSS Color 4/5 colour that does not compute to
/// legacy `rgb()`: the colour in its own space, a mix in its mixing
/// space, relative and `none`-bearing legacy colours as `color(srgb …)`.
fn modern_color_computed(v: &CV, cctx: &crate::color::ColorCtx<'_>) -> Option<String> {
    use crate::color::{parse_rich_ctx, to_css_computed};
    let CV::Function { name, values } = v else { return None };
    let n = name.to_ascii_lowercase();
    let r = match n.as_str() {
        "color-mix" | "color-layers" | "lab" | "lch" | "oklab" | "oklch" | "color" | "alpha" => parse_rich_ctx(v, cctx)?,
        "rgb" | "rgba" | "hsl" | "hsla" | "hwb" if is_from(values) || has_none(values) => parse_rich_ctx(v, cctx)?,
        "rgb" | "rgba" | "hsl" | "hsla" | "hwb" if values.iter().any(|x| matches!(x, CV::Function { .. }) && has_relative_unit(x)) => {
            let r = parse_rich_ctx(v, cctx)?;
            return Some(color_text(r.to_color()));
        }
        "light-dark" => {
            let mut parts = values.split(|v| *v == CV::Token(Token::Comma));
            let first = parts.next()?;
            let second = parts.next()?;
            if parts.next().is_some() {
                return None;
            }
            let chosen = if cctx.dark { second } else { first };
            return match crate::values::non_ws(chosen).as_slice() {
                [one] => modern_color_computed(one, cctx),
                _ => None,
            };
        }
        _ => return None,
    };
    Some(to_css_computed(r))
}

// ----- Layered values: positions, sizes, shadows, background and mask -----------------------

/// `text` split at `sep` outside parentheses and quotes, each piece trimmed.
fn split_top(text: &str, sep: char) -> Vec<String> {
    let mut out = Vec::new();
    let (mut depth, mut quote, mut cur) = (0i32, None::<char>, String::new());
    for c in text.chars() {
        match (quote, c) {
            (Some(q), _) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => depth -= 1,
            (None, _) if c == sep && depth == 0 => {
                out.push(std::mem::take(&mut cur).trim().to_string());
                continue;
            }
            _ => {}
        }
        cur.push(c);
    }
    out.push(cur.trim().to_string());
    out.retain(|w| !w.is_empty());
    out
}

fn is_len_word(w: &str) -> bool {
    w.starts_with(|c: char| c.is_ascii_digit() || c == '-' || c == '+' || c == '.') || w.starts_with("calc(") || w.starts_with("min(") || w.starts_with("max(") || w.starts_with("clamp(")
}

/// A `<position>` as CSS Values 4 §8.3 serializes it: horizontal part
/// first, a lone value paired with `center`.
fn canonical_position(words: &[String]) -> Vec<String> {
    let horizontal = |w: &str| matches!(w, "left" | "right" | "x-start" | "x-end");
    let vertical = |w: &str| matches!(w, "top" | "bottom" | "y-start" | "y-end");
    let keyword = |w: &str| horizontal(w) || vertical(w) || w == "center";
    match words {
        [a] if vertical(a) => vec!["center".into(), a.clone()],
        [a] => vec![a.clone(), "center".into()],
        [a, b] if keyword(a) && keyword(b) && (vertical(a) || horizontal(b)) => vec![b.clone(), a.clone()],
        _ if words.len() >= 3 => {
            // Keyword groups, each with an optional offset.
            let mut groups: Vec<Vec<String>> = Vec::new();
            for w in words {
                if keyword(w) || groups.is_empty() {
                    groups.push(vec![w.clone()]);
                } else {
                    groups.last_mut().unwrap().push(w.clone());
                }
            }
            if groups.len() == 2 && (vertical(&groups[0][0]) || horizontal(&groups[1][0])) {
                groups.swap(0, 1);
            }
            groups.concat()
        }
        _ => words.to_vec(),
    }
}

/// A `<bg-size>`: two values unless one keyword (CSS Backgrounds 3, issue
/// 7802), `auto auto` as `auto`.
fn canonical_size(words: &[String]) -> Vec<String> {
    match words {
        [a] if matches!(a.as_str(), "cover" | "contain" | "auto") => words.to_vec(),
        [a] => vec![a.clone(), "auto".into()],
        [a, b] if a == "auto" && b == "auto" => vec!["auto".into()],
        _ => words.to_vec(),
    }
}

/// A `<repeat-style>` in its shortest form.
fn canonical_repeat(words: &[String]) -> Vec<String> {
    match words {
        [a, b] if a == "repeat" && b == "no-repeat" => vec!["repeat-x".into()],
        [a, b] if a == "no-repeat" && b == "repeat" => vec!["repeat-y".into()],
        [a, b] if a == b => vec![a.clone()],
        _ => words.to_vec(),
    }
}

/// A shadow with its colour first and `inset` last (CSSOM serializes the
/// canonical order of the grammar's components). `fill` pads the lengths
/// to `count` with `0px` and supplies `color`, for computed values.
fn canonical_shadow(words: &[String], fill: Option<(&str, usize)>) -> Vec<String> {
    if words.len() == 1 && words[0] == "none" {
        return words.to_vec();
    }
    let inset = words.iter().any(|w| w == "inset");
    let mut lengths: Vec<String> = words.iter().filter(|w| is_len_word(w)).cloned().collect();
    let mut color: Option<String> = words.iter().find(|w| *w != "inset" && !is_len_word(w)).cloned();
    if let Some((current, count)) = fill {
        if let Some(blur) = lengths.get_mut(2) {
            *blur = clamp_non_negative_token(blur);
        }
        while lengths.len() < count {
            lengths.push("0px".into());
        }
        if color.is_none() {
            color = Some(current.to_string());
        }
    }
    let mut out = Vec::new();
    out.extend(color);
    out.extend(lengths);
    if inset {
        out.push("inset".into());
    }
    out
}

/// Each comma-separated layer of `text` rewritten word by word.
fn per_layer(text: &str, f: &dyn Fn(&[String]) -> Vec<String>) -> String {
    split_top(text, ',').iter().map(|layer| f(&split_top(layer, ' ')).join(" ")).collect::<Vec<_>>().join(", ")
}

/// The `background` or `mask` shorthand as CSSOM serializes it: each
/// layer's components in the order of the longhands, those with their
/// initial value left out, `none` for a layer with nothing left.
fn layered_shorthand(property: &str, text: &str) -> String {
    let mask = property != "background";
    const REPEATS: [&str; 6] = ["repeat", "no-repeat", "repeat-x", "repeat-y", "space", "round"];
    const ATTACH: [&str; 3] = ["scroll", "fixed", "local"];
    const BOXES: [&str; 9] = ["border-box", "padding-box", "content-box", "text", "border-area", "fill-box", "stroke-box", "view-box", "no-clip"];
    const COMPOSITE: [&str; 4] = ["add", "subtract", "intersect", "exclude"];
    const MODE: [&str; 3] = ["alpha", "luminance", "match-source"];
    let position_word = |w: &str| matches!(w, "left" | "right" | "top" | "bottom" | "center") || is_len_word(w);
    let is_image = |w: &str| w == "none" || w.starts_with("url(") || w.split('(').next().is_some_and(|f| w.contains('(') && is_image_function(f));
    let layers = split_top(text, ',');
    let count = layers.len();
    let mut out = Vec::new();
    for (li, layer) in layers.iter().enumerate() {
        let words = split_top(layer, ' ');
        let (mut image, mut color, mut attach, mut composite, mut mode) = (None, None, None, None, None);
        let (mut pos, mut size, mut repeat, mut boxes) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let mut i = 0;
        while i < words.len() {
            let w = words[i].as_str();
            if w == "/" {
                while let Some(n) = words.get(i + 1) {
                    let keyword_size = matches!(n.as_str(), "cover" | "contain");
                    if size.len() == 2 || size.first().is_some_and(|s: &String| s == "cover" || s == "contain") || !(keyword_size || n == "auto" || is_len_word(n)) {
                        break;
                    }
                    size.push(n.clone());
                    i += 1;
                }
            } else if REPEATS.contains(&w) {
                repeat.push(w.to_string());
            } else if ATTACH.contains(&w) && !mask {
                attach = Some(w.to_string());
            } else if BOXES.contains(&w) {
                boxes.push(w.to_string());
            } else if mask && COMPOSITE.contains(&w) {
                composite = Some(w.to_string());
            } else if mask && MODE.contains(&w) {
                mode = Some(w.to_string());
            } else if is_image(w) {
                image = Some(w.to_string());
            } else if position_word(w) {
                pos.push(w.to_string());
            } else {
                color = Some(w.to_string());
            }
            i += 1;
        }
        let mut parts: Vec<String> = Vec::new();
        if let Some(img) = image.filter(|i| i != "none") {
            parts.push(img);
        }
        let size = canonical_size(&size);
        let pos = if pos.is_empty() { Vec::new() } else { canonical_position(&pos) };
        let size_initial = size.is_empty() || size == ["auto"];
        if !size_initial {
            let p = if pos.is_empty() { "0% 0%".to_string() } else { pos.join(" ") };
            parts.push(format!("{p} / {}", size.join(" ")));
        } else if !pos.is_empty() && pos != ["0%", "0%"] {
            parts.push(pos.join(" "));
        }
        let repeat = canonical_repeat(&repeat);
        if !repeat.is_empty() && repeat != ["repeat"] {
            parts.push(repeat.join(" "));
        }
        if let Some(a) = attach.filter(|a| a != "scroll") {
            parts.push(a);
        }
        let (default_origin, default_clip) = if mask { ("border-box", "border-box") } else { ("padding-box", "border-box") };
        let (origin, clip) = {
            let has_ba = boxes.iter().any(|b| b == "border-area");
            let has_text = boxes.iter().any(|b| b == "text");
            if !mask && has_ba && has_text {
                let vis = boxes.iter().find(|b| matches!(b.as_str(), "border-box" | "padding-box" | "content-box"));
                (vis.cloned().unwrap_or_else(|| "border-box".into()), "border-area text".into())
            } else {
                match boxes.as_slice() {
                    [] => (default_origin.to_string(), default_clip.to_string()),
                    [b] if b == "border-area" => ("border-box".into(), b.clone()),
                    [b] if b == "no-clip" => (default_origin.to_string(), b.clone()),
                    [b] if b == "text" => (default_origin.to_string(), b.clone()),
                    [b] => (b.clone(), b.clone()),
                    [a, b] if a == "border-area" || a == "no-clip" || a == "text" => (b.clone(), a.clone()),
                    [a, b, ..] => (a.clone(), b.clone()),
                }
            }
        };
        if origin != default_origin || clip != default_clip {
            if origin == clip {
                parts.push(origin);
            } else if ((clip == "border-area" || clip == "border-area text") && origin == "border-box")
                || ((clip == "no-clip" || clip == "text") && origin == default_origin)
            {
                parts.push(clip);
            } else {
                parts.push(format!("{origin} {clip}"));
            }
        }
        if let Some(c) = composite.filter(|c| c != "add") {
            parts.push(c);
        }
        if let Some(m) = mode.filter(|m| m != "match-source") {
            parts.push(m);
        }
        if let Some(c) = color.filter(|c| c != "transparent" && c != "rgba(0, 0, 0, 0)" && li + 1 == count) {
            parts.push(c);
        }
        out.push(if parts.is_empty() { "none".to_string() } else { parts.join(" ") });
    }
    out.join(", ")
}

/// The canonical shape of layered values, after item-by-item
/// serialization.
fn layered_shape(property: &str, text: String) -> String {
    match property {
        "background-position" | "mask-position" | "object-position" | "perspective-origin" => per_layer(&text, &|w| canonical_position(w)),
        "object-fit" => {
            let words = split_top(&text, ' ');
            match words.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
                ["contain", "scale-down"] | ["scale-down", "contain"] => "scale-down".into(),
                ["scale-down", "cover"] => "cover scale-down".into(),
                _ => text,
            }
        }
        "image-resolution" => {
            let words = split_top(&text, ' ');
            let mut from_image = false;
            let mut snap = false;
            let mut res: Option<String> = None;
            for w in &words {
                match w.as_str() {
                    "from-image" => from_image = true,
                    "snap" => snap = true,
                    _ => res = Some(w.clone()),
                }
            }
            let mut out = Vec::with_capacity(3);
            if from_image {
                out.push("from-image".to_string());
            }
            if let Some(r) = res {
                out.push(r);
            }
            if snap {
                out.push("snap".to_string());
            }
            if out.is_empty() { text } else { out.join(" ") }
        }
        "offset-position" | "offset-anchor" => {
            if matches!(text.as_str(), "auto" | "normal") {
                text
            } else {
                per_layer(&text, &|w| canonical_position(w))
            }
        }
        "background-size" | "mask-size" => per_layer(&text, &|w| canonical_size(w)),
        "background-repeat" | "mask-repeat" => per_layer(&text, &|w| canonical_repeat(w)),
        "background-clip" => per_layer(&text, &|w| {
            if w.len() == 2 && w[0] == "text" && w[1] == "border-area" {
                vec!["border-area".into(), "text".into()]
            } else {
                w.to_vec()
            }
        }),
        "box-shadow" | "text-shadow" => per_layer(&text, &|w| canonical_shadow(w, None)),
        "background" | "mask" | "-webkit-mask" => layered_shorthand(property, &text),
        "clip-path" | "offset-path" => canonical_clip_path(&text, "border-box"),
        "border-shape" => canonical_border_shape(&text),
        "shape-outside" => canonical_clip_path(&text, "margin-box"),
        "scroll-timeline" | "view-timeline" => text
            .split(", ")
            .map(|layer| {
                let words = split_top(layer, ' ');
                if words.len() == 2 && words[1] == "block" {
                    words[0].clone()
                } else {
                    layer.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join(", "),
        "view-timeline-inset" => text
            .split(", ")
            .map(|layer| {
                let words = split_top(layer, ' ');
                if words.len() == 2 && words[0] == words[1] {
                    words[0].clone()
                } else {
                    layer.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join(", "),
        "animation-timeline" => text
            .split(", ")
            .map(|layer| {
                if let Some(inner) = layer.strip_prefix("scroll(").and_then(|s| s.strip_suffix(')')) {
                    let words = split_top(inner, ' ');
                    let mut scroller: Option<&str> = None;
                    let mut axis: Option<&str> = None;
                    for w in &words {
                        match w.as_str() {
                            "nearest" | "root" | "self" => scroller = Some(w.as_str()),
                            "block" | "inline" | "x" | "y" => axis = Some(w.as_str()),
                            _ => {}
                        }
                    }
                    let mut out = Vec::new();
                    if let Some(s) = scroller.filter(|&s| s != "nearest") {
                        out.push(s);
                    }
                    if let Some(a) = axis.filter(|&a| a != "block") {
                        out.push(a);
                    }
                    format!("scroll({})", out.join(" "))
                } else if let Some(inner) = layer.strip_prefix("view(").and_then(|s| s.strip_suffix(')')) {
                    let words = split_top(inner, ' ');
                    let mut axis: Option<&str> = None;
                    let mut insets: Vec<&str> = Vec::new();
                    for w in &words {
                        match w.as_str() {
                            "block" | "inline" | "x" | "y" => axis = Some(w.as_str()),
                            other if !other.is_empty() => insets.push(other),
                            _ => {}
                        }
                    }
                    if insets.len() == 2 && insets[0] == insets[1] {
                        insets.pop();
                    }
                    if insets == ["auto"] {
                        insets.clear();
                    }
                    let mut out = Vec::new();
                    if let Some(a) = axis.filter(|&a| a != "block") {
                        out.push(a);
                    }
                    out.extend(insets);
                    format!("view({})", out.join(" "))
                } else {
                    layer.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join(", "),
        "grid-template-columns" | "grid-template-rows" | "grid-template" | "grid" => {
            // In `subgrid`, empty `[]` line-name placeholders are significant
            // and must be preserved (CSS Grid 2 §2.1).
            if text.starts_with("subgrid") {
                return text;
            }
            let mut s = text;
            loop {
                let next = s
                    .replace(", [] ", ", ")
                    .replace(" [] ", " ")
                    .replace(" []", "")
                    .replace("[] ", "");
                if next == s {
                    break;
                }
                s = next;
            }
            let s = s.trim().to_string();
            if matches!(property, "grid-template" | "grid") && s == "none / none" {
                "none".into()
            } else {
                s
            }
        }
        "font-feature-settings" if text != "normal" => text
            .split(", ")
            .map(|entry| {
                let mut it = entry.split(' ');
                let tag = it.next().unwrap_or("");
                match it.next() {
                    Some("1") | Some("on") | None => tag.to_string(),
                    Some("off") => format!("{tag} 0"),
                    Some(v) => format!("{tag} {v}"),
                }
            })
            .collect::<Vec<_>>()
            .join(", "),
        "transform" => canonical_transform_angles(&text),
        _ => text,
    }
}

// ----- SVG path, clip-path and gradient canonicalization ------------------------------------

/// Parse and canonically serialize SVG path data (CSS Shapes 1 / SVG 2).
/// Returns `None` for empty or syntactically invalid path strings.
fn canonical_svg_path(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut i = 0;
    let skip_ws_comma = |i: &mut usize, allow_comma: bool| {
        let mut saw_comma = false;
        while *i < bytes.len() {
            match bytes[*i] {
                b' ' | b'\t' | b'\r' | b'\n' | 0x0C => *i += 1,
                b',' if allow_comma && !saw_comma => {
                    saw_comma = true;
                    *i += 1;
                }
                _ => break,
            }
        }
    };
    let parse_num = |i: &mut usize| -> Option<f32> {
        let start = *i;
        if *i < bytes.len() && matches!(bytes[*i], b'+' | b'-') {
            *i += 1;
        }
        let mut digits = false;
        while *i < bytes.len() && bytes[*i].is_ascii_digit() {
            digits = true;
            *i += 1;
        }
        if *i < bytes.len() && bytes[*i] == b'.' {
            *i += 1;
            while *i < bytes.len() && bytes[*i].is_ascii_digit() {
                digits = true;
                *i += 1;
            }
        }
        if !digits {
            *i = start;
            return None;
        }
        if *i < bytes.len() && matches!(bytes[*i], b'e' | b'E') {
            let exp_start = *i;
            *i += 1;
            if *i < bytes.len() && matches!(bytes[*i], b'+' | b'-') {
                *i += 1;
            }
            let mut ed = false;
            while *i < bytes.len() && bytes[*i].is_ascii_digit() {
                ed = true;
                *i += 1;
            }
            if !ed {
                *i = exp_start;
            }
        }
        std::str::from_utf8(&bytes[start..*i]).ok()?.parse::<f32>().ok()
    };
    let parse_flag = |i: &mut usize| -> Option<u8> {
        match bytes.get(*i) {
            Some(b'0') => {
                *i += 1;
                Some(0)
            }
            Some(b'1') => {
                *i += 1;
                Some(1)
            }
            _ => None,
        }
    };
    let mut out = Vec::<String>::new();
    let mut first = true;
    skip_ws_comma(&mut i, false);
    while i < bytes.len() {
        let cmd = bytes[i] as char;
        if !cmd.is_ascii_alphabetic() {
            return None;
        }
        if first && !matches!(cmd, 'M' | 'm') {
            return None;
        }
        first = false;
        i += 1;
        let argc = match cmd {
            'Z' | 'z' => 0,
            'H' | 'h' | 'V' | 'v' => 1,
            'M' | 'm' | 'L' | 'l' | 'T' | 't' => 2,
            'S' | 's' | 'Q' | 'q' => 4,
            'C' | 'c' => 6,
            'A' | 'a' => 7,
            _ => return None,
        };
        if argc == 0 {
            out.push("Z".into());
            skip_ws_comma(&mut i, false);
            continue;
        }
        let mut cur_cmd = cmd;
        let mut count = 0usize;
        loop {
            skip_ws_comma(&mut i, count > 0);
            if i >= bytes.len() || bytes[i].is_ascii_alphabetic() {
                if count == 0 {
                    return None;
                }
                break;
            }
            out.push(cur_cmd.to_string());
            if matches!(cur_cmd, 'A' | 'a') {
                for arg in 0..7 {
                    if arg > 0 {
                        skip_ws_comma(&mut i, true);
                    }
                    if arg == 3 || arg == 4 {
                        out.push(parse_flag(&mut i)?.to_string());
                    } else {
                        out.push(format_number(parse_num(&mut i)?));
                    }
                }
            } else {
                for arg in 0..argc {
                    if arg > 0 {
                        skip_ws_comma(&mut i, true);
                    }
                    out.push(format_number(parse_num(&mut i)?));
                }
            }
            count += 1;
            cur_cmd = match cur_cmd {
                'M' => 'L',
                'm' => 'l',
                other => other,
            };
        }
    }
    if out.is_empty() { None } else { Some(out.join(" ")) }
}

fn zero_to_px(w: &str) -> String {
    if w == "0" || w == "+0" || w == "-0" { "0px".into() } else { w.to_string() }
}

fn clamp_non_negative_token(w: &str) -> String {
    if let Some(num) = w.strip_suffix("px") {
        if let Ok(n) = num.parse::<f32>() {
            if n < 0.0 {
                return "0px".into();
            }
        }
    } else if let Some(num) = w.strip_suffix('%') {
        if let Ok(n) = num.parse::<f32>() {
            if n < 0.0 {
                return "0%".into();
            }
        }
    }
    w.to_string()
}

fn expand_four_sides(words: &[String]) -> Option<[String; 4]> {
    match words {
        [a] => Some([a.clone(), a.clone(), a.clone(), a.clone()]),
        [a, b] => Some([a.clone(), b.clone(), a.clone(), b.clone()]),
        [a, b, c] => Some([a.clone(), b.clone(), c.clone(), b.clone()]),
        [a, b, c, d] => Some([a.clone(), b.clone(), c.clone(), d.clone()]),
        _ => None,
    }
}

fn canonical_shape_position(words: &[String]) -> Vec<String> {
    canonical_position(words).into_iter().map(|w| zero_to_px(&w)).collect()
}

fn canonical_round_radii(words: &[String], drop_all_zero: bool) -> Option<String> {
    let converted: Vec<String> = words.iter().map(|w| if w == "/" { "/".into() } else { zero_to_px(w) }).collect();
    let (lhs, rhs) = if let Some(slash) = converted.iter().position(|w| w == "/") {
        let l = expand_four_sides(&converted[..slash])
            .map(reduce_four_sides)
            .unwrap_or_else(|| converted[..slash].to_vec());
        let r = expand_four_sides(&converted[slash + 1..])
            .map(reduce_four_sides)
            .unwrap_or_else(|| converted[slash + 1..].to_vec());
        if l == r { (l, None) } else { (l, Some(r)) }
    } else {
        let l = expand_four_sides(&converted)
            .map(reduce_four_sides)
            .unwrap_or(converted);
        (l, None)
    };
    let all_zero = lhs.iter().all(|w| w == "0px" || w == "0%")
        && rhs.as_ref().is_none_or(|r| r.iter().all(|w| w == "0px" || w == "0%"));
    if drop_all_zero && all_zero {
        return None;
    }
    match rhs {
        Some(r) => Some(format!("{} / {}", lhs.join(" "), r.join(" "))),
        None => Some(lhs.join(" ")),
    }
}

fn canonical_basic_shape(func: &str) -> String {
    let Some(open) = func.find('(') else { return func.to_string() };
    let Some(inner) = func[open + 1..].strip_suffix(')') else { return func.to_string() };
    let name = func[..open].to_ascii_lowercase();
    match name.as_str() {
        "ray" => {
            let words = split_top(inner, ' ');
            let is_size = |w: &str| {
                matches!(
                    w.to_ascii_lowercase().as_str(),
                    "closest-side" | "closest-corner" | "farthest-side" | "farthest-corner" | "sides"
                )
            };
            let is_angle = |w: &str| {
                let lw = w.to_ascii_lowercase();
                lw.ends_with("deg") || lw.ends_with("rad") || lw.ends_with("grad") || lw.ends_with("turn")
                    || (lw.starts_with("calc(") && !lw.contains('%') && !lw.contains("px"))
            };
            let mut angle: Option<String> = None;
            let mut size: Option<String> = None;
            let mut contain = false;
            let mut pos: Vec<String> = Vec::new();
            let mut i = 0;
            while i < words.len() {
                let lw = words[i].to_ascii_lowercase();
                if lw == "at" {
                    i += 1;
                    while i < words.len() {
                        let pw = words[i].to_ascii_lowercase();
                        if pw == "contain" || is_size(&pw) || (angle.is_none() && is_angle(&pw)) {
                            break;
                        }
                        pos.push(words[i].clone());
                        i += 1;
                    }
                    continue;
                } else if lw == "contain" {
                    contain = true;
                } else if is_size(&lw) {
                    size = Some(lw);
                } else if angle.is_none() {
                    angle = Some(words[i].clone());
                }
                i += 1;
            }
            let mut out: Vec<String> = Vec::new();
            if let Some(a) = angle {
                out.push(a);
            }
            if let Some(sz) = size.filter(|s| s != "closest-side") {
                out.push(sz);
            }
            if contain {
                out.push("contain".into());
            }
            if !pos.is_empty() {
                out.push("at".into());
                out.extend(pos);
            }
            format!("ray({})", out.join(" "))
        }
        "inset" | "xywh" | "rect" => {
            let words = split_top(inner, ' ');
            let drop_zero_round = name != "inset";
            let (main_raw, round_raw) = if let Some(rpos) = words.iter().position(|w| w.eq_ignore_ascii_case("round")) {
                (&words[..rpos], Some(&words[rpos + 1..]))
            } else {
                (words.as_slice(), None)
            };
            let main: Vec<String> = main_raw.iter().map(|w| zero_to_px(w)).collect();
            let main = if name == "inset" {
                expand_four_sides(&main).map(reduce_four_sides).unwrap_or(main)
            } else {
                main
            };
            match round_raw.and_then(|r| canonical_round_radii(r, drop_zero_round)) {
                Some(radii) => format!("{name}({} round {radii})", main.join(" ")),
                None => format!("{name}({})", main.join(" ")),
            }
        }
        "circle" | "ellipse" => {
            let words = split_top(inner, ' ');
            let at_pos = words.iter().position(|w| w.eq_ignore_ascii_case("at"));
            let (rad_words, pos_words) = match at_pos {
                Some(p) => (&words[..p], Some(&words[p + 1..])),
                None => (words.as_slice(), None),
            };
            let mut rad: Vec<String> = rad_words.iter().map(|w| zero_to_px(w)).collect();
            if name == "circle" && rad == ["closest-side"] {
                rad.clear();
            } else if name == "ellipse" && (rad == ["closest-side"] || rad == ["closest-side", "closest-side"]) {
                rad.clear();
            }
            let mut out = rad;
            if let Some(pw) = pos_words {
                let cp = canonical_shape_position(pw);
                if !cp.is_empty() {
                    out.push("at".into());
                    out.extend(cp);
                }
            }
            format!("{name}({})", out.join(" "))
        }
        "polygon" => {
            let mut segs = split_top(inner, ',');
            if let Some(first) = segs.first().cloned() {
                let fw = split_top(&first, ' ');
                let is_header = fw.iter().any(|w| matches!(w.to_ascii_lowercase().as_str(), "nonzero" | "evenodd" | "round"));
                if is_header {
                    let mut out_hdr = Vec::new();
                    let mut i = 0;
                    while i < fw.len() {
                        let lo = fw[i].to_ascii_lowercase();
                        if lo == "nonzero" {
                            i += 1;
                        } else if lo == "evenodd" {
                            out_hdr.push("evenodd".into());
                            i += 1;
                        } else if lo == "round" {
                            if let Some(r) = fw.get(i + 1) {
                                let r = zero_to_px(r);
                                if r != "0px" && r != "0%" {
                                    out_hdr.push("round".into());
                                    out_hdr.push(r);
                                }
                                i += 2;
                            } else {
                                i += 1;
                            }
                        } else {
                            out_hdr.push(fw[i].clone());
                            i += 1;
                        }
                    }
                    if out_hdr.is_empty() {
                        segs.remove(0);
                    } else {
                        segs[0] = out_hdr.join(" ");
                    }
                }
            }
            let norm: Vec<String> = segs
                .into_iter()
                .map(|s| split_top(&s, ' ').into_iter().map(|w| zero_to_px(&w)).collect::<Vec<_>>().join(" "))
                .collect();
            format!("polygon({})", norm.join(", "))
        }
        "path" => {
            let segs = split_top(inner, ',');
            let (rule, raw_str) = match segs.as_slice() {
                [r, s] => (Some(r.to_ascii_lowercase()), s.as_str()),
                [s] => (None, s.as_str()),
                _ => return func.to_string(),
            };
            let unquoted = raw_str.trim().strip_prefix('"').and_then(|s| s.strip_suffix('"'))
                .or_else(|| raw_str.trim().strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
                .unwrap_or(raw_str.trim());
            let path_data = canonical_svg_path(unquoted).unwrap_or_else(|| unquoted.to_string());
            if rule.as_deref() == Some("evenodd") {
                format!("path(evenodd, \"{path_data}\")")
            } else {
                format!("path(\"{path_data}\")")
            }
        }
        "shape" => canonical_shape_fn(inner, false),
        _ => func.to_string(),
    }
}

fn canonical_shape_fn_position(words: &[String], computed: bool) -> String {
    let is_h = |w: &str| matches!(w, "left" | "right" | "x-start" | "x-end");
    let is_v = |w: &str| matches!(w, "top" | "bottom" | "y-start" | "y-end");
    let kw_to_pct = |w: &str| -> Option<&'static str> {
        match w {
            "left" | "top" | "x-start" | "y-start" => Some("0%"),
            "center" => Some("50%"),
            "right" | "bottom" | "x-end" | "y-end" => Some("100%"),
            _ => None,
        }
    };
    let resolve_axis = |kw: &str, off: &str| -> String {
        match kw {
            "left" | "top" | "x-start" | "y-start" => off.to_string(),
            "right" | "bottom" | "x-end" | "y-end" => {
                if let Some((p, x)) = parse_lin_lp(off) {
                    format_lin_lp(100.0 - p, -x)
                } else {
                    format!("calc(100% - {off})")
                }
            }
            _ => off.to_string(),
        }
    };
    let mut pair: Vec<String> = match words {
        [a] => {
            if is_v(a) {
                vec!["center".into(), a.clone()]
            } else {
                vec![a.clone(), "center".into()]
            }
        }
        [a, b] => {
            if is_v(a) || is_h(b) {
                vec![b.clone(), a.clone()]
            } else {
                vec![a.clone(), b.clone()]
            }
        }
        [a, b, c] => {
            if computed {
                if is_h(a) {
                    if is_v(b) {
                        vec![kw_to_pct(a).unwrap_or(a).into(), resolve_axis(b, c)]
                    } else {
                        vec![resolve_axis(a, b), kw_to_pct(c).unwrap_or(c).into()]
                    }
                } else if is_v(a) {
                    if is_h(b) {
                        vec![resolve_axis(b, c), kw_to_pct(a).unwrap_or(a).into()]
                    } else {
                        vec![kw_to_pct(c).unwrap_or(c).into(), resolve_axis(a, b)]
                    }
                } else {
                    words.to_vec()
                }
            } else if is_v(a) {
                if is_h(b) {
                    vec![b.clone(), c.clone(), a.clone()]
                } else {
                    vec![c.clone(), a.clone(), b.clone()]
                }
            } else {
                words.to_vec()
            }
        }
        [a, b, c, d] => {
            let (hx, hy) = if is_v(a) {
                ((c.as_str(), d.as_str()), (a.as_str(), b.as_str()))
            } else {
                ((a.as_str(), b.as_str()), (c.as_str(), d.as_str()))
            };
            if computed {
                vec![resolve_axis(hx.0, hx.1), resolve_axis(hy.0, hy.1)]
            } else {
                vec![hx.0.into(), hx.1.into(), hy.0.into(), hy.1.into()]
            }
        }
        _ => words.to_vec(),
    };
    if computed && pair.len() == 2 {
        if let Some(p) = kw_to_pct(&pair[0]) {
            pair[0] = p.into();
        }
        if let Some(p) = kw_to_pct(&pair[1]) {
            pair[1] = p.into();
        }
    }
    pair.join(" ")
}

fn canonical_shape_control_point(seg: &str, default_origin: &str, computed: bool) -> String {
    let words: Vec<String> = split_top(seg, ' ').into_iter().map(|w| w.to_ascii_lowercase()).collect();
    let (coords, origin) = if words.len() >= 3 && words[words.len() - 2] == "from" {
        let orig = words[words.len() - 1].as_str();
        (&words[..words.len() - 2], Some(orig))
    } else {
        (words.as_slice(), None)
    };
    let effective_origin = origin.unwrap_or(default_origin);
    let coord_str = if effective_origin == "origin" {
        canonical_shape_fn_position(coords, computed)
    } else {
        coords.join(" ")
    };
    if let Some(orig) = origin {
        if orig != default_origin {
            return format!("{coord_str} from {orig}");
        }
    }
    coord_str
}

fn canonical_shape_fn(inner: &str, computed: bool) -> String {
    let mut segs = split_top(inner, ',');
    if let Some(first) = segs.first_mut() {
        let mut fw: Vec<String> = split_top(first, ' ').into_iter().map(|w| w.to_ascii_lowercase()).collect();
        let fill_rule = if fw.first().is_some_and(|w| w == "evenodd") {
            fw.remove(0);
            Some("evenodd")
        } else {
            if fw.first().is_some_and(|w| w == "nonzero") {
                fw.remove(0);
            }
            None
        };
        let rest = if fw.first().is_some_and(|w| w == "from") {
            format!("from {}", canonical_shape_fn_position(&fw[1..], computed))
        } else {
            fw.join(" ")
        };
        *first = match fill_rule {
            Some(r) => format!("{r} {rest}"),
            None => rest,
        };
    }
    for seg in segs.iter_mut().skip(1) {
        let words: Vec<String> = split_top(seg, ' ').into_iter().map(|w| w.to_ascii_lowercase()).collect();
        let Some(cmd) = words.first().map(String::as_str) else { continue };
        match cmd {
            "move" | "line" if words.len() >= 3 => {
                let dir = words[1].as_str();
                let pos = if dir == "to" {
                    canonical_shape_fn_position(&words[2..], computed)
                } else {
                    words[2..].join(" ")
                };
                *seg = format!("{cmd} {dir} {pos}");
            }
            "hline" | "vline" if words.len() >= 3 => {
                let dir = words[1].as_str();
                let mut val = words[2].clone();
                if computed && dir == "to" {
                    val = match val.as_str() {
                        "left" | "top" | "x-start" | "y-start" => "0%".into(),
                        "center" => "50%".into(),
                        "right" | "bottom" | "x-end" | "y-end" => "100%".into(),
                        _ => val,
                    };
                }
                *seg = format!("{cmd} {dir} {val}");
            }
            "curve" | "smooth" if words.len() >= 3 => {
                let dir = words[1].as_str();
                let default_origin = if dir == "to" { "origin" } else { "start" };
                let with_pos = words.iter().position(|w| w == "with");
                let end_words = match with_pos {
                    Some(p) => &words[2..p],
                    None => &words[2..],
                };
                let end_str = if dir == "to" {
                    canonical_shape_fn_position(end_words, computed)
                } else {
                    end_words.join(" ")
                };
                if let Some(p) = with_pos {
                    let after_with = words[p + 1..].join(" ");
                    let cps: Vec<String> = split_top(&after_with, '/')
                        .into_iter()
                        .map(|cp| canonical_shape_control_point(&cp, default_origin, computed))
                        .collect();
                    *seg = format!("{cmd} {dir} {end_str} with {}", cps.join(" / "));
                } else {
                    *seg = format!("{cmd} {dir} {end_str}");
                }
            }
            "arc" if words.len() >= 3 => {
                let dir = words[1].as_str();
                let of_pos = words.iter().position(|w| w == "of");
                let end_words = match of_pos {
                    Some(p) => &words[2..p],
                    None => &words[2..],
                };
                let end_str = if dir == "to" {
                    canonical_shape_fn_position(end_words, computed)
                } else {
                    end_words.join(" ")
                };
                let mut out = format!("arc {dir} {end_str}");
                if let Some(p) = of_pos {
                    let rest = &words[p + 1..];
                    let mut radii = Vec::new();
                    let mut cw = false;
                    let mut large = false;
                    let mut rotate: Option<String> = None;
                    let mut i = 0;
                    while i < rest.len() {
                        match rest[i].as_str() {
                            "cw" => { cw = true; i += 1; }
                            "ccw" => { i += 1; }
                            "large" => { large = true; i += 1; }
                            "small" => { i += 1; }
                            "rotate" => {
                                if let Some(a) = rest.get(i + 1) {
                                    if a != "0deg" && a != "0" && a != "0rad" && a != "0grad" && a != "0turn" {
                                        rotate = Some(a.clone());
                                    }
                                    i += 2;
                                } else {
                                    i += 1;
                                }
                            }
                            other => {
                                radii.push(other.to_string());
                                i += 1;
                            }
                        }
                    }
                    out.push_str(" of ");
                    out.push_str(&radii.join(" "));
                    if cw { out.push_str(" cw"); }
                    if large { out.push_str(" large"); }
                    if let Some(a) = rotate {
                        out.push_str(" rotate ");
                        out.push_str(&a);
                    }
                }
                *seg = out;
            }
            _ => {
                *seg = words.join(" ");
            }
        }
    }
    format!("shape({})", segs.join(", "))
}

fn canonical_border_shape(text: &str) -> String {
    let words = split_top(text, ' ');
    if words.len() == 1 && words[0].eq_ignore_ascii_case("none") {
        return "none".to_string();
    }
    let mut pairs: Vec<(String, Option<String>)> = Vec::new();
    let mut i = 0;
    while i < words.len() {
        let shape = canonical_basic_shape(&words[i]);
        i += 1;
        let gbox = if i < words.len() && words[i].ends_with("-box") {
            let b = words[i].to_ascii_lowercase();
            i += 1;
            Some(b)
        } else {
            None
        };
        pairs.push((shape, gbox));
    }
    if pairs.len() == 1 {
        let (s, b) = &pairs[0];
        match b.as_deref().filter(|&b| b != "half-border-box") {
            Some(b) => format!("{s} {b}"),
            None => s.clone(),
        }
    } else if pairs.len() == 2 {
        let (s0, b0) = &pairs[0];
        let (s1, b1) = &pairs[1];
        let mut out = Vec::new();
        out.push(s0.clone());
        if let Some(b) = b0.as_deref().filter(|&b| b != "border-box") {
            out.push(b.to_string());
        }
        out.push(s1.clone());
        if let Some(b) = b1.as_deref().filter(|&b| b != "padding-box") {
            out.push(b.to_string());
        }
        out.join(" ")
    } else {
        text.to_string()
    }
}

fn computed_border_shape(text: &str) -> String {
    let words = split_top(text, ' ');
    if words.len() == 1 && words[0].eq_ignore_ascii_case("none") {
        return "none".to_string();
    }
    let mut pairs: Vec<(String, Option<String>)> = Vec::new();
    let mut i = 0;
    while i < words.len() {
        let shape = computed_clip_path(&canonical_basic_shape(&words[i]), false);
        i += 1;
        let gbox = if i < words.len() && words[i].ends_with("-box") {
            let b = words[i].to_ascii_lowercase();
            i += 1;
            Some(b)
        } else {
            None
        };
        pairs.push((shape, gbox));
    }
    if pairs.len() == 2 {
        let b0 = pairs[0].1.as_deref().unwrap_or("border-box");
        let b1 = pairs[1].1.as_deref().unwrap_or("padding-box");
        if pairs[0].0 == pairs[1].0 && b0 == b1 {
            return if b0 == "half-border-box" {
                pairs[0].0.clone()
            } else {
                format!("{} {b0}", pairs[0].0)
            };
        }
        let mut out = Vec::new();
        out.push(pairs[0].0.clone());
        if b0 != "border-box" {
            out.push(b0.to_string());
        }
        out.push(pairs[1].0.clone());
        if b1 != "padding-box" {
            out.push(b1.to_string());
        }
        return out.join(" ");
    }
    if pairs.len() == 1 {
        let b0 = pairs[0].1.as_deref().unwrap_or("half-border-box");
        return if b0 == "half-border-box" {
            pairs[0].0.clone()
        } else {
            format!("{} {b0}", pairs[0].0)
        };
    }
    text.to_string()
}

fn canonical_clip_path(text: &str, default_box: &str) -> String {
    let low = text.to_ascii_lowercase();
    if low.contains("linear-gradient(") || low.contains("radial-gradient(") || low.contains("conic-gradient(") {
        return canonicalize_gradients_in_text(text, false);
    }
    let words = split_top(text, ' ');
    let is_shape = |w: &str| {
        w.contains('(') && !w.to_ascii_lowercase().starts_with("url(")
    };
    let mut shape: Option<String> = None;
    let mut gbox: Option<String> = None;
    let mut other: Vec<String> = Vec::new();
    for w in words {
        if is_shape(&w) {
            shape = Some(canonical_basic_shape(&w));
        } else if w.ends_with("-box") {
            gbox = Some(w);
        } else {
            other.push(w);
        }
    }
    if let Some(s) = shape {
        match gbox.filter(|b| b != default_box) {
            Some(b) => format!("{s} {b}"),
            None => s,
        }
    } else if let Some(b) = gbox {
        b
    } else {
        other.join(" ")
    }
}

/// Parse a computed `<length-percentage>` (`10px`, `5%`, `calc(5% + 10px)`, `calc(10px + 5%)`)
/// into `(pct, px)`.
fn parse_lin_lp(s: &str) -> Option<(f32, f32)> {
    let s = s.trim();
    if let Some(n) = s.strip_suffix("px").and_then(|x| x.parse::<f32>().ok()) {
        return Some((0.0, n));
    }
    if let Some(n) = s.strip_suffix('%').and_then(|x| x.parse::<f32>().ok()) {
        return Some((n, 0.0));
    }
    if s == "0" {
        return Some((0.0, 0.0));
    }
    let inner = s.strip_prefix("calc(")?.strip_suffix(')')?.trim();
    let mut pct = 0.0f32;
    let mut px = 0.0f32;
    let mut sign = 1.0f32;
    for tok in inner.split_whitespace() {
        match tok {
            "+" => sign = 1.0,
            "-" => sign = -1.0,
            _ => {
                if let Some(n) = tok.strip_suffix("px").and_then(|x| x.parse::<f32>().ok()) {
                    px += sign * n;
                } else if let Some(n) = tok.strip_suffix('%').and_then(|x| x.parse::<f32>().ok()) {
                    pct += sign * n;
                } else {
                    return None;
                }
                sign = 1.0;
            }
        }
    }
    Some((pct, px))
}

fn format_lin_lp(pct: f32, px: f32) -> String {
    let p_zero = pct.abs() < 1e-6;
    let x_zero = px.abs() < 1e-6;
    if p_zero {
        format!("{}px", format_number(if x_zero { 0.0 } else { px }))
    } else if x_zero {
        format!("{}%", format_number(pct))
    } else if px < 0.0 {
        format!("calc({}% - {}px)", format_number(pct), format_number(-px))
    } else {
        format!("calc({}% + {}px)", format_number(pct), format_number(px))
    }
}

fn format_lin_lp_keep_pct(pct: f32, px: f32) -> String {
    let p_val = if pct.abs() < 1e-6 { 0.0 } else { pct };
    let x_zero = px.abs() < 1e-6;
    if x_zero {
        format!("{}%", format_number(p_val))
    } else if px < 0.0 {
        format!("calc({}% - {}px)", format_number(p_val), format_number(-px))
    } else {
        format!("calc({}% + {}px)", format_number(p_val), format_number(px))
    }
}

fn computed_position_2d(pos: &[String]) -> Vec<String> {
    let pos_word = |w: &str| match w {
        "left" | "top" => Some("0%"),
        "center" => Some("50%"),
        "right" | "bottom" => Some("100%"),
        _ => None,
    };
    let edge_offset = |edge: &str, val: &str| -> String {
        match edge {
            "left" | "top" => zero_to_px(val),
            "right" | "bottom" => {
                if let Some((p, x)) = parse_lin_lp(val) {
                    format_lin_lp(100.0 - p, -x)
                } else {
                    format!("calc(100% - {val})")
                }
            }
            _ => zero_to_px(val),
        }
    };
    match pos.len() {
        1 => {
            let x = pos[0].as_str();
            let (px, py) = if matches!(x, "top" | "bottom") { ("center", x) } else { (x, "center") };
            vec![
                pos_word(px).map(str::to_string).unwrap_or_else(|| zero_to_px(px)),
                pos_word(py).map(str::to_string).unwrap_or_else(|| zero_to_px(py)),
            ]
        }
        2 => {
            let (px, py) = (pos[0].as_str(), pos[1].as_str());
            let (px, py) = if matches!(px, "top" | "bottom") || matches!(py, "left" | "right") {
                (py, px)
            } else {
                (px, py)
            };
            vec![
                pos_word(px).map(str::to_string).unwrap_or_else(|| zero_to_px(px)),
                pos_word(py).map(str::to_string).unwrap_or_else(|| zero_to_px(py)),
            ]
        }
        4 => {
            let (k1, v1, k2, v2) = (pos[0].as_str(), pos[1].as_str(), pos[2].as_str(), pos[3].as_str());
            if matches!(k1, "top" | "bottom") || matches!(k2, "left" | "right") {
                vec![edge_offset(k2, v2), edge_offset(k1, v1)]
            } else {
                vec![edge_offset(k1, v1), edge_offset(k2, v2)]
            }
        }
        _ => pos.iter().map(|p| pos_word(p).unwrap_or(p).to_string()).collect(),
    }
}

fn reduce_four_sides(sides: [String; 4]) -> Vec<String> {
    let [t, r, b, l] = sides;
    if r == l {
        if t == b {
            if t == r { vec![t] } else { vec![t, r] }
        } else {
            vec![t, r, b]
        }
    } else {
        vec![t, r, b, l]
    }
}

fn computed_clip_path(text: &str, abs_path: bool) -> String {
    let words = split_top(text, ' ');
    let out: Vec<String> = words
        .into_iter()
        .map(|w| {
            let Some(open) = w.find('(') else { return w };
            let Some(inner) = w[open + 1..].strip_suffix(')') else { return w };
            let name = w[..open].to_ascii_lowercase();
            match name.as_str() {
                "ray" => {
                    let parts = split_top(inner, ' ');
                    if let Some(at_pos) = parts.iter().position(|p| p == "at") {
                        let mut out: Vec<String> = parts[..=at_pos].to_vec();
                        out.extend(computed_position_2d(&parts[at_pos + 1..]));
                        format!("ray({})", out.join(" "))
                    } else {
                        w
                    }
                }
                "circle" | "ellipse" => {
                    let parts = split_top(inner, ' ');
                    let at_pos = parts.iter().position(|p| p == "at").unwrap_or(parts.len());
                    let mut clamped: Vec<String> = parts[..at_pos].iter().map(|p| clamp_non_negative_token(p)).collect();
                    if at_pos < parts.len() {
                        clamped.push("at".to_string());
                        clamped.extend(computed_position_2d(&parts[at_pos + 1..]));
                    }
                    format!("{name}({})", clamped.join(" "))
                }
                "inset" => {
                    let parts = split_top(inner, ' ');
                    let rpos = parts.iter().position(|p| p == "round");
                    let main_raw: Vec<String> = parts[..rpos.unwrap_or(parts.len())].iter().map(|p| zero_to_px(p)).collect();
                    let main = expand_four_sides(&main_raw).map(reduce_four_sides).unwrap_or(main_raw);
                    if let Some(rp) = rpos {
                        let r_clamped: Vec<String> = parts[rp + 1..]
                            .iter()
                            .map(|p| if p == "/" { "/".into() } else { clamp_non_negative_token(&zero_to_px(p)) })
                            .collect();
                        match canonical_round_radii(&r_clamped, true) {
                            Some(r) => format!("inset({} round {r})", main.join(" ")),
                            None => format!("inset({})", main.join(" ")),
                        }
                    } else {
                        format!("inset({})", main.join(" "))
                    }
                }
                "xywh" => {
                    let parts = split_top(inner, ' ');
                    let rpos = parts.iter().position(|p| p == "round");
                    let args = &parts[..rpos.unwrap_or(parts.len())];
                    if args.len() != 4 {
                        return w;
                    }
                    let (Some((xp, xx)), Some((yp, yx)), Some((wp, wx)), Some((hp, hx))) = (
                        parse_lin_lp(&args[0]),
                        parse_lin_lp(&args[1]),
                        parse_lin_lp(&args[2]),
                        parse_lin_lp(&args[3]),
                    ) else {
                        return w;
                    };
                    let top = format_lin_lp(yp, yx);
                    let right = format_lin_lp_keep_pct(100.0 - (xp + wp), -(xx + wx));
                    let bottom = format_lin_lp_keep_pct(100.0 - (yp + hp), -(yx + hx));
                    let left = format_lin_lp(xp, xx);
                    let inset_sides = reduce_four_sides([top, right, bottom, left]).join(" ");
                    match rpos.and_then(|p| canonical_round_radii(&parts[p + 1..], true)) {
                        Some(r) => format!("inset({inset_sides} round {r})"),
                        None => format!("inset({inset_sides})"),
                    }
                }
                "rect" => {
                    let parts = split_top(inner, ' ');
                    let rpos = parts.iter().position(|p| p == "round");
                    let args = &parts[..rpos.unwrap_or(parts.len())];
                    if args.len() != 4 {
                        return w;
                    }
                    let top = if args[0] == "auto" {
                        "0%".into()
                    } else if let Some((p, x)) = parse_lin_lp(&args[0]) {
                        format_lin_lp(p, x)
                    } else {
                        return w;
                    };
                    let right = if args[1] == "auto" {
                        "0%".into()
                    } else if let Some((p, x)) = parse_lin_lp(&args[1]) {
                        format_lin_lp_keep_pct(100.0 - p, -x)
                    } else {
                        return w;
                    };
                    let bottom = if args[2] == "auto" {
                        "0%".into()
                    } else if let Some((p, x)) = parse_lin_lp(&args[2]) {
                        format_lin_lp_keep_pct(100.0 - p, -x)
                    } else {
                        return w;
                    };
                    let left = if args[3] == "auto" {
                        "0%".into()
                    } else if let Some((p, x)) = parse_lin_lp(&args[3]) {
                        format_lin_lp(p, x)
                    } else {
                        return w;
                    };
                    let inset_sides = reduce_four_sides([top, right, bottom, left]).join(" ");
                    match rpos.and_then(|p| canonical_round_radii(&parts[p + 1..], true)) {
                        Some(r) => format!("inset({inset_sides} round {r})"),
                        None => format!("inset({inset_sides})"),
                    }
                }
                "polygon" => {
                    w.replace("polygon(round 0px, ", "polygon(")
                        .replace("polygon(evenodd round 0px, ", "polygon(evenodd, ")
                        .replace("polygon(nonzero round 0px, ", "polygon(nonzero, ")
                }
                "path" if abs_path => {
                    let segs = split_top(inner, ',');
                    let (rule, raw_str) = match segs.as_slice() {
                        [r, s] => (Some(r.to_ascii_lowercase()), s.as_str()),
                        [s] => (None, s.as_str()),
                        _ => return w,
                    };
                    let unquoted = raw_str.trim().strip_prefix('"').and_then(|s| s.strip_suffix('"'))
                        .or_else(|| raw_str.trim().strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
                        .unwrap_or(raw_str.trim());
                    let path_data = crate::shape::normalize_svg_path_to_abs(unquoted).unwrap_or_else(|| unquoted.to_string());
                    if rule.as_deref() == Some("evenodd") {
                        format!("path(evenodd, \"{path_data}\")")
                    } else {
                        format!("path(\"{path_data}\")")
                    }
                }
                "shape" => canonical_shape_fn(inner, true),
                _ => w,
            }
        })
        .collect();
    out.join(" ")
}

fn is_center_position(words: &[String]) -> bool {
    matches!(
        words.iter().map(String::as_str).collect::<Vec<_>>().as_slice(),
        ["center"] | ["50%"] | ["50%", "50%"] | ["center", "center"] | ["50%", "center"] | ["center", "50%"]
    )
}

fn extract_gradient_interp(words: &[String]) -> (Option<String>, Vec<String>) {
    let Some(at) = words.iter().position(|w| w.eq_ignore_ascii_case("in")) else {
        return (None, words.to_vec());
    };
    let Some(space_raw) = words.get(at + 1) else {
        return (None, words.to_vec());
    };
    let space_low = space_raw.to_ascii_lowercase();
    let canon_space = if space_low == "xyz" { "xyz-d65" } else { space_low.as_str() };
    let is_polar = matches!(canon_space, "hsl" | "hwb" | "lch" | "oklch");
    let (method_str, end) = if is_polar && words.get(at + 3).is_some_and(|w| w.eq_ignore_ascii_case("hue")) {
        let hue = words[at + 2].to_ascii_lowercase();
        let s = if hue == "shorter" { canon_space.to_string() } else { format!("{canon_space} {hue} hue") };
        (s, at + 4)
    } else {
        (canon_space.to_string(), at + 2)
    };
    let mut rest = Vec::with_capacity(words.len().saturating_sub(end - at));
    rest.extend_from_slice(&words[..at]);
    if end < words.len() {
        rest.extend_from_slice(&words[end..]);
    }
    (Some(method_str), rest)
}

fn gradient_stops_have_non_legacy(stops: &[String]) -> bool {
    stops.iter().any(|s| {
        let low = s.to_ascii_lowercase();
        low.contains("color(")
            || low.contains("lab(")
            || low.contains("lch(")
            || low.contains("oklab(")
            || low.contains("oklch(")
            || low.contains("color-mix(")
    })
}

fn canonicalize_gradient_position(pw: &[String], is_computed: bool) -> Vec<String> {
    let is_vert = |w: &str| matches!(w, "top" | "bottom");
    let is_horiz = |w: &str| matches!(w, "left" | "right");
    let ws: Vec<&str> = pw.iter().map(String::as_str).collect();
    if !is_computed {
        // Specified value: horizontal component before vertical component.
        return match ws.as_slice() {
            [a, b] if is_vert(a) || is_horiz(b) => vec![(*b).to_string(), (*a).to_string()],
            [e1, o1, e2, o2] if is_vert(e1) || is_horiz(e2) => {
                vec![(*e2).to_string(), (*o2).to_string(), (*e1).to_string(), (*o1).to_string()]
            }
            _ => pw.to_vec(),
        };
    }
    let kw_pct = |w: &str| match w {
        "left" | "top" => Some("0%"),
        "center" => Some("50%"),
        "right" | "bottom" => Some("100%"),
        _ => None,
    };
    let resolve_edge = |edge: &str, off: &str| -> String {
        if !matches!(edge, "right" | "bottom") {
            return off.to_string();
        }
        if let Some(p) = off.strip_suffix('%').and_then(|s| s.parse::<f32>().ok()) {
            format!("{}%", format_number(100.0 - p))
        } else if let Some(neg) = off.strip_prefix('-') {
            format!("calc(100% + {neg})")
        } else {
            format!("calc(100% - {off})")
        }
    };
    match ws.as_slice() {
        [a] => {
            if is_vert(a) {
                vec!["50%".to_string(), kw_pct(a).unwrap_or(a).to_string()]
            } else {
                vec![kw_pct(a).unwrap_or(a).to_string(), "50%".to_string()]
            }
        }
        [a, b] => {
            let (x, y) = if is_vert(a) || is_horiz(b) { (*b, *a) } else { (*a, *b) };
            vec![kw_pct(x).unwrap_or(x).to_string(), kw_pct(y).unwrap_or(y).to_string()]
        }
        [e1, o1, e2, o2] => {
            if is_vert(e1) || is_horiz(e2) {
                vec![resolve_edge(e2, o2), resolve_edge(e1, o1)]
            } else {
                vec![resolve_edge(e1, o1), resolve_edge(e2, o2)]
            }
        }
        _ => pw.to_vec(),
    }
}

fn canonicalize_gradient_value(func: &str, is_computed: bool) -> String {
    let Some(open) = func.find('(') else { return func.to_string() };
    let Some(inner) = func[open + 1..].strip_suffix(')') else { return func.to_string() };
    let name = func[..open].to_ascii_lowercase();
    let mut segs = split_top(inner, ',');
    if segs.len() < 2 {
        return func.to_string();
    }
    let first = split_top(&segs[0], ' ');
    let (interp, spec) = extract_gradient_interp(&first);
    let default_space = if gradient_stops_have_non_legacy(&segs[1..]) { "oklab" } else { "srgb" };
    let emit_interp = |prelude: &mut Vec<String>| {
        if let Some(m) = &interp {
            if m != default_space {
                prelude.push("in".into());
                prelude.push(m.clone());
            }
        }
    };
    match name.as_str() {
        "linear-gradient" | "repeating-linear-gradient" => {
            let is_angle_word = |w: &str| {
                let low = w.to_ascii_lowercase();
                low.ends_with("deg") || low.ends_with("rad") || low.ends_with("grad") || low.ends_with("turn") || low == "0" || low.starts_with("calc(")
            };
            let is_prelude = interp.is_some()
                || spec.first().is_some_and(|w| w.eq_ignore_ascii_case("to"))
                || (spec.len() == 1 && is_angle_word(&spec[0]));
            if !is_prelude {
                return func.to_string();
            }
            let mut prelude = spec;
            if prelude.len() == 2 && prelude[0].eq_ignore_ascii_case("to") && prelude[1].eq_ignore_ascii_case("bottom") {
                prelude.clear();
            }
            emit_interp(&mut prelude);
            if prelude.is_empty() {
                segs.remove(0);
            } else {
                segs[0] = prelude.join(" ");
            }
            format!("{name}({})", segs.join(", "))
        }
        "radial-gradient" | "repeating-radial-gradient" => {
            let is_prelude = interp.is_some()
                || spec.iter().any(|w| {
                    matches!(
                        w.as_str(),
                        "circle" | "ellipse" | "closest-side" | "farthest-side" | "closest-corner" | "farthest-corner" | "at"
                    )
                })
                || (!spec.is_empty() && spec.iter().all(|w| is_len_word(w)));
            if !is_prelude {
                return func.to_string();
            }
            let at_pos = spec.iter().position(|w| w == "at");
            let (before_at, after_at) = match at_pos {
                Some(p) => (&spec[..p], Some(&spec[p + 1..])),
                None => (spec.as_slice(), None),
            };
            let mut shape: Option<&str> = None;
            let mut size: Vec<String> = Vec::new();
            for w in before_at {
                match w.as_str() {
                    "circle" => shape = Some("circle"),
                    "ellipse" => shape = Some("ellipse"),
                    _ => size.push(if is_computed { clamp_non_negative_token(w) } else { w.clone() }),
                }
            }
            if size == ["farthest-corner"] {
                size.clear();
            }
            let num_len = size.iter().filter(|w| is_len_word(w)).count();
            let omit_shape = match shape {
                Some("circle") => num_len == 1,
                Some("ellipse") => num_len == 2 || size.is_empty(),
                _ => true,
            };
            let mut prelude = Vec::new();
            if !omit_shape {
                if let Some(sh) = shape {
                    prelude.push(sh.to_string());
                }
            }
            prelude.extend(size);
            if let Some(pw) = after_at {
                if !pw.is_empty() {
                    let canon_pos = canonicalize_gradient_position(pw, is_computed);
                    if !is_center_position(&canon_pos) {
                        prelude.push("at".into());
                        prelude.extend(canon_pos);
                    }
                }
            }
            emit_interp(&mut prelude);
            if prelude.is_empty() {
                segs.remove(0);
            } else {
                segs[0] = prelude.join(" ");
            }
            format!("{name}({})", segs.join(", "))
        }
        "conic-gradient" | "repeating-conic-gradient" => {
            let is_prelude = interp.is_some() || spec.first().is_some_and(|w| w == "from" || w == "at");
            if !is_prelude {
                return func.to_string();
            }
            let mut prelude = Vec::new();
            let mut i = 0;
            if spec.get(i).is_some_and(|w| w == "from") {
                if let Some(angle) = spec.get(i + 1) {
                    if !(is_computed && (angle == "0deg" || angle == "0")) {
                        prelude.push("from".into());
                        prelude.push(angle.clone());
                    }
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if spec.get(i).is_some_and(|w| w == "at") {
                let pw = &spec[i + 1..];
                if !pw.is_empty() {
                    let canon_pos = canonicalize_gradient_position(pw, is_computed);
                    if !is_center_position(&canon_pos) {
                        prelude.push("at".into());
                        prelude.extend(canon_pos);
                    }
                }
            }
            emit_interp(&mut prelude);
            if prelude.is_empty() {
                segs.remove(0);
            } else {
                segs[0] = prelude.join(" ");
            }
            format!("{name}({})", segs.join(", "))
        }
        _ => func.to_string(),
    }
}

fn canonicalize_gradients_in_text(text: &str, is_computed: bool) -> String {
    per_layer(text, &|words| {
        words
            .iter()
            .map(|w| {
                if w.contains('(') && w.contains("gradient(") {
                    canonicalize_gradient_value(w, is_computed)
                } else {
                    w.clone()
                }
            })
            .collect()
    })
}

/// Dimensional type of a CSS Values 4 math expression (CSS Values 4 §10.4).
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct MathDim {
    len: i8,
    pct: i8,
    angle: i8,
    time: i8,
    res: i8,
    freq: i8,
    /// Expression is a sum/comparison combining `<length>` and `<percentage>`.
    len_pct: bool,
    /// Expression is a sum/comparison combining `<angle>` and `<percentage>`.
    angle_pct: bool,
    /// Contains a dynamic/untyped construct (`var()`, `env()`, `attr()`, `calc-size()`).
    unknown: bool,
}

impl MathDim {
    fn num() -> Self { Self::default() }
    fn len() -> Self { Self { len: 1, ..Default::default() } }
    fn pct() -> Self { Self { pct: 1, ..Default::default() } }
    fn angle() -> Self { Self { angle: 1, ..Default::default() } }
    fn time() -> Self { Self { time: 1, ..Default::default() } }
    fn res() -> Self { Self { res: 1, ..Default::default() } }
    fn freq() -> Self { Self { freq: 1, ..Default::default() } }
    fn unknown() -> Self { Self { unknown: true, ..Default::default() } }

    fn is_num(self) -> bool {
        !self.unknown && !self.len_pct && !self.angle_pct && self.len == 0 && self.pct == 0 && self.angle == 0 && self.time == 0 && self.res == 0 && self.freq == 0
    }
    fn is_len(self) -> bool {
        !self.unknown && !self.len_pct && !self.angle_pct && self.len == 1 && self.pct == 0 && self.angle == 0 && self.time == 0 && self.res == 0 && self.freq == 0
    }
    fn is_pct(self) -> bool {
        !self.unknown && !self.len_pct && !self.angle_pct && self.len == 0 && self.pct == 1 && self.angle == 0 && self.time == 0 && self.res == 0 && self.freq == 0
    }
    fn is_len_or_pct(self) -> bool {
        self.is_len() || self.is_pct() || self.len_pct
    }
    fn is_angle(self) -> bool {
        !self.unknown && !self.len_pct && !self.angle_pct && self.len == 0 && self.pct == 0 && self.angle == 1 && self.time == 0 && self.res == 0 && self.freq == 0
    }
    fn is_angle_or_pct(self) -> bool {
        self.is_angle() || self.is_pct() || self.angle_pct
    }
    fn is_time(self) -> bool {
        !self.unknown && !self.len_pct && !self.angle_pct && self.len == 0 && self.pct == 0 && self.angle == 0 && self.time == 1 && self.res == 0 && self.freq == 0
    }
    fn is_res(self) -> bool {
        !self.unknown && !self.len_pct && !self.angle_pct && self.len == 0 && self.pct == 0 && self.angle == 0 && self.time == 0 && self.res == 1 && self.freq == 0
    }
    fn is_freq(self) -> bool {
        !self.unknown && !self.len_pct && !self.angle_pct && self.len == 0 && self.pct == 0 && self.angle == 0 && self.time == 0 && self.res == 0 && self.freq == 1
    }

    /// Combine two operand types under addition / subtraction / `min` / `max` / `clamp` / `round` / `mod` / `rem` / `hypot` / `atan2`.
    fn add(self, other: Self) -> Option<Self> {
        if self.unknown {
            return Some(other);
        }
        if other.unknown {
            return Some(self);
        }
        if self == other {
            return Some(self);
        }
        if self.is_len_or_pct() && other.is_len_or_pct() {
            return Some(Self { len: 1, len_pct: true, ..Default::default() });
        }
        if self.is_angle_or_pct() && other.is_angle_or_pct() {
            return Some(Self { angle: 1, angle_pct: true, ..Default::default() });
        }
        None
    }

    fn mul(self, other: Self) -> Option<Self> {
        if self.unknown || other.unknown {
            return Some(Self::unknown());
        }
        if self.len_pct || self.angle_pct {
            return other.is_num().then_some(self);
        }
        if other.len_pct || other.angle_pct {
            return self.is_num().then_some(other);
        }
        Some(Self {
            len: self.len.checked_add(other.len)?,
            pct: self.pct.checked_add(other.pct)?,
            angle: self.angle.checked_add(other.angle)?,
            time: self.time.checked_add(other.time)?,
            res: self.res.checked_add(other.res)?,
            freq: self.freq.checked_add(other.freq)?,
            len_pct: false,
            angle_pct: false,
            unknown: false,
        })
    }

    fn div(self, other: Self) -> Option<Self> {
        if self.unknown || other.unknown {
            return Some(Self::unknown());
        }
        if self.len_pct || self.angle_pct {
            return other.is_num().then_some(self);
        }
        if other.len_pct || other.angle_pct || other.pct != 0 {
            return None;
        }
        Some(Self {
            len: self.len.checked_sub(other.len)?,
            pct: self.pct.checked_sub(other.pct)?,
            angle: self.angle.checked_sub(other.angle)?,
            time: self.time.checked_sub(other.time)?,
            res: self.res.checked_sub(other.res)?,
            freq: self.freq.checked_sub(other.freq)?,
            len_pct: false,
            angle_pct: false,
            unknown: false,
        })
    }
}

fn validate_math_expr(values: &[CV], depth: u8) -> Option<MathDim> {
    validate_math_expr_size(values, depth, false)
}

fn validate_math_expr_size(values: &[CV], depth: u8, size_allowed: bool) -> Option<MathDim> {
    if depth > 32 {
        return None;
    }
    // Check that binary `+` and `-` have whitespace on both sides (CSS Values 4 §10.1),
    // and disallow stray commas inside a single calc sum.
    let mut non_ws_idx: Vec<usize> = Vec::new();
    for (idx, tok) in values.iter().enumerate() {
        if !tok.is_whitespace() {
            non_ws_idx.push(idx);
        }
    }
    if non_ws_idx.is_empty() {
        return None;
    }
    // Parse sum of products: product (('+' | '-') product)*
    let parse_atom = |v: &CV| -> Option<MathDim> {
        match v {
            CV::Token(Token::Number(..)) => Some(MathDim::num()),
            CV::Token(Token::Percentage(_)) => Some(MathDim::pct()),
            CV::Token(Token::Dimension(_, u)) => {
                let u = u.to_ascii_lowercase();
                if is_length_unit(&u) {
                    Some(MathDim::len())
                } else if matches!(u.as_str(), "deg" | "grad" | "rad" | "turn") {
                    Some(MathDim::angle())
                } else if matches!(u.as_str(), "s" | "ms") {
                    Some(MathDim::time())
                } else if matches!(u.as_str(), "dppx" | "x" | "dpi" | "dpcm") {
                    Some(MathDim::res())
                } else if matches!(u.as_str(), "hz" | "khz") {
                    Some(MathDim::freq())
                } else {
                    None
                }
            }
            CV::Token(Token::Ident(id)) => {
                let low = id.to_ascii_lowercase();
                if matches!(low.as_str(), "e" | "pi" | "infinity" | "-infinity" | "nan") {
                    Some(MathDim::num())
                } else if size_allowed && low == "size" {
                    Some(MathDim::len())
                } else {
                    None
                }
            }
            CV::Block { open: '(', values } => validate_math_expr_size(values, depth + 1, size_allowed),
            CV::Function { name, values } => validate_math_fn_size(name, values, depth + 1, size_allowed),
            _ => None,
        }
    };
    let mut i = 0usize;
    let parse_prod = |i: &mut usize| -> Option<MathDim> {
        let mut acc = parse_atom(&values[*non_ws_idx.get(*i)?])?;
        *i += 1;
        while let Some(&raw_idx) = non_ws_idx.get(*i) {
            if let CV::Token(Token::Delim(op @ ('*' | '/'))) = &values[raw_idx] {
                *i += 1;
                let rhs = parse_atom(&values[*non_ws_idx.get(*i)?])?;
                *i += 1;
                acc = if *op == '*' { acc.mul(rhs)? } else { acc.div(rhs)? };
            } else {
                break;
            }
        }
        Some(acc)
    };
    let mut acc = parse_prod(&mut i)?;
    while let Some(&raw_idx) = non_ws_idx.get(i) {
        if let CV::Token(Token::Delim('+' | '-')) = &values[raw_idx] {
            let ws_before = raw_idx > 0 && values[raw_idx - 1].is_whitespace();
            let ws_after = values.get(raw_idx + 1).is_some_and(CV::is_whitespace);
            if !ws_before || !ws_after {
                return None;
            }
            i += 1;
            let rhs = parse_prod(&mut i)?;
            acc = acc.add(rhs)?;
        } else {
            return None;
        }
    }
    (i == non_ws_idx.len()).then_some(acc)
}

fn validate_math_fn(name: &str, values: &[CV], depth: u8) -> Option<MathDim> {
    validate_math_fn_size(name, values, depth, false)
}

fn validate_math_fn_size(name: &str, values: &[CV], depth: u8, size_allowed: bool) -> Option<MathDim> {
    if depth > 32 {
        return None;
    }
    let n = name.to_ascii_lowercase();
    match n.as_str() {
        "var" | "env" | "attr" | "inherit" | "calc-mix" | "if" | "random" => return Some(MathDim::unknown()),
        "anchor" | "anchor-size" => return Some(MathDim::len()),
        "sibling-index" | "sibling-count" => {
            return values.iter().all(CV::is_whitespace).then_some(MathDim::num());
        }
        _ => {}
    }
    let args: Vec<&[CV]> = values.split(|v| *v == CV::Token(Token::Comma)).collect();
    match n.as_str() {
        "calc" | "-webkit-calc" | "-moz-calc" => {
            if args.len() != 1 { return None; }
            validate_math_expr_size(args[0], depth + 1, size_allowed)
        }
        "min" | "max" | "hypot" => {
            if args.is_empty() { return None; }
            let mut acc = validate_math_expr_size(args[0], depth + 1, size_allowed)?;
            for a in &args[1..] {
                let d = validate_math_expr_size(a, depth + 1, size_allowed)?;
                acc = acc.add(d)?;
            }
            Some(acc)
        }
        "clamp" => {
            if args.len() != 3 { return None; }
            let is_none = |s: &[CV]| {
                let it: Vec<&CV> = s.iter().filter(|x| !x.is_whitespace()).collect();
                matches!(it.as_slice(), [CV::Token(Token::Ident(w))] if w.eq_ignore_ascii_case("none"))
            };
            let mut acc = validate_math_expr_size(args[1], depth + 1, size_allowed)?;
            if !is_none(args[0]) {
                acc = acc.add(validate_math_expr_size(args[0], depth + 1, size_allowed)?)?;
            }
            if !is_none(args[2]) {
                acc = acc.add(validate_math_expr_size(args[2], depth + 1, size_allowed)?)?;
            }
            Some(acc)
        }
        "round" => {
            let mut idx = 0usize;
            if let Some(first) = args.first() {
                let it: Vec<&CV> = first.iter().filter(|x| !x.is_whitespace()).collect();
                if let [CV::Token(Token::Ident(w))] = it.as_slice() {
                    let lw = w.to_ascii_lowercase();
                    if matches!(lw.as_str(), "nearest" | "up" | "down" | "to-zero") {
                        idx = 1;
                    }
                }
            }
            let rest = &args[idx..];
            match rest.len() {
                1 => {
                    let d = validate_math_expr_size(rest[0], depth + 1, size_allowed)?;
                    (d.is_num() || d.unknown).then_some(d)
                }
                2 => {
                    let a = validate_math_expr_size(rest[0], depth + 1, size_allowed)?;
                    let b = validate_math_expr_size(rest[1], depth + 1, size_allowed)?;
                    a.add(b)
                }
                _ => None,
            }
        }
        "mod" | "rem" => {
            if args.len() != 2 { return None; }
            let a = validate_math_expr_size(args[0], depth + 1, size_allowed)?;
            let b = validate_math_expr_size(args[1], depth + 1, size_allowed)?;
            a.add(b)
        }
        "abs" => {
            if args.len() != 1 { return None; }
            validate_math_expr_size(args[0], depth + 1, size_allowed)
        }
        "sign" => {
            if args.len() != 1 { return None; }
            let _ = validate_math_expr_size(args[0], depth + 1, size_allowed)?;
            Some(MathDim::num())
        }
        "sin" | "cos" | "tan" => {
            if args.len() != 1 { return None; }
            let d = validate_math_expr_size(args[0], depth + 1, size_allowed)?;
            (d.is_num() || d.is_angle() || d.unknown).then_some(MathDim::num())
        }
        "asin" | "acos" | "atan" => {
            if args.len() != 1 { return None; }
            let d = validate_math_expr_size(args[0], depth + 1, size_allowed)?;
            (d.is_num() || d.unknown).then_some(MathDim::angle())
        }
        "atan2" => {
            if args.len() != 2 { return None; }
            let a = validate_math_expr_size(args[0], depth + 1, size_allowed)?;
            let b = validate_math_expr_size(args[1], depth + 1, size_allowed)?;
            if !(a.unknown || b.unknown || a == b) {
                return None;
            }
            Some(MathDim::angle())
        }
        "pow" => {
            if args.len() != 2 { return None; }
            let a = validate_math_expr_size(args[0], depth + 1, size_allowed)?;
            let b = validate_math_expr_size(args[1], depth + 1, size_allowed)?;
            ((a.is_num() || a.unknown) && (b.is_num() || b.unknown)).then_some(MathDim::num())
        }
        "sqrt" | "exp" => {
            if args.len() != 1 { return None; }
            let d = validate_math_expr_size(args[0], depth + 1, size_allowed)?;
            (d.is_num() || d.unknown).then_some(MathDim::num())
        }
        "log" => {
            if args.is_empty() || args.len() > 2 { return None; }
            let a = validate_math_expr_size(args[0], depth + 1, size_allowed)?;
            if !(a.is_num() || a.unknown) { return None; }
            if let Some(b_arg) = args.get(1) {
                let b = validate_math_expr_size(b_arg, depth + 1, size_allowed)?;
                if !(b.is_num() || b.unknown) { return None; }
            }
            Some(MathDim::num())
        }
        _ => None,
    }
}

/// Validate `calc-size(<calc-size-basis>, <calc-sum>)` for a sizing property (CSS Values 5 §10.10).
fn valid_calc_size_for_property(prop: &str, values: &[CV]) -> bool {
    let args: Vec<&[CV]> = values.split(|v| *v == CV::Token(Token::Comma)).collect();
    if args.len() != 2 {
        return false;
    }
    let basis_items: Vec<&CV> = args[0].iter().filter(|x| !x.is_whitespace()).collect();
    let [basis_cv] = basis_items.as_slice() else { return false };
    let allow_auto = !prop.starts_with("max-");
    let allow_content = prop == "flex-basis";
    let size_allowed = match basis_cv {
        CV::Token(Token::Ident(w)) => match w.to_ascii_lowercase().as_str() {
            "any" => false,
            "auto" if allow_auto => true,
            "content" if allow_content => true,
            "min-content" | "max-content" | "fit-content" | "stretch" | "-webkit-fill-available" => true,
            _ => return false,
        },
        CV::Function { name, values: inner } if name.eq_ignore_ascii_case("calc-size") => {
            if !valid_calc_size_for_property(prop, inner) {
                return false;
            }
            true
        }
        CV::Token(Token::Number(..)) => return false,
        _ => {
            let Some(d) = validate_math_expr(args[0], 1) else { return false };
            if !(d.is_len_or_pct() || d.unknown) {
                return false;
            }
            true
        }
    };
    let Some(expr_dim) = validate_math_expr_size(args[1], 1, size_allowed) else {
        return false;
    };
    expr_dim.is_len_or_pct() || expr_dim.unknown
}

/// Check that a CSS math function's syntax, arity, and dimension units are
/// compatible with the expected primitive type (`number`, `percentage`,
/// `length`, `length-percentage`, `angle`, `time`, `frequency`, `resolution`).
fn math_matches_type(v: &CV, expected: &str) -> bool {
    let CV::Function { name, values } = v else { return false };
    fn has_pct_in_sign(v: &CV, in_sign: bool) -> bool {
        match v {
            CV::Token(Token::Percentage(_)) => in_sign,
            CV::Function { name, values } => {
                let s = in_sign || name.eq_ignore_ascii_case("sign");
                values.iter().any(|c| has_pct_in_sign(c, s))
            }
            CV::Block { values, .. } => values.iter().any(|c| has_pct_in_sign(c, in_sign)),
            _ => false,
        }
    }
    if !matches!(expected, "percentage" | "length-percentage" | "angle-percentage") && has_pct_in_sign(v, false) {
        return false;
    }
    let Some(d) = validate_math_fn(name, values, 0) else { return false };
    if d.unknown {
        return true;
    }
    match expected {
        "number" => d.is_num(),
        "percentage" => d.is_pct(),
        "length" => d.is_len(),
        "length-percentage" => d.is_len_or_pct(),
        "angle" => d.is_angle(),
        "angle-percentage" => d.is_angle_or_pct(),
        "time" => d.is_time(),
        "frequency" => d.is_freq(),
        "resolution" => d.is_res(),
        _ => true,
    }
}

fn negate_angle_token(a: &str) -> String {
    if let Some(rest) = a.strip_prefix('-') {
        rest.to_string()
    } else if a.starts_with("0") && matches!(a, "0deg" | "0rad" | "0grad" | "0turn") {
        a.to_string()
    } else {
        format!("-{a}")
    }
}

/// Canonical serialization for the `rotate` property (CSS Transforms 2 §5.1).
fn canonical_rotate(mut parts: Vec<String>) -> Vec<String> {
    let is_angle = |p: &str| ["deg", "grad", "rad", "turn"].iter().any(|u| p.ends_with(u)) || p.starts_with("calc(");
    if parts.len() > 1 && parts.first().is_some_and(|p| is_angle(p)) {
        let angle = parts.remove(0);
        parts.push(angle);
    }
    match parts.as_slice() {
        [axis, angle] if axis == "z" => vec![angle.clone()],
        [xs, ys, zs, angle] => {
            if let (Ok(x), Ok(y), Ok(z)) = (xs.parse::<f32>(), ys.parse::<f32>(), zs.parse::<f32>()) {
                if y == 0.0 && z == 0.0 && x != 0.0 {
                    return vec!["x".into(), if x < 0.0 { negate_angle_token(angle) } else { angle.clone() }];
                }
                if x == 0.0 && z == 0.0 && y != 0.0 {
                    return vec!["y".into(), if y < 0.0 { negate_angle_token(angle) } else { angle.clone() }];
                }
                if x == 0.0 && y == 0.0 && z != 0.0 {
                    return vec![if z < 0.0 { negate_angle_token(angle) } else { angle.clone() }];
                }
            }
            parts
        }
        _ => parts,
    }
}

/// Canonical serialization for `scale`: drop trailing `1` for z and duplicate y.
fn canonical_scale(mut parts: Vec<String>) -> Vec<String> {
    if parts.len() == 3 && parts[2] == "1" {
        parts.pop();
    }
    if parts.len() == 2 && parts[0] == parts[1] {
        parts.pop();
    }
    parts
}

/// Canonical serialization for `translate`: canonicalize `calc(px ± %)` to
/// `calc(% ± px)`, drop trailing `0px` for z and for y when z is omitted.
fn canonical_translate(parts: Vec<String>) -> Vec<String> {
    let mut parts: Vec<String> = parts
        .into_iter()
        .map(|p| {
            if p.starts_with("calc(") {
                if let Some((pct, px)) = parse_lin_lp(&p) {
                    if pct != 0.0 && px != 0.0 {
                        return format_lin_lp(pct, px);
                    }
                }
            }
            p
        })
        .collect();
    if parts.len() == 3 && (parts[2] == "0px" || parts[2] == "0") {
        parts.pop();
    }
    if parts.len() == 2 && (parts[1] == "0px" || parts[1] == "0") {
        parts.pop();
    }
    parts
}

/// Canonical serialization for `transform-origin`: always at least 2 values
/// (`left` -> `left center`, `top` -> `center top`), horizontal keyword first.
fn canonical_transform_origin(parts: Vec<String>) -> Vec<String> {
    if parts.len() == 3 {
        let mut xy = canonical_position(&parts[..2]);
        xy.push(parts[2].clone());
        return xy;
    }
    if parts.len() == 1 || parts.len() == 2 {
        return canonical_position(&parts);
    }
    parts
}

/// Convert bare `0` angle arguments inside `rotate*()` / `skew*()` to `0deg`.
fn canonical_transform_angles(text: &str) -> String {
    split_top(text, ' ')
        .into_iter()
        .map(|w| {
            let Some(open) = w.find('(') else { return w };
            let Some(inner) = w[open + 1..].strip_suffix(')') else { return w };
            let fname = &w[..open];
            let lo = fname.to_ascii_lowercase();
            if matches!(lo.as_str(), "rotate" | "rotatex" | "rotatey" | "rotatez" | "skew" | "skewx" | "skewy") {
                let args: Vec<String> = split_top(inner, ',')
                    .into_iter()
                    .map(|a| if a == "0" || a == "+0" || a == "-0" { "0deg".into() } else { a })
                    .collect();
                format!("{fname}({})", args.join(", "))
            } else {
                w
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}
