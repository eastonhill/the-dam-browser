//! HTML parsing after the WHATWG HTML Standard, section 13.2
//! (<https://html.spec.whatwg.org/multipage/parsing.html>).
//!
//! - [`tokenizer`]: the tokenization state machine, with character references.
//! - [`tree_builder`]: the tree construction stage (insertion modes, the stack
//!   of open elements, active formatting elements, the adoption agency
//!   algorithm, foster parenting, templates, foreign content, fragments).
//! - [`dom`]: the resulting document tree, with the mutation helpers and the
//!   serializer (`innerHTML`) a script engine needs.
//!
//! The parser is checked against the html5lib test suite (see `tests/`).
//! Scripts are not run while parsing; whether scripting counts as enabled,
//! which decides how `<noscript>` is parsed, is a [`ParseOptions`] flag and is
//! off by default.

pub mod dom;
pub mod encoding;
pub mod entities;
mod entities_table;
pub mod tokenizer;
pub mod tree_builder;
pub mod xml;

pub use dom::{Document, ElementData, Namespace, Node, NodeData, NodeId, SerializeOptions, ShadowRootInit, ShadowRootMode, SlotAssignmentMode, is_valid_custom_element_name, is_valid_shadow_host};
pub use tokenizer::{Attribute, Token, Tokenizer};
pub use xml::{XmlError, parse_xml};

/// Knobs for [`parse_with`] and [`parse_fragment_with`].
#[derive(Debug, Clone, Default)]
pub struct ParseOptions {
    /// The spec's scripting flag. When set, `<noscript>` content is one text
    /// node (it is not meant to be shown); when clear it is parsed as markup.
    pub scripting: bool,
    /// The document is an `iframe` `srcdoc` document, which is never put in
    /// quirks mode for lacking a doctype.
    pub iframe_srcdoc: bool,
}

/// The element a fragment is parsed "inside of", and what else the fragment
/// parser wants to know about where that element lives. Usually made with
/// [`Document::fragment_context`].
#[derive(Debug, Clone)]
pub struct FragmentContext<'a> {
    pub element: &'a ElementData,
    /// The context element's document is in quirks mode.
    pub quirks_mode: bool,
    /// The context element's document is in limited-quirks mode.
    pub limited_quirks_mode: bool,
    /// The context element is a `form` or has a `form` ancestor.
    pub in_form: bool,
}

impl<'a> FragmentContext<'a> {
    /// A context element in a no-quirks document, outside any form.
    pub fn new(element: &'a ElementData) -> Self {
        FragmentContext { element, quirks_mode: false, limited_quirks_mode: false, in_form: element.is_html("form") }
    }
}

/// Parse a complete HTML document.
pub fn parse(html: &str) -> Document {
    let mut doc = tree_builder::TreeBuilder::new().parse(html);
    doc.attach_declarative_shadow_roots();
    doc
}

/// Parse a complete HTML document without attaching declarative shadow roots
/// (used by `DOMParser.parseFromString` and non-DSD `document.write`).
pub fn parse_without_declarative_shadow_roots(html: &str) -> Document {
    tree_builder::TreeBuilder::new().parse(html)
}

/// Parse a complete HTML document with non-default options.
pub fn parse_with(html: &str, options: &ParseOptions) -> Document {
    let mut doc = tree_builder::TreeBuilder::with_options(options).parse(html);
    doc.attach_declarative_shadow_roots();
    doc
}

/// Parse an HTML document from its bytes: sniff the encoding (byte order
/// mark, the `Content-Type` charset `transport_charset`, the `<meta>`
/// prescan; see [`encoding::sniff`]), decode, and parse. The encoding used
/// ends up in [`Document::encoding`].
///
/// When the encoding was only a guess (no BOM or transport charset), the
/// first `<meta charset>` or `http-equiv=content-type` pragma the parser
/// meets may name another one; then, as the spec's "change the encoding"
/// does, the bytes are decoded again in that encoding and parsed anew. This
/// catches a `<meta>` past the prescan's 1024 bytes.
///
/// Encodings this crate cannot decode (the legacy ones needing tables) are
/// decoded as UTF-8 instead, and recorded as such.
pub fn parse_bytes(bytes: &[u8], transport_charset: Option<&str>, options: &ParseOptions) -> Document {
    use encoding::{Confidence, Encoding};
    let (sniffed, confidence) = encoding::sniff(bytes, transport_charset);
    let parse_in = |enc: Encoding| {
        let (text, used) = match encoding::decode(bytes, enc) {
            Some(text) => (text, encoding::bom_sniff(bytes).map_or(enc, |(e, _)| e)),
            None => (String::from_utf8_lossy(bytes).into_owned(), Encoding::Utf8),
        };
        let mut doc = parse_with(&text, options);
        doc.encoding = used;
        doc
    };
    let doc = parse_in(sniffed);
    if confidence == Confidence::Certain || matches!(doc.encoding, Encoding::Utf16Be | Encoding::Utf16Le) {
        return doc;
    }
    match doc.meta_declared_encoding() {
        Some(declared) if declared != doc.encoding && declared != sniffed && encoding::decode(b"", declared).is_some() => {
            parse_in(declared)
        }
        _ => doc,
    }
}

