//! Constraint validation for form controls (HTML Standard 4.10.20.3): which
//! controls are candidates for validation and which constraints their values
//! break. Selector matching uses it for `:valid`, `:invalid`, `:in-range` and
//! `:out-of-range`; the browser uses it for `ValidityState` and for blocking
//! the submission of invalid forms.
//!
//! The DOM keeps a control's current value in its `value` attribute (text
//! content for `<textarea>`, `selected` for options), so that is what is
//! validated. `pattern` needs a JavaScript regular expression engine, which
//! this crate does not have: the embedder installs one with
//! [`set_pattern_matcher`]; without it patterns always match.

use slop_html::{Document, Namespace, NodeId};
use std::sync::OnceLock;

/// The constraints a control's value breaks (`ValidityState`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Validity {
    pub value_missing: bool,
    pub type_mismatch: bool,
    pub pattern_mismatch: bool,
    pub too_long: bool,
    pub too_short: bool,
    pub range_underflow: bool,
    pub range_overflow: bool,
    pub step_mismatch: bool,
    pub bad_input: bool,
    pub custom_error: bool,
}

impl Validity {
    pub fn valid(&self) -> bool {
        *self == Validity::default()
    }

    /// The `ValidityState` flags that are set, by their IDL names.
    pub fn flags(&self) -> Vec<&'static str> {
        let all = [
            (self.value_missing, "valueMissing"),
            (self.type_mismatch, "typeMismatch"),
            (self.pattern_mismatch, "patternMismatch"),
            (self.too_long, "tooLong"),
            (self.too_short, "tooShort"),
            (self.range_underflow, "rangeUnderflow"),
            (self.range_overflow, "rangeOverflow"),
            (self.step_mismatch, "stepMismatch"),
            (self.bad_input, "badInput"),
            (self.custom_error, "customError"),
        ];
        all.iter().filter(|(on, _)| *on).map(|(_, name)| *name).collect()
    }
}

/// Matches a value against a `pattern` attribute: `Some(matched)`, or `None`
/// when the pattern does not compile (and so is ignored).
pub type PatternMatcher = fn(pattern: &str, value: &str) -> Option<bool>;

static PATTERN_MATCHER: OnceLock<PatternMatcher> = OnceLock::new();

/// Install the regular expression engine `pattern` attributes use (once per process).
pub fn set_pattern_matcher(matcher: PatternMatcher) {
    let _ = PATTERN_MATCHER.set(matcher);
}

fn html_name(doc: &Document, node: NodeId) -> Option<&str> {
    doc.element(node).filter(|e| e.namespace == Namespace::Html).map(|e| e.name.as_str())
}

/// An `<input>`'s type keyword, lower case, `text` when missing or unknown.
pub fn input_type(doc: &Document, node: NodeId) -> String {
    let t = doc.attribute_ns(node, None, "type").map(|a| a.value.as_str()).unwrap_or("").trim().to_ascii_lowercase();
    const KNOWN: &[&str] = &[
        "hidden", "text", "search", "tel", "url", "email", "password", "date", "month", "week", "time", "datetime-local", "number", "range",
        "color", "checkbox", "radio", "file", "submit", "image", "reset", "button",
    ];
    if KNOWN.contains(&t.as_str()) { t } else { "text".into() }
}

/// Is the control disabled, itself or through a disabled `<fieldset>` (except
/// inside that fieldset's first `<legend>`)? (HTML 4.10.18.5)
pub fn is_disabled(doc: &Document, node: NodeId) -> bool {
    let name = html_name(doc, node);
    if doc.attribute(node, "disabled").is_some()
        && matches!(name, Some("input" | "button" | "select" | "textarea" | "fieldset" | "optgroup" | "option"))
    {
        return true;
    }
    if name == Some("option") {
        let mut p = doc.parent(node);
        if let Some(og) = p.filter(|&p| html_name(doc, p) == Some("optgroup")) {
            if doc.attribute(og, "disabled").is_some() {
                return true;
            }
            p = doc.parent(og);
        }
        if let Some(sel) = p.filter(|&p| html_name(doc, p) == Some("select")) {
            return is_disabled(doc, sel);
        }
        return false;
    }
    if name == Some("optgroup") {
        if let Some(sel) = doc.parent(node).filter(|&p| html_name(doc, p) == Some("select")) {
            return is_disabled(doc, sel);
        }
        return false;
    }
    let mut child = node;
    let mut cur = doc.parent(node);
    while let Some(p) = cur {
        if html_name(doc, p) == Some("fieldset") && doc.attribute(p, "disabled").is_some() {
            let first_legend = doc.children(p).iter().copied().find(|&c| html_name(doc, c) == Some("legend"));
            if first_legend != Some(child) {
                return true;
            }
        }
        child = p;
        cur = doc.parent(p);
    }
    false
}

