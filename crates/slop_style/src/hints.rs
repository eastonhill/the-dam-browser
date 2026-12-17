//! Presentational hints: old HTML attributes like `bgcolor`, `width` and
//! `align` that act as low-priority author styles (HTML Standard, "Rendering").

use slop_css::Declaration;
use slop_html::{Document, Namespace, NodeId};

/// Whether a character is strongly right-to-left (bidi class R or AL), or
/// `None` when it is not strong at all; a rough cut of UAX #9's table that is
/// enough to find a paragraph's direction.
pub(crate) fn strong_rtl(c: char) -> Option<bool> {
    let u = c as u32;
    match u {
        0x0590..=0x08FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFE | 0x10800..=0x10FFF | 0x1E800..=0x1EFFF => {
            // Marks, digits and the like in these blocks are not strong.
            let weak = matches!(u, 0x0591..=0x05BD | 0x05BF | 0x05C1..=0x05C2 | 0x05C4..=0x05C5 | 0x05C7 | 0x0600..=0x060A
                | 0x060C | 0x0610..=0x061A | 0x064B..=0x066C | 0x0670 | 0x06D6..=0x06ED | 0x06F0..=0x06F9);
            if weak { None } else { Some(true) }
        }
        0x200E => Some(false),
        0x200F => Some(true),
        _ if c.is_alphabetic() => Some(false),
        _ => None,
    }
}

/// Whether an `<input>` element's `type` uses its value for `dir="auto"` (HTML §3.2.6.4).
fn input_type_auto_dir(ty: Option<&str>) -> bool {
    !matches!(
        ty.map(str::to_ascii_lowercase).as_deref(),
        Some(
            "date"
                | "month"
                | "week"
                | "time"
                | "datetime-local"
                | "number"
                | "range"
                | "color"
                | "checkbox"
                | "radio"
                | "file"
                | "image"
        )
    )
}

/// Whether `d` is a valid HTML `dir` attribute keyword (`ltr`, `rtl`, or `auto`).
fn is_valid_dir_keyword(d: &str) -> bool {
    d.eq_ignore_ascii_case("ltr") || d.eq_ignore_ascii_case("rtl") || d.eq_ignore_ascii_case("auto")
}

/// The directionality of an element with `dir=auto` (HTML §3.2.6.4): its first
/// strong character, skipping descendants with their own direction.
fn auto_direction_rtl(doc: &Document, el: NodeId) -> bool {
    fn walk(doc: &Document, n: NodeId) -> Option<bool> {
        for &c in doc.children(n) {
            match &doc.node(c).data {
                slop_html::NodeData::Text(t) => {
                    if let Some(rtl) = t.chars().find_map(strong_rtl) {
                        return Some(rtl);
                    }
                }
                slop_html::NodeData::Element(e) => {
                    if e.namespace == Namespace::Html
                        && (matches!(e.name.as_str(), "bdi" | "script" | "style" | "textarea")
                            || e.attr("dir").is_some_and(is_valid_dir_keyword))
                    {
                        continue;
                    }
                    if let Some(rtl) = walk(doc, c) {
                        return Some(rtl);
                    }
                }
                _ => {}
            }
        }
        None
    }
    if let Some(e) = doc.element(el) {
        if e.namespace == Namespace::Html {
            if e.name == "textarea" {
                return if let Some(v) = doc.input_values.get(&el) {
                    v.chars().find_map(strong_rtl).unwrap_or(false)
                } else {
                    doc.text_content(el).chars().find_map(strong_rtl).unwrap_or(false)
                };
            }
            if e.name == "input" {
                if !input_type_auto_dir(e.attr("type")) {
                    return false;
                }
                return doc.input_value(el).and_then(|v| v.chars().find_map(strong_rtl)).unwrap_or(false);
            }
        }
    }
    walk(doc, el).unwrap_or(false)
}

/// A legacy colour attribute (`bgcolor=ff0000`) as a CSS colour.
fn legacy_color(v: &str) -> String {
    let v = v.trim();
    let hexy = (v.len() == 3 || v.len() == 6) && v.bytes().all(|b| b.is_ascii_hexdigit());
    if hexy { format!("#{v}") } else { v.to_string() }
}

