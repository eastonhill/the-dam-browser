//! Bytes to text, and a document's encoding where URLs and forms need it.
//! The decoders, the encoders and the sniffing (byte order mark, then the
//! `Content-Type` charset, then `<meta charset>`, then UTF-8 or
//! windows-1252) live in `slop_net::encoding`.

use slop_net::encoding::{Encoded, Encoding};
use slop_url::{ParseError, Url};

pub fn decode(bytes: &[u8], content_type: Option<&str>) -> String {
    slop_net::encoding::decode_html(bytes, content_type).0
}

/// An HTML document's text and the encoding it was decoded in.
pub fn decode_document(bytes: &[u8], content_type: Option<&str>) -> (String, Encoding) {
    slop_net::encoding::decode_html(bytes, content_type)
}

/// A frame's document, which falls back to its parent's encoding.
pub fn decode_frame_document(bytes: &[u8], content_type: Option<&str>, parent: Option<Encoding>) -> (String, Encoding) {
    slop_net::encoding::decode_html_in(bytes, content_type, parent)
}

/// `slop_html`'s name for an encoding (what `Document::encoding` holds).
pub fn for_dom(encoding: Encoding) -> slop_html::encoding::Encoding {
    slop_html::encoding::Encoding::for_label(encoding.name()).unwrap_or(slop_html::encoding::Encoding::Utf8)
}

/// A document's encoding (`document.characterSet`).
pub fn of_document(dom: &slop_html::Document) -> Encoding {
    Encoding::for_label(dom.encoding.name()).unwrap_or(Encoding::Utf8)
}

/// Resolve `input` against `base` as HTML's "encoding-parsing a URL" does:
/// the query is encoded in the document's (output) encoding.
pub fn join(base: &Url, input: &str, encoding: Encoding) -> Result<Url, ParseError> {
    let out = encoding.output_encoding();
    if out == Encoding::Utf8 {
        return base.join(input);
    }
    let encode = |s: &str, sink: &mut dyn FnMut(Result<&[u8], char>)| {
        out.encode_with(s, &mut |e| match e {
            Encoded::Bytes(b) => sink(Ok(b)),
            Encoded::Unmappable(c) => sink(Err(c)),
        })
    };
    base.join_with_encoding(input, Some(&encode))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_and_fallbacks() {
        assert_eq!(decode("räka".as_bytes(), Some("text/html; charset=UTF-8")), "räka");
        assert_eq!(decode(b"r\xe4ka \x80", Some("text/html; charset=iso-8859-1")), "räka €");
        assert_eq!(decode(b"r\xe4ka", None), "räka");
        assert_eq!(decode(b"<meta charset=\"windows-1252\">\xe5", None), "<meta charset=\"windows-1252\">å");
        assert_eq!(decode(b"<meta charset=shift_jis>\x93\xfa\x96\x7b", Some("text/html")), "<meta charset=shift_jis>日本");
        assert_eq!(decode(b"\xcf\xf0\xe8", Some("text/html; charset=windows-1251")), "При");
    }

    #[test]
    fn document_encoding_for_urls() {
        let (_, enc) = decode_document(b"<meta charset=shift_jis>", None);
        assert_eq!(for_dom(enc).name(), "Shift_JIS");
        let base = Url::parse("http://example.com/").unwrap();
        assert_eq!(join(&base, "?q=日本", enc).unwrap().to_string(), "http://example.com/?q=%93%FA%96{");
        assert_eq!(join(&base, "?q=한", enc).unwrap().to_string(), "http://example.com/?q=%26%2354620%3B");
        // UTF-16 pages use UTF-8 for URLs.
        assert_eq!(join(&base, "?ß", Encoding::Utf16Le).unwrap().to_string(), "http://example.com/?%C3%9F");
        assert_eq!(join(&base, "?ß", Encoding::WINDOWS_1252).unwrap().to_string(), "http://example.com/?%DF");
    }
}