/// Is the element a submittable control that takes part in constraint
/// validation (`willValidate`)? Hidden, reset and button inputs, buttons that
/// do not submit, disabled and read-only controls and those in a `<datalist>`
/// are barred.
pub fn will_validate(doc: &Document, node: NodeId) -> bool {
    let Some(name) = html_name(doc, node) else { return false };
    let candidate = match name {
        "input" => !matches!(input_type(doc, node).as_str(), "hidden" | "reset" | "button") && doc.attribute(node, "readonly").is_none(),
        "button" => !matches!(doc.attribute(node, "type").map(|t| t.trim().to_ascii_lowercase()).as_deref(), Some("reset" | "button")),
        "select" => true,
        "textarea" => doc.attribute(node, "readonly").is_none(),
        _ => false,
    };
    candidate && !is_disabled(doc, node) && !std::iter::successors(doc.parent(node), |&n| doc.parent(n)).any(|a| html_name(doc, a) == Some("datalist"))
}

fn trim_ascii_ws(s: &str) -> &str {
    s.trim_matches(|c: char| matches!(c, ' ' | '\t' | '\n' | '\x0C' | '\r'))
}

fn tree_root(doc: &Document, node: NodeId) -> NodeId {
    std::iter::successors(Some(node), |&n| doc.parent(n)).last().unwrap_or(node)
}

/// `<option>`s of a `<select>`, in tree order (including those in `<optgroup>`s).
pub fn select_options(doc: &Document, select: NodeId) -> Vec<NodeId> {
    let mut out = Vec::new();
    for &c in doc.children(select) {
        match html_name(doc, c) {
            Some("option") => out.push(c),
            Some("optgroup") => out.extend(doc.children(c).iter().copied().filter(|&o| html_name(doc, o) == Some("option"))),
            _ => {}
        }
    }
    out
}

/// The options a `<select>` has selected: the `selected` ones (only the last
/// for a single select), else for a single select drawn as a drop-down box
/// the first option that is not disabled (HTML 4.10.7 selectedness setting).
pub fn selected_options(doc: &Document, select: NodeId) -> Vec<NodeId> {
    let all = select_options(doc, select);
    let mut chosen: Vec<NodeId> = all.iter().copied().filter(|&o| doc.attribute_ns(o, None, "selected").is_some()).collect();
    if doc.attribute_ns(select, None, "multiple").is_some() {
        return chosen;
    }
    if chosen.len() > 1 {
        chosen = vec![*chosen.last().unwrap()];
    }
    if chosen.is_empty() && display_size(doc, select) == 1 {
        chosen.extend(all.iter().copied().find(|&o| !is_disabled(doc, o)));
    }
    chosen
}

/// A `<select>`'s display size: `size`, else 4 with `multiple`, else 1.
pub fn display_size(doc: &Document, select: NodeId) -> usize {
    match doc.attribute_ns(select, None, "size").and_then(|a| a.value.trim().parse::<usize>().ok()).filter(|&s| s > 0) {
        Some(s) => s,
        None if doc.attribute_ns(select, None, "multiple").is_some() => 4,
        None => 1,
    }
}

/// An `<option>`'s value: its `value` attribute, else its text with white space collapsed.
pub fn option_value(doc: &Document, option: NodeId) -> String {
    doc.attribute(option, "value").map(str::to_string).unwrap_or_else(|| doc.text_content(option).split_whitespace().collect::<Vec<_>>().join(" "))
}