/// "85%" stays a percentage, "100" or "100px" becomes pixels.
fn legacy_length(v: &str) -> Option<String> {
    let v = v.trim();
    let digits: String = v.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    let n: f32 = digits.parse().ok()?;
    if v[digits.len()..].trim_start().starts_with('%') {
        Some(format!("{n}%"))
    } else {
        Some(format!("{n}px"))
    }
}

/// HTML Standard §2.3.4.2 rules for parsing integers (for `<ol start>` and `<li value>`).
fn parse_html_int(v: &str) -> Option<i32> {
    let s = v.trim_matches(|c: char| matches!(c, '\t' | '\n' | '\x0C' | '\r' | ' '));
    let (neg, rest) = if let Some(r) = s.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = s.strip_prefix('+') {
        (false, r)
    } else {
        (false, s)
    };
    let mut has_digit = false;
    let mut val: i64 = 0;
    for b in rest.bytes() {
        if !b.is_ascii_digit() {
            break;
        }
        has_digit = true;
        val = val.saturating_mul(10).saturating_add((b - b'0') as i64);
        if val > i32::MAX as i64 + 1 {
            break;
        }
    }
    if !has_digit {
        return None;
    }
    let signed = if neg { -val } else { val };
    Some(signed.clamp(i32::MIN as i64, i32::MAX as i64) as i32)
}

fn nearest_table(doc: &Document, mut id: NodeId) -> Option<NodeId> {
    while let Some(p) = doc.parent(id) {
        if doc.element(p).is_some_and(|e| e.is_html("table")) {
            return Some(p);
        }
        id = p;
    }
    None
}