/// The HTML fragment parsing algorithm (spec section 13.4), as used by
/// `innerHTML`: parse `html` as the content of `context_element`.
///
/// The result is a [`Document`] used as a container: the parsed nodes are the
/// children of [`Document::ROOT`]. Move them into another document with
/// [`Document::adopt_children`], or use [`Document::set_inner_html`], which
/// does both steps.
pub fn parse_fragment(html: &str, context_element: &ElementData) -> Document {
    parse_fragment_with(html, &FragmentContext::new(context_element), &ParseOptions::default())
}

/// [`parse_fragment`] with everything spelled out.
pub fn parse_fragment_with(html: &str, context: &FragmentContext, options: &ParseOptions) -> Document {
    tree_builder::TreeBuilder::with_options(options).parse_fragment(html, context)
}

#[cfg(test)]
mod tests {
    use super::*;
    use encoding::Encoding;

    fn body_text(doc: &Document) -> String {
        doc.text_content(doc.find_element("body").unwrap())
    }

    #[test]
    fn parse_bytes_sniffs_and_decodes() {
        let opts = ParseOptions::default();
        // Prescanned meta.
        let doc = parse_bytes(b"<meta charset=windows-1252><p>caf\xE9 \x80", None, &opts);
        assert_eq!(doc.encoding, Encoding::Windows1252);
        assert_eq!(body_text(&doc), "caf\u{e9} \u{20AC}");
        // Transport charset wins over meta, with certainty.
        let doc = parse_bytes("<meta charset=windows-1252><p>caf\u{e9}".as_bytes(), Some("utf-8"), &opts);
        assert_eq!((doc.encoding, body_text(&doc).as_str()), (Encoding::Utf8, "caf\u{e9}"));
        // BOM wins over everything and is not part of the text.
        let doc = parse_bytes(b"\xFF\xFE<\0p\0>\0x\0", Some("windows-1252"), &opts);
        assert_eq!((doc.encoding, body_text(&doc).as_str()), (Encoding::Utf16Le, "x"));
        // No declaration: valid UTF-8 is taken as UTF-8, else windows-1252.
        let doc = parse_bytes("<p>\u{1F600}".as_bytes(), None, &opts);
        assert_eq!((doc.encoding, body_text(&doc).as_str()), (Encoding::Utf8, "\u{1F600}"));
        let doc = parse_bytes(b"<p>\xE9", None, &opts);
        assert_eq!((doc.encoding, body_text(&doc).as_str()), (Encoding::Windows1252, "\u{e9}"));
        // A meta beyond the prescan's 1024 bytes changes the encoding: the
        // document is decoded again and reparsed.
        let mut late = b"<!doctype html><title>".to_vec();
        late.extend(std::iter::repeat_n(b'x', 1100));
        late.extend(b"</title><meta charset=\"windows-1252\"><p>\xC3\xA9");
        let doc = parse_bytes(&late, None, &opts);
        assert_eq!(doc.encoding, Encoding::Windows1252);
        assert_eq!(body_text(&doc), "\u{c3}\u{a9}");
        // ...but not when the encoding was certain.
        let doc = parse_bytes(&late, Some("utf-8"), &opts);
        assert_eq!((doc.encoding, body_text(&doc).as_str()), (Encoding::Utf8, "\u{e9}"));
        // An encoding without a decoder here falls back to UTF-8.
        let doc = parse_bytes(b"<meta charset=shift_jis><p>ok", None, &opts);
        assert_eq!(doc.encoding, Encoding::Utf8);
        assert_eq!(parse("<p>").encoding, Encoding::Utf8);
    }

    #[test]
    fn meta_declared_encoding() {
        assert_eq!(parse("<meta charset=koi8-r>").meta_declared_encoding(), Some(Encoding::Koi8R));
        assert_eq!(
            parse("<meta charset=bogus><meta http-equiv=Content-Type content='text/html; charset=utf-16'>")
                .meta_declared_encoding(),
            Some(Encoding::Utf8)
        );
        assert_eq!(parse("<meta content='text/html; charset=gbk'>").meta_declared_encoding(), None);
        // <meta> breaks out of foreign content, so it is an HTML meta here.
        assert_eq!(parse("<svg><meta charset=gbk></svg>").meta_declared_encoding(), Some(Encoding::Gbk));
    }
}