/// The constraints `node` breaks right now (`ValidityState`).
/// Note: per HTML §4.10.21, `ValidityState` flags are evaluated regardless of
/// `willValidate` (only `valueMissing` on value-mode inputs and `<textarea>`
/// requires the control to be mutable).
pub fn validity(doc: &Document, node: NodeId) -> Validity {
    let mut v = Validity::default();
    let Some(name) = html_name(doc, node) else {
        return v;
    };
    if !matches!(name, "input" | "button" | "select" | "textarea" | "fieldset" | "output" | "object") {
        return v;
    }
    v.custom_error = doc.has_custom_validity(node);
    let required = doc.attribute(node, "required").is_some();
    match name {
        "textarea" => {
            let mutable = !is_disabled(doc, node) && doc.attribute(node, "readonly").is_none();
            let empty = match doc.input_values.get(&node) {
                Some(val) => val.is_empty(),
                None => doc.text_content(node).is_empty(),
            };
            v.value_missing = mutable && required && empty;
        }
        "select" => {
            let selected = selected_options(doc, node);
            v.value_missing = required
                && (selected.is_empty()
                    || (doc.attribute(node, "multiple").is_none() && display_size(doc, node) == 1 && Some(selected[0]) == placeholder_option(doc, node)));
        }
        "input" => {
            let t = input_type(doc, node);
            let raw = doc.input_value(node).unwrap_or("");
            match t.as_str() {
                "checkbox" => v.value_missing = required && !doc.is_checked(node),
                "radio" => v.value_missing = radio_group_missing(doc, node),
                "file" => v.value_missing = required,
                "hidden" | "reset" | "button" | "range" | "color" | "submit" | "image" => {}
                _ => {
                    let mutable = !is_disabled(doc, node) && doc.attribute(node, "readonly").is_none();
                    let value = match t.as_str() {
                        "email" | "url" => {
                            let stripped: String = raw.chars().filter(|&c| c != '\r' && c != '\n').collect();
                            trim_ascii_ws(&stripped).to_string()
                        }
                        _ => raw.to_string(),
                    };
                    if value.is_empty() {
                        v.value_missing = mutable && required;
                    } else {
                        check_value(doc, node, &t, &value, required, mutable, &mut v);
                    }
                }
            }
        }
        _ => {}
    }
    v
}

/// A required single `<select>`'s placeholder label option: a first option
/// with an empty value that is the select's own child.
fn placeholder_option(doc: &Document, select: NodeId) -> Option<NodeId> {
    let first = select_options(doc, select).into_iter().next()?;
    (doc.parent(first) == Some(select) && option_value(doc, first).is_empty()).then_some(first)
}

/// A radio button's group (same non-empty `name`, same form owner, same tree)
/// needs a checked button when any of them is required (HTML §4.10.5.1.16).
fn radio_group_missing(doc: &Document, node: NodeId) -> bool {
    let name = doc.attribute(node, "name").unwrap_or("");
    if name.is_empty() {
        return false;
    }
    let form = form_owner(doc, node);
    let root = tree_root(doc, node);
    let group: Vec<NodeId> = doc
        .descendants(root)
        .filter(|&n| html_name(doc, n) == Some("input") && input_type(doc, n) == "radio" && doc.attribute(n, "name") == Some(name) && form_owner(doc, n) == form)
        .collect();
    group.iter().any(|&n| doc.attribute(n, "required").is_some()) && !group.iter().any(|&n| doc.is_checked(n))
}

/// The `<form>` a control belongs to: the one its `form` attribute names, else its nearest form ancestor.
pub fn form_owner(doc: &Document, node: NodeId) -> Option<NodeId> {
    if let Some(id) = doc.attribute(node, "form") {
        if id.is_empty() {
            return None;
        }
        let root = tree_root(doc, node);
        return doc.descendants(root).find(|&n| doc.attribute(n, "id") == Some(id)).filter(|&f| html_name(doc, f) == Some("form"));
    }
    std::iter::successors(doc.parent(node), |&n| doc.parent(n)).find(|&n| html_name(doc, n) == Some("form"))
}