pub fn for_element(doc: &Document, el: NodeId) -> Vec<Declaration> {
    let Some(e) = doc.element(el) else { return Vec::new() };
    if e.namespace == Namespace::MathMl && e.name == "mspace" {
        let mut css = String::from("display:inline-block;");
        if let Some(w) = e.attr("width").and_then(legacy_length) {
            css += &format!("width:{w};");
        }
        if let Some(h) = e.attr("height").and_then(legacy_length) {
            css += &format!("height:{h};");
        }
        return slop_css::parse_declarations(&css);
    }
    // SVG presentation attributes (SVG 2 §6.6).
    if e.namespace == Namespace::Svg {
        return if e.attrs.is_empty() { Vec::new() } else { crate::svgprops::hints(e) };
    }
    if e.namespace != Namespace::Html || e.attrs.is_empty() && !matches!(e.name.as_str(), "td" | "th" | "bdi") {
        return Vec::new();
    }
    let name = e.name.as_str();
    if !matches!(name, "td" | "th" | "bdi")
        && e.attrs.iter().all(|a| {
            let n = a.name.as_str();
            matches!(n, "id" | "class" | "style" | "href" | "src" | "title" | "role" | "tabindex" | "name" | "placeholder" | "rel" | "target" | "alt")
                || (n == "value" && name != "li")
                || n.starts_with("data-")
                || n.starts_with("aria-")
        })
    {
        return Vec::new();
    }
    let attr = |n: &str| e.attr(n);
    let mut css = String::new();

    // The `dir` attribute (HTML "Rendering" 15.3.5): `auto`, and `<bdi>`
    // without a valid `dir`, take the direction of the first strong character;
    // `<input type="tel">` without a valid `dir` defaults to LTR.
    let rtl = match attr("dir") {
        Some(d) if d.eq_ignore_ascii_case("rtl") => Some(true),
        Some(d) if d.eq_ignore_ascii_case("ltr") => Some(false),
        Some(d) if d.eq_ignore_ascii_case("auto") => Some(auto_direction_rtl(doc, el)),
        _ if name == "bdi" => Some(auto_direction_rtl(doc, el)),
        _ if name == "input" && attr("type").is_some_and(|t| t.eq_ignore_ascii_case("tel")) => Some(false),
        _ => None,
    };
    if let Some(rtl) = rtl {
        css += if rtl { "direction:rtl;" } else { "direction:ltr;" };
    }

    if matches!(name, "body" | "table" | "tr" | "td" | "th" | "thead" | "tbody" | "tfoot" | "marquee") {
        if let Some(c) = attr("bgcolor") {
            css += &format!("background-color:{};", legacy_color(c));
        }
    }
    if name == "body" {
        if let Some(c) = attr("text") {
            css += &format!("color:{};", legacy_color(c));
        }
        for (a, side) in [("marginwidth", "left"), ("marginwidth", "right"), ("leftmargin", "left"), ("rightmargin", "right"), ("marginheight", "top"), ("marginheight", "bottom"), ("topmargin", "top"), ("bottommargin", "bottom")] {
            if let Some(v) = attr(a).and_then(legacy_length) {
                css += &format!("margin-{side}:{v};");
            }
        }
    }
    if name == "font" {
        if let Some(c) = attr("color") {
            css += &format!("color:{};", legacy_color(c));
        }
        if let Some(f) = attr("face") {
            css += &format!("font-family:{f};");
        }
        if let Some(size) = attr("size") {
            let s = size.trim();
            let n: Option<i32> = match s.chars().next() {
                Some('+') => s[1..].parse::<i32>().ok().map(|n| 3 + n),
                Some('-') => s[1..].parse::<i32>().ok().map(|n| 3 - n),
                _ => s.parse().ok(),
            };
            if let Some(n) = n {
                let kw = ["x-small", "x-small", "small", "medium", "large", "x-large", "xx-large", "xxx-large"];
                css += &format!("font-size:{};", kw[n.clamp(1, 7) as usize]);
            }
        }
    }
    if matches!(name, "table" | "td" | "th" | "col" | "colgroup" | "img" | "iframe" | "video" | "embed" | "object" | "hr" | "pre" | "input") {
        // A zero width on a table or cell is ignored (HTML 15.3.10).
        let zero = |w: &String| matches!(name, "table" | "td" | "th") && w.trim_end_matches("px").trim() == "0";
        if let Some(w) = attr("width").and_then(legacy_length).filter(|w| !zero(w)) {
            css += &format!("width:{w};");
        }
    }
    if matches!(name, "table" | "td" | "th" | "tr" | "img" | "iframe" | "video" | "embed" | "object" | "input") {
        if let Some(h) = attr("height").and_then(legacy_length) {
            css += &format!("height:{h};");
        }
    }
    if let Some(align) = attr("align").map(|a| a.trim().to_ascii_lowercase()) {
        match name {
            "table" if align == "center" => css += "margin-left:auto;margin-right:auto;",
            "div" | "p" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "caption" | "legend" | "td" | "th" | "tr" | "tbody"
            | "thead" | "tfoot" => {
                let v = match align.as_str() {
                    "center" | "middle" => "-webkit-center",
                    "left" => "left",
                    "right" => "right",
                    "justify" => "justify",
                    _ => "",
                };
                if !v.is_empty() {
                    css += &format!("text-align:{v};");
                }
            }
            _ => {}
        }
    }
    if matches!(name, "td" | "th" | "tr" | "tbody" | "thead" | "tfoot" | "col") {
        if let Some(v) = attr("valign") {
            css += &format!("vertical-align:{};", v.trim());
        }
    }
    if matches!(name, "td" | "th") {
        if attr("nowrap").is_some() {
            css += "white-space:nowrap;";
        }
        if let Some(table) = nearest_table(doc, el) {
            let t = doc.element(table).unwrap();
            if let Some(p) = t.attr("cellpadding").and_then(legacy_length) {
                css += &format!("padding:{p};");
            }
            if t.attr("border").and_then(|b| b.trim().parse::<f32>().ok()).is_some_and(|b| b > 0.0) {
                css += "border:1px inset gray;";
            }
        }
    }
    if name == "table" {
        if let Some(s) = attr("cellspacing").and_then(legacy_length) {
            css += &format!("border-spacing:{s};");
        }
        if let Some(b) = attr("border").and_then(|b| b.trim().parse::<f32>().ok()) {
            css += &format!("border:{b}px outset gray;");
        }
        // bordercolor: the table's border colour (HTML 15.3.10).
        if let Some(c) = attr("bordercolor") {
            css += &format!("border-color:{};", legacy_color(c));
        }
    }
    if matches!(name, "ul" | "ol" | "li") {
        if let Some(t) = attr("type") {
            let v = match t.trim() {
                "1" => "decimal",
                "a" => "lower-alpha",
                "A" => "upper-alpha",
                "i" => "lower-roman",
                "I" => "upper-roman",
                other => match other.to_ascii_lowercase().as_str() {
                    "disc" => "disc",
                    "circle" => "circle",
                    "square" => "square",
                    "none" => "none",
                    _ => "",
                },
            };
            if !v.is_empty() {
                css += &format!("list-style-type:{v};");
            }
        }
    }
    if name == "ol" {
        if let Some(start) = attr("start").and_then(parse_html_int) {
            if attr("reversed").is_some() {
                css += &format!("counter-reset:reversed(list-item) {};", start.saturating_add(1));
            } else {
                css += &format!("counter-reset:list-item {};", start.saturating_sub(1));
            }
        }
    }
    if name == "li" {
        if let Some(v) = attr("value").and_then(parse_html_int) {
            css += &format!("counter-set:list-item {v};");
        }
    }
    if name == "img" {
        if let Some(b) = attr("border").and_then(legacy_length) {
            css += &format!("border:{b} solid;");
        }
        if let Some(h) = attr("hspace").and_then(legacy_length) {
            css += &format!("margin-left:{h};margin-right:{h};");
        }
        if let Some(v) = attr("vspace").and_then(legacy_length) {
            css += &format!("margin-top:{v};margin-bottom:{v};");
        }
    }
    if name == "hr" {
        if let Some(c) = attr("color") {
            css += &format!("border-color:{};background-color:{};", legacy_color(c), legacy_color(c));
        }
        if attr("noshade").is_some() {
            css += "border-style:solid;";
        }
    }
    if css.is_empty() {
        return Vec::new();
    }
    slop_css::parse_declarations(&css)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find(doc: &Document, id: &str) -> NodeId {
        doc.descendants(Document::ROOT)
            .find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some(id)))
            .unwrap()
    }

    fn dir_hint(doc: &Document, id: &str) -> Option<String> {
        for_element(doc, find(doc, id))
            .into_iter()
            .find(|d| d.name == "direction")
            .and_then(|d| {
                d.value.into_iter().find_map(|cv| match cv {
                    slop_css::ComponentValue::Token(slop_css::Token::Ident(s)) => Some(s),
                    _ => None,
                })
            })
    }

    #[test]
    fn dir_auto_textarea_and_input_and_invalid_dir() {
        let mut doc = slop_html::parse(
            "<textarea id=ta dir=auto>\u{05D0}</textarea>\
             <input id=inp dir=auto value='abc'>\
             <input id=tel type=tel>\
             <input id=num type=number dir=auto value='\u{05D0}'>\
             <div id=d dir=auto><span dir=invalid>\u{05D0}</span></div>\
             <bdi id=b dir=invalid>\u{05D0}</bdi>",
        );
        assert_eq!(dir_hint(&doc, "ta").as_deref(), Some("rtl"));
        assert_eq!(dir_hint(&doc, "inp").as_deref(), Some("ltr"));
        let inp_id = find(&doc, "inp");
        doc.input_values.insert(inp_id, "\u{05D0}".into());
        assert_eq!(dir_hint(&doc, "inp").as_deref(), Some("rtl"));
        assert_eq!(dir_hint(&doc, "tel").as_deref(), Some("ltr"));
        assert_eq!(dir_hint(&doc, "num").as_deref(), Some("ltr"));
        assert_eq!(dir_hint(&doc, "d").as_deref(), Some("rtl"));
        assert_eq!(dir_hint(&doc, "b").as_deref(), Some("rtl"));
    }
}