fn check_value(doc: &Document, node: NodeId, t: &str, value: &str, required: bool, mutable: bool, v: &mut Validity) {
    match t {
        "email" => {
            v.type_mismatch = if doc.attribute(node, "multiple").is_some() {
                !value.split(',').map(trim_ascii_ws).all(valid_email)
            } else {
                !valid_email(value)
            };
        }
        "url" => v.type_mismatch = !valid_absolute_url(value),
        _ => {}
    }
    if matches!(t, "text" | "search" | "url" | "tel" | "email" | "password") {
        if let (Some(pattern), Some(matcher)) = (doc.attribute(node, "pattern"), PATTERN_MATCHER.get()) {
            let values: Vec<&str> = if t == "email" && doc.attribute(node, "multiple").is_some() {
                value.split(',').map(trim_ascii_ws).collect()
            } else {
                vec![value]
            };
            v.pattern_mismatch = values.iter().any(|value| matcher(pattern, value) == Some(false));
        }
    }
    if let Some(kind) = NumericKind::of(t) {
        let Some(n) = kind.parse(value) else {
            if kind == NumericKind::Number {
                v.bad_input = true;
            } else {
                v.value_missing = mutable && required;
            }
            return;
        };
        let attr_str = |name: &str| {
            doc.attribute(node, name).map(|a| match kind {
                NumericKind::Number | NumericKind::Range => trim_ascii_ws(a),
                _ => a,
            })
        };
        let attr = |name: &str| attr_str(name).and_then(|a| kind.parse(a));
        let (min, max) = (attr("min"), attr("max"));
        // A time range may wrap around midnight (min > max): then only values in the gap are out.
        if kind == NumericKind::Time && matches!((min, max), (Some(lo), Some(hi)) if lo > hi) {
            let (lo, hi) = (min.unwrap(), max.unwrap());
            if n < lo && n > hi {
                v.range_underflow = true;
                v.range_overflow = true;
            }
        } else {
            v.range_underflow = min.is_some_and(|m| n < m);
            v.range_overflow = max.is_some_and(|m| n > m);
        }
        if let Some(step) = allowed_step(doc, node, kind) {
            // HTML §4.10.5.3.8: step base priority is `min`, else `value`
            // content attribute (defaultValue), else the type's default base.
            match step {
                AllowedStep::Exact(step_dec) => {
                    if let Some(val_dec) = kind.parse_decimal(value) {
                        let base_dec = attr_str("min")
                            .and_then(|a| kind.parse_decimal(a))
                            .or_else(|| attr_str("value").and_then(|a| kind.parse_decimal(a)))
                            .unwrap_or_else(|| kind.default_base_decimal());
                        v.step_mismatch = is_step_mismatch(val_dec, base_dec, step_dec);
                    } else {
                        let base = min.or_else(|| attr("value")).unwrap_or(kind.default_base());
                        let steps = (n - base) / step_dec.to_f64();
                        v.step_mismatch = (steps - steps.round()).abs() > 1e-7 * steps.abs().max(1.0);
                    }
                }
                AllowedStep::Float(step_f) => {
                    let base = min.or_else(|| attr("value")).unwrap_or(kind.default_base());
                    let steps = (n - base) / step_f;
                    v.step_mismatch = (steps - steps.round()).abs() > 1e-7 * steps.abs().max(1.0);
                }
            }
        }
    }
}

enum AllowedStep {
    Exact(Decimal),
    Float(f64),
}

/// The step a value must be a multiple of, from the `step` attribute ("any"
/// means none), else the type's default; in the units [`NumericKind::parse`] uses.
fn allowed_step(doc: &Document, node: NodeId, kind: NumericKind) -> Option<AllowedStep> {
    let (default, scale) = kind.step_default_and_scale();
    let default_step = || AllowedStep::Exact(Decimal::from_i64(default * scale));
    match doc.attribute(node, "step") {
        Some(s) if s.eq_ignore_ascii_case("any") => None,
        Some(s) => {
            let trimmed = trim_ascii_ws(s);
            match parse_float(trimmed) {
                Some(x) if x > 0.0 && x.is_finite() => {
                    if let Some(d) = Decimal::parse(trimmed).and_then(|d| d.mul_i64(scale)) {
                        Some(AllowedStep::Exact(d))
                    } else {
                        Some(AllowedStep::Float(x * scale as f64))
                    }
                }
                _ => Some(default_step()),
            }
        }
        None => Some(default_step()),
    }
}

/// Exact base-10 floating-point value `mantissa * 10^exp10` for `stepMismatch`
/// checks without IEEE-754 binary rounding drift.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Decimal {
    mantissa: i128,
    exp10: i32,
}

impl Decimal {
    const ZERO: Decimal = Decimal { mantissa: 0, exp10: 0 };

    fn from_i64(n: i64) -> Decimal {
        Decimal { mantissa: n as i128, exp10: 0 }.normalize()
    }

    fn normalize(mut self) -> Decimal {
        if self.mantissa == 0 {
            return Decimal::ZERO;
        }
        while self.mantissa % 10 == 0 {
            self.mantissa /= 10;
            self.exp10 = self.exp10.saturating_add(1);
        }
        self
    }

    fn mul_i64(self, factor: i64) -> Option<Decimal> {
        if self.mantissa == 0 || factor == 0 {
            return Some(Decimal::ZERO);
        }
        self.mantissa.checked_mul(factor as i128).map(|m| Decimal { mantissa: m, exp10: self.exp10 }.normalize())
    }

    fn parse(s: &str) -> Option<Decimal> {
        parse_float(s)?;
        let (neg, rest) = match s.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, s),
        };
        let (coeff, exp_val) = match rest.find(['e', 'E']) {
            Some(pos) => (&rest[..pos], rest[pos + 1..].parse::<i32>().ok()?),
            None => (rest, 0),
        };
        let (int_part, frac_part) = coeff.split_once('.').unwrap_or((coeff, ""));
        let int_trim = int_part.trim_start_matches('0');
        let frac_trim = frac_part.trim_end_matches('0');
        if int_trim.is_empty() && frac_trim.is_empty() {
            return Some(Decimal::ZERO);
        }
        let mut mantissa: i128 = 0;
        let mut seen_nonzero = false;
        let mut digits_after_dot: i32 = 0;
        for b in int_trim.bytes() {
            mantissa = mantissa.checked_mul(10)?.checked_add((b - b'0') as i128)?;
            seen_nonzero = true;
        }
        for b in frac_trim.bytes() {
            digits_after_dot += 1;
            if !seen_nonzero && b == b'0' {
                continue;
            }
            mantissa = mantissa.checked_mul(10)?.checked_add((b - b'0') as i128)?;
            seen_nonzero = true;
        }
        if neg {
            mantissa = -mantissa;
        }
        let exp10 = exp_val.checked_sub(digits_after_dot)?;
        Some(Decimal { mantissa, exp10 }.normalize())
    }

    fn to_f64(self) -> f64 {
        (self.mantissa as f64) * 10f64.powi(self.exp10)
    }
}

fn is_step_mismatch(val: Decimal, base: Decimal, step: Decimal) -> bool {
    let val = val.normalize();
    let base = base.normalize();
    let step = step.normalize();
    if step.mantissa <= 0 || val == base {
        return false;
    }
    let mut e = step.exp10;
    if val.mantissa != 0 {
        e = e.min(val.exp10);
    }
    if base.mantissa != 0 {
        e = e.min(base.exp10);
    }
    let scale_pow = |d: Decimal| -> Option<i128> {
        if d.mantissa == 0 {
            Some(0)
        } else {
            let shift = u32::try_from(d.exp10.checked_sub(e)?).ok()?;
            10i128.checked_pow(shift).and_then(|p| d.mantissa.checked_mul(p))
        }
    };
    if let (Some(v), Some(b), Some(s)) = (scale_pow(val), scale_pow(base), scale_pow(step)) {
        if let Some(diff) = v.checked_sub(b) {
            return diff % s != 0;
        }
    }
    if step.mantissa == 1 && (val.mantissa == 0 || val.exp10 >= step.exp10) && (base.mantissa == 0 || base.exp10 >= step.exp10) {
        return false;
    }
    let steps = (val.to_f64() - base.to_f64()) / step.to_f64();
    (steps - steps.round()).abs() > 1e-7 * steps.abs().max(1.0)
}

/// The input types whose values are numbers, dates or times.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NumericKind {
    Number,
    Range,
    Date,
    Month,
    Week,
    Time,
    DateTimeLocal,
}

impl NumericKind {
    pub fn of(t: &str) -> Option<NumericKind> {
        Some(match t {
            "number" => NumericKind::Number,
            "range" => NumericKind::Range,
            "date" => NumericKind::Date,
            "month" => NumericKind::Month,
            "week" => NumericKind::Week,
            "time" => NumericKind::Time,
            "datetime-local" => NumericKind::DateTimeLocal,
            _ => return None,
        })
    }

    /// The value as a number: the number itself, milliseconds since the
    /// epoch for dates and times, months since 1970 for `month`.
    pub fn parse(self, s: &str) -> Option<f64> {
        match self {
            NumericKind::Number | NumericKind::Range => parse_float(s),
            NumericKind::Date => parse_date(s).map(|(y, m, d)| days_from_civil(y, m, d) as f64 * 86_400_000.0),
            NumericKind::Month => parse_month(s).map(|(y, m)| ((y - 1970) * 12 + (m as i64 - 1)) as f64),
            NumericKind::Week => parse_week_ms(s).map(|ms| ms as f64),
            NumericKind::Time => parse_time_ms(s).map(|ms| ms as f64),
            NumericKind::DateTimeLocal => {
                let (date, time) = s.split_once(['T', ' '])?;
                let (y, m, d) = parse_date(date)?;
                Some(days_from_civil(y, m, d) as f64 * 86_400_000.0 + parse_time_ms(time)? as f64)
            }
        }
    }

    fn parse_decimal(self, s: &str) -> Option<Decimal> {
        match self {
            NumericKind::Number | NumericKind::Range => Decimal::parse(s),
            NumericKind::Date => parse_date(s).and_then(|(y, m, d)| days_from_civil(y, m, d).checked_mul(86_400_000)).map(Decimal::from_i64),
            NumericKind::Month => parse_month(s).map(|(y, m)| Decimal::from_i64((y - 1970) * 12 + (m as i64 - 1))),
            NumericKind::Week => parse_week_ms(s).map(Decimal::from_i64),
            NumericKind::Time => parse_time_ms(s).map(Decimal::from_i64),
            NumericKind::DateTimeLocal => {
                let (date, time) = s.split_once(['T', ' '])?;
                let (y, m, d) = parse_date(date)?;
                let days_ms = days_from_civil(y, m, d).checked_mul(86_400_000)?;
                let ms = days_ms.checked_add(parse_time_ms(time)?)?;
                Some(Decimal::from_i64(ms))
            }
        }
    }

    /// The step base when there is no `min` or `value` content attribute.
    fn default_base(self) -> f64 {
        match self {
            // Weeks count from 1970-W01, which starts on Monday 1969-12-29.
            NumericKind::Week => -259_200_000.0,
            _ => 0.0,
        }
    }

    fn default_base_decimal(self) -> Decimal {
        match self {
            NumericKind::Week => Decimal::from_i64(-259_200_000),
            _ => Decimal::ZERO,
        }
    }

    /// (default step, step scale factor) per HTML 4.10.5.1.
    fn step_default_and_scale(self) -> (i64, i64) {
        match self {
            NumericKind::Number | NumericKind::Range | NumericKind::Month => (1, 1),
            NumericKind::Date => (1, 86_400_000),
            NumericKind::Week => (1, 604_800_000),
            NumericKind::Time | NumericKind::DateTimeLocal => (60, 1000),
        }
    }
}

/// HTML's "valid floating-point number" (2.3.4.3): no leading `+`, no
/// trailing `.`, no `Infinity` or `NaN`.
fn parse_float(s: &str) -> Option<f64> {
    let b = s.as_bytes();
    let mut i = 0;
    if b.first() == Some(&b'-') {
        i += 1;
    }
    let int_start = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    let mut digits = i > int_start;
    if i < b.len() && b[i] == b'.' {
        i += 1;
        let frac = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == frac {
            return None;
        }
        digits = true;
    }
    if !digits {
        return None;
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        i += 1;
        if i < b.len() && (b[i] == b'-' || b[i] == b'+') {
            i += 1;
        }
        let exp = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == exp {
            return None;
        }
    }
    if i != b.len() {
        return None;
    }
    s.parse::<f64>().ok().filter(|x| x.is_finite())
}

fn digits(s: &str, min: usize, max: usize) -> Option<i64> {
    (s.len() >= min && s.len() <= max && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse().ok()).flatten()
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        2 if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

fn parse_month(s: &str) -> Option<(i64, u32)> {
    let (y, m) = s.rsplit_once('-')?;
    let y = digits(y, 4, 9).filter(|&y| y > 0)?;
    let m = digits(m, 2, 2).filter(|m| (1..=12).contains(m))? as u32;
    Some((y, m))
}

fn parse_date(s: &str) -> Option<(i64, u32, u32)> {
    let (ym, d) = s.rsplit_once('-')?;
    let (y, m) = parse_month(ym)?;
    let d = digits(d, 2, 2)? as u32;
    (1..=days_in_month(y, m)).contains(&d).then_some((y, m, d))
}

/// Exact integer milliseconds since midnight for `HH:MM[:SS[.sss]]`.
fn parse_time_ms(s: &str) -> Option<i64> {
    let mut parts = s.split(':');
    let h = digits(parts.next()?, 2, 2).filter(|&h| h < 24)?;
    let m = digits(parts.next()?, 2, 2).filter(|&m| m < 60)?;
    let mut ms = (h * 3600 + m * 60) * 1000;
    if let Some(sec) = parts.next() {
        let (whole, frac) = sec.split_once('.').unwrap_or((sec, ""));
        let whole = digits(whole, 2, 2).filter(|&x| x < 60)?;
        let frac_ms = if sec.contains('.') {
            let f = digits(frac, 1, 3)?;
            match frac.len() {
                1 => f * 100,
                2 => f * 10,
                3 => f,
                _ => return None,
            }
        } else {
            0
        };
        ms += whole * 1000 + frac_ms;
    }
    parts.next().is_none().then_some(ms)
}

/// Exact integer milliseconds since the epoch of the Monday starting `YYYY-Www`.
fn parse_week_ms(s: &str) -> Option<i64> {
    let (y, w) = s.split_once("-W")?;
    let y = digits(y, 4, 9).filter(|&y| y > 0)?;
    let w = digits(w, 2, 2)?;
    // ISO weeks: week 1 holds January 4th.
    let jan4 = days_from_civil(y, 1, 4);
    let weekday = (jan4 + 3).rem_euclid(7); // 0 = Monday
    let week1 = jan4 - weekday;
    let dec28 = days_from_civil(y, 12, 28);
    let weeks = (dec28 - (dec28 + 3).rem_euclid(7) - week1) / 7 + 1;
    (1..=weeks).contains(&w).then(|| (week1 + (w - 1) * 7).checked_mul(86_400_000)).flatten()
}

/// Days since 1970-01-01 (proleptic Gregorian).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// HTML's "valid email address" (4.10.5.1.5), the spec's own pattern written out.
pub fn valid_email(s: &str) -> bool {
    let Some((local, domain)) = s.split_once('@') else { return false };
    let local_ok = !local.is_empty() && local.bytes().all(|b| b.is_ascii_alphanumeric() || b".!#$%&'*+/=?^_`{|}~-".contains(&b));
    let label_ok = |l: &str| {
        !l.is_empty() && l.len() <= 63 && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') && !l.starts_with('-') && !l.ends_with('-')
    };
    local_ok && domain.split('.').all(label_ok)
}

/// A rough "valid absolute URL": a scheme, a colon and no white space.
pub fn valid_absolute_url(s: &str) -> bool {
    let Some((scheme, rest)) = s.split_once(':') else { return false };
    let mut chars = scheme.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        && !rest.chars().any(char::is_whitespace)
        && (!matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https" | "ftp" | "ws" | "wss") || rest.trim_start_matches('/').split(['/', '?', '#']).next().is_some_and(|h| !h.is_empty()))
}

/// Does `:invalid` match? Candidates that break a constraint, and forms and
/// fieldsets with such a control inside (or, for forms, associated by `form=`).
pub fn is_invalid(doc: &Document, node: NodeId) -> bool {
    match html_name(doc, node) {
        Some("form") => form_controls(doc, node).into_iter().any(|c| will_validate(doc, c) && !validity(doc, c).valid()),
        Some("fieldset") => doc
            .descendants(node)
            .skip(1)
            .any(|c| matches!(html_name(doc, c), Some("input" | "select" | "textarea" | "button")) && will_validate(doc, c) && !validity(doc, c).valid()),
        _ => will_validate(doc, node) && !validity(doc, node).valid(),
    }
}

/// Does `:valid` match? Candidates that meet their constraints, and forms
/// and fieldsets whose controls all do.
pub fn is_valid(doc: &Document, node: NodeId) -> bool {
    match html_name(doc, node) {
        Some("form" | "fieldset") => !is_invalid(doc, node),
        _ => will_validate(doc, node) && validity(doc, node).valid(),
    }
}

/// `:in-range` (`Some(true)`) / `:out-of-range` (`Some(false)`): inputs whose
/// type has a range and that set `min` or `max`. `None` for everything else.
pub fn in_range(doc: &Document, node: NodeId) -> Option<bool> {
    if html_name(doc, node) != Some("input") {
        return None;
    }
    let kind = NumericKind::of(&input_type(doc, node))?;
    if kind != NumericKind::Range && doc.attribute(node, "min").is_none() && doc.attribute(node, "max").is_none() {
        return None;
    }
    if !will_validate(doc, node) {
        return None;
    }
    let v = validity(doc, node);
    Some(!(v.range_underflow || v.range_overflow))
}

/// The listed, submittable controls of `form` in tree order (including those
/// outside it that point at it with `form=`).
pub fn form_controls(doc: &Document, form: NodeId) -> Vec<NodeId> {
    let control = |n: NodeId| matches!(html_name(doc, n), Some("input" | "select" | "textarea" | "button"));
    let root = std::iter::successors(Some(form), |&n| doc.parent(n)).last().unwrap_or(form);
    let id = doc.attribute(form, "id").filter(|i| !i.is_empty());
    let scope = if id.is_some() { root } else { form };
    doc.descendants(scope).filter(|&n| control(n) && form_owner(doc, n) == Some(form)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find(doc: &Document, id: &str) -> NodeId {
        doc.descendants(Document::ROOT).find(|&n| doc.attribute(n, "id") == Some(id)).unwrap()
    }

    #[test]
    fn constraints() {
        let doc = slop_html::parse(
            "<form id=f>
              <input id=req required><input id=reqv required value=x><input id=ro required readonly>
              <input id=mail type=email value='a@b.c'><input id=badmail type=email value='nope'>
              <input id=mails type=email multiple value='a@b.c, x@y'>
              <input id=url type=url value='https://x.test/'><input id=badurl type=url value='x.test'>
              <input id=num type=number min=1 max=10 step=2 value=4><input id=low type=number min=5 value=3><input id=high type=number max=5 value=6>
              <input id=junk type=number value=abc><input id=date type=date min=2024-01-01 value=2023-12-31><input id=time type=time min=00:00 value=10:30:15><input id=time2 type=time value=10:30>
              <input id=week type=week value=2024-W01 step=2><input id=month type=month max=2024-02 value=2024-03>
              <input type=radio name=r id=r1 required><input type=radio name=r id=r2>
              <input type=checkbox id=cb required checked>
              <select id=sel required><option value=''>Pick<option>A</select>
              <select id=sel2 required><option value=''>Pick<option selected>A</select>
              <select id=multi required multiple><option>A</select>
              <fieldset id=fs disabled><input id=inside required></fieldset>
              <textarea id=ta required></textarea>
              <input type=hidden required id=hid>
            </form>",
        );
        let v = |id: &str| validity(&doc, find(&doc, id));
        assert!(v("req").value_missing);
        assert!(v("reqv").valid());
        assert!(v("ro").valid() && !will_validate(&doc, find(&doc, "ro")));
        assert!(v("mail").valid());
        assert!(v("badmail").type_mismatch);
        assert!(v("mails").valid());
        assert!(v("url").valid());
        assert!(v("badurl").type_mismatch);
        assert!(v("num").step_mismatch, "4 is not 1 + 2n");
        assert!(v("low").range_underflow);
        assert!(v("high").range_overflow);
        assert!(v("junk").bad_input);
        assert!(v("date").range_underflow);
        assert!(v("time").step_mismatch, "the default step is a minute");
        assert!(v("time2").valid());
        assert!(!v("week").step_mismatch);
        assert!(v("month").range_overflow);
        assert!(v("r1").value_missing && v("r2").value_missing, "the whole group is missing a value");
        assert!(v("cb").valid());
        assert!(v("sel").value_missing, "the placeholder option is selected");
        assert!(v("sel2").valid());
        assert!(v("multi").value_missing);
        assert!(v("inside").valid() && !will_validate(&doc, find(&doc, "inside")));
        assert!(v("ta").value_missing);
        assert!(!will_validate(&doc, find(&doc, "hid")));
        assert!(is_invalid(&doc, find(&doc, "f")));
        assert_eq!(in_range(&doc, find(&doc, "low")), Some(false));
        assert_eq!(in_range(&doc, find(&doc, "num")), Some(true));
        assert_eq!(in_range(&doc, find(&doc, "req")), None);
    }

    #[test]
    fn spec_constraint_edge_cases() {
        let mut doc = slop_html::parse(
            "<form id=f>
               <input id=s1 type=number step=0.003>
               <input id=s2 type=number step=1e-12>
               <input id=s3 type=number step=3e-15>
               <input id=base type=number value=9999 step=1>
               <input id=ro_color type=color readonly>
               <input id=ro_file type=file readonly>
               <input id=ro_submit type=submit readonly>
               <input id=dis_mail type=email value=nope disabled>
               <input id=dis_cb type=checkbox required disabled>
               <input id=r_empty type=radio name='' required>
               <textarea id=ta_dirty required>initial</textarea>
             </form>",
        );
        let s1 = find(&doc, "s1");
        doc.input_values.insert(s1, "3.6".into());
        assert!(!validity(&doc, s1).step_mismatch);

        let s2 = find(&doc, "s2");
        doc.input_values.insert(s2, "-12345678.9".into());
        assert!(!validity(&doc, s2).step_mismatch);

        let s3 = find(&doc, "s3");
        doc.input_values.insert(s3, "17".into());
        assert!(validity(&doc, s3).step_mismatch);

        let base = find(&doc, "base");
        doc.input_values.insert(base, "113.90".into());
        assert!(validity(&doc, base).step_mismatch);
        doc.set_attribute(base, "value", "113.90");
        assert!(!validity(&doc, base).step_mismatch);

        assert!(!will_validate(&doc, find(&doc, "ro_color")));
        assert!(!will_validate(&doc, find(&doc, "ro_file")));
        assert!(!will_validate(&doc, find(&doc, "ro_submit")));

        // Disabled controls still report non-mutability ValidityState flags,
        // but are not `:invalid` candidates.
        let dis_mail = find(&doc, "dis_mail");
        assert!(validity(&doc, dis_mail).type_mismatch);
        assert!(!validity(&doc, dis_mail).valid());
        assert!(!is_invalid(&doc, dis_mail));

        let dis_cb = find(&doc, "dis_cb");
        assert!(validity(&doc, dis_cb).value_missing);
        assert!(!is_invalid(&doc, dis_cb));

        assert!(!validity(&doc, find(&doc, "r_empty")).value_missing);

        let ta = find(&doc, "ta_dirty");
        assert!(!validity(&doc, ta).value_missing);
        doc.input_values.insert(ta, String::new());
        assert!(validity(&doc, ta).value_missing);
    }
}
