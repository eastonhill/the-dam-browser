//! A non-validating XML parser (XML 1.0, Namespaces in XML) that builds the
//! same [`Document`] the HTML parser does: for documents served as XML
//! (`application/xhtml+xml`, `application/xml`, `image/svg+xml`).
//!
//! What it does: elements with namespaces resolved, attributes as written
//! (prefixed ones keep their qualified name, as on foreign elements in
//! HTML), character and entity references, CDATA sections (as text),
//! comments, processing instructions and the doctype. The internal subset
//! of a doctype is skipped, except that the HTML entity names are known in a
//! document with an XHTML doctype, as browsers do. A well-formedness error
//! stops the parse with an [`XmlError`] saying where.
//!
//! Elements in namespaces other than XHTML, SVG and MathML (and in none)
//! are [`Namespace::Other`] elements, their namespace in
//! [`Document::namespaces`].

use crate::dom::{Document, Namespace, NodeId};
use std::collections::HashMap;

pub const XHTML_NS: &str = "http://www.w3.org/1999/xhtml";
pub const SVG_NS: &str = "http://www.w3.org/2000/svg";
pub const MATHML_NS: &str = "http://www.w3.org/1998/Math/MathML";
const XML_NS: &str = "http://www.w3.org/XML/1998/namespace";
const XMLNS_NS: &str = "http://www.w3.org/2000/xmlns/";

/// Where and why a document is not well-formed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XmlError {
    pub message: String,
    /// 1-based.
    pub line: usize,
    pub column: usize,
}

impl std::fmt::Display for XmlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (line {}, column {})", self.message, self.line, self.column)
    }
}

/// Parse a complete XML document.
pub fn parse_xml(text: &str) -> Result<Document, XmlError> {
    // XML 2.11: line ends become LF before anything else.
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text).replace("\r\n", "\n").replace('\r', "\n");
    let chars: Vec<char> = text.chars().collect();
    let mut p = Parser { s: chars, at: 0, doc: Document::new(), scopes: vec![HashMap::new()], html_entities: false, entities: HashMap::new(), expanded: 0 };
    p.document()?;
    p.doc.xml = true;
    Ok(p.doc)
}

/// Parse an XML fragment in the context of in-scope namespace bindings
/// (`""` for the default namespace). Used by XML `innerHTML`/`outerHTML`/
/// `insertAdjacentHTML`/`createContextualFragment`.
pub fn parse_xml_fragment(text: &str, scope: &HashMap<String, String>) -> Result<Document, XmlError> {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let chars: Vec<char> = text.chars().collect();
    let mut p = Parser {
        s: chars,
        at: 0,
        doc: Document::new(),
        scopes: vec![scope.clone()],
        html_entities: false,
        entities: HashMap::new(),
        expanded: 0,
    };
    p.content(Document::ROOT, true)?;
    p.doc.xml = true;
    Ok(p.doc)
}

struct Parser {
    /// The input; entity references in content are replaced in it by their text.
    s: Vec<char>,
    at: usize,
    doc: Document,
    /// Namespace prefix bindings, one map per open element (the outermost
    /// holds what is predeclared).
    scopes: Vec<HashMap<String, String>>,
    /// The doctype is an XHTML one: `&nbsp;` and the other HTML entity names resolve.
    html_entities: bool,
    /// General entities the internal subset declares (`<!ENTITY name "text">`).
    entities: HashMap<String, String>,
    /// Characters entity expansion has added, to stop exponential entities.
    expanded: usize,
}

/// The most text entity expansion may add to a document.
const MAX_EXPANSION: usize = 1 << 20;

fn is_name_start(c: char) -> bool {
    c.is_alphabetic() || c == '_' || c == ':' || (c as u32) >= 0xC0 && !c.is_whitespace()
}

fn is_name_char(c: char) -> bool {
    is_name_start(c) || c.is_ascii_digit() || c == '-' || c == '.' || c == '\u{B7}' || c.is_numeric()
}

fn is_ncname_start(c: char) -> bool {
    c != ':' && is_name_start(c)
}

/// Validate a Namespaces in XML 1.0 QName and split it into `(prefix, local)`.
fn split_qname(name: &str) -> Result<(&str, &str), &'static str> {
    match name.split_once(':') {
        None => {
            if name.chars().next().is_some_and(is_ncname_start) {
                Ok(("", name))
            } else {
                Err("invalid name")
            }
        }
        Some((p, l)) => {
            if p.is_empty() || l.is_empty() || l.contains(':') {
                return Err("invalid qualified name");
            }
            if !p.chars().next().is_some_and(is_ncname_start) || !l.chars().next().is_some_and(is_ncname_start) {
                return Err("invalid qualified name");
            }
            Ok((p, l))
        }
    }
}

fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r')
}

impl Parser {
    fn error<T>(&self, message: impl Into<String>) -> Result<T, XmlError> {
        let before = &self.s[..self.at.min(self.s.len())];
        let line = before.iter().filter(|&&c| c == '\n').count() + 1;
        let column = before.iter().rev().take_while(|&&c| c != '\n').count() + 1;
        Err(XmlError { message: message.into(), line, column })
    }

    fn peek(&self) -> Option<char> {
        self.s.get(self.at).copied()
    }

    fn starts_with(&self, text: &str) -> bool {
        let mut i = self.at;
        for c in text.chars() {
            if self.s.get(i) != Some(&c) {
                return false;
            }
            i += 1;
        }
        true
    }

    fn eat(&mut self, text: &str) -> bool {
        if self.starts_with(text) {
            self.at += text.chars().count();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, text: &str) -> Result<(), XmlError> {
        if self.eat(text) { Ok(()) } else { self.error(format!("expected \"{text}\"")) }
    }

    fn skip_space(&mut self) -> bool {
        let start = self.at;
        while self.peek().is_some_and(is_space) {
            self.at += 1;
        }
        self.at > start
    }

    fn name(&mut self) -> Result<String, XmlError> {
        match self.peek() {
            Some(c) if is_name_start(c) => {}
            _ => return self.error("expected a name"),
        }
        let start = self.at;
        while self.peek().is_some_and(is_name_char) {
            self.at += 1;
        }
        Ok(self.s[start..self.at].iter().collect())
    }

    /// Text up to `end` (not included), which is then skipped.
    fn until(&mut self, end: &str, what: &str) -> Result<String, XmlError> {
        let start = self.at;
        while !self.starts_with(end) {
            if self.at >= self.s.len() {
                self.at = start;
                return self.error(format!("unclosed {what}"));
            }
            self.at += 1;
        }
        let text = self.s[start..self.at].iter().collect();
        self.at += end.chars().count();
        Ok(text)
    }

    fn document(&mut self) -> Result<(), XmlError> {
        let mut seen_root = false;
        // The XML declaration, if any, is not a node.
        if self.starts_with("<?xml") && self.s.get(5).is_some_and(|&c| is_space(c) || c == '?') {
            self.until("?>", "XML declaration")?;
        }
        loop {
            self.skip_space();
            if self.at >= self.s.len() {
                break;
            }
            if self.starts_with("<!--") {
                self.comment(Document::ROOT)?;
            } else if self.starts_with("<?") {
                self.processing_instruction(Document::ROOT)?;
            } else if self.starts_with("<!DOCTYPE") {
                if seen_root {
                    return self.error("a doctype after the root element");
                }
                self.doctype()?;
            } else if self.peek() == Some('<') {
                if seen_root {
                    return self.error("more than one root element");
                }
                self.element(Document::ROOT)?;
                seen_root = true;
            } else {
                return self.error(if seen_root { "text after the root element" } else { "text before the root element" });
            }
        }
        if !seen_root {
            return self.error("no root element");
        }
        Ok(())
    }

    fn comment(&mut self, parent: NodeId) -> Result<(), XmlError> {
        self.expect("<!--")?;
        let text = self.until("-->", "comment")?;
        if text.contains("--") || text.ends_with('-') {
            return self.error("\"--\" is not allowed in a comment");
        }
        let node = self.doc.create_comment(&text);
        self.doc.append_child(parent, node);
        Ok(())
    }

    fn processing_instruction(&mut self, parent: NodeId) -> Result<(), XmlError> {
        self.expect("<?")?;
        let target = self.name()?;
        if target.eq_ignore_ascii_case("xml") {
            return self.error("an XML declaration that is not at the start");
        }
        self.skip_space();
        let data = self.until("?>", "processing instruction")?;
        let node = self.doc.create_processing_instruction(&target, &data);
        self.doc.append_child(parent, node);
        Ok(())
    }

    fn quoted(&mut self) -> Result<String, XmlError> {
        let quote = match self.peek() {
            Some(q @ ('"' | '\'')) => q,
            _ => return self.error("expected a quoted string"),
        };
        self.at += 1;
        self.until(&quote.to_string(), "quoted string")
    }

    fn doctype(&mut self) -> Result<(), XmlError> {
        self.expect("<!DOCTYPE")?;
        if !self.skip_space() {
            return self.error("expected a space after <!DOCTYPE");
        }
        let name = self.name()?;
        self.skip_space();
        let (mut public_id, mut system_id) = (String::new(), String::new());
        if self.eat("PUBLIC") {
            if !self.skip_space() {
                return self.error("expected a space after PUBLIC");
            }
            public_id = self.quoted()?;
            if !self.skip_space() {
                return self.error("expected a space after public identifier");
            }
            system_id = self.quoted()?;
        } else if self.eat("SYSTEM") {
            if !self.skip_space() {
                return self.error("expected a space after SYSTEM");
            }
            system_id = self.quoted()?;
        }
        self.skip_space();
        // The internal subset: skipped, quoted strings and comments included.
        if self.eat("[") {
            loop {
                match self.peek() {
                    None => return self.error("unclosed internal subset"),
                    Some(']') => {
                        self.at += 1;
                        break;
                    }
                    Some('"' | '\'') => {
                        self.quoted()?;
                    }
                    Some(_) if self.starts_with("<!--") => {
                        self.at += 4;
                        self.until("-->", "comment")?;
                    }
                    // A general entity with its replacement text; parameter
                    // entities (`%`) and external ones (SYSTEM) are skipped.
                    Some(_) if self.starts_with("<!ENTITY") => {
                        self.at += 8;
                        self.skip_space();
                        if self.eat("%") {
                            continue;
                        }
                        let name = self.name()?;
                        self.skip_space();
                        if matches!(self.peek(), Some('"' | '\'')) {
                            let value = self.quoted()?;
                            self.entities.entry(name).or_insert(value);
                        }
                    }
                    Some(_) => self.at += 1,
                }
            }
            self.skip_space();
        }
        self.expect(">")?;
        // Browsers know the HTML entity names in documents with these
        // public identifiers (the XHTML 1.x and MathML ones).
        self.html_entities = public_id.starts_with("-//W3C//DTD XHTML") || public_id.contains("MathML");
        let node = self.doc.create_doctype(&name, &public_id, &system_id);
        self.doc.append_child(Document::ROOT, node);
        Ok(())
    }

    /// The namespace a prefix (empty: the default namespace) stands for.
    fn lookup(&self, prefix: &str) -> Option<&str> {
        match prefix {
            "xml" => return Some(XML_NS),
            "xmlns" => return Some(XMLNS_NS),
            _ => {}
        }
        self.scopes.iter().rev().find_map(|s| s.get(prefix)).map(String::as_str).filter(|uri| !uri.is_empty())
    }

    fn element(&mut self, parent: NodeId) -> Result<(), XmlError> {
        let tag_start = self.at;
        self.expect("<")?;
        let qname = self.name()?;
        let (prefix, local) = match split_qname(&qname) {
            Ok(pair) => pair,
            Err(msg) => {
                self.at = tag_start;
                return self.error(format!("{msg}: \"{qname}\""));
            }
        };
        let mut attrs: Vec<(String, String)> = Vec::new();
        loop {
            let spaced = self.skip_space();
            match self.peek() {
                Some('>') | Some('/') => break,
                None => return self.error(format!("unclosed start tag <{qname}>")),
                _ if !spaced => return self.error("expected a space between attributes"),
                _ => {}
            }
            let attr_start = self.at;
            let name = self.name()?;
            if let Err(msg) = split_qname(&name) {
                self.at = attr_start;
                return self.error(format!("{msg}: \"{name}\""));
            }
            self.skip_space();
            self.expect("=")?;
            self.skip_space();
            let value = self.attribute_value()?;
            if attrs.iter().any(|(n, _)| *n == name) {
                return self.error(format!("attribute \"{name}\" given twice"));
            }
            attrs.push((name, value));
        }
        // Namespace declarations of this element apply to it and its content.
        let mut scope = HashMap::new();
        for (name, value) in &attrs {
            if name == "xmlns" {
                if value == XML_NS || value == XMLNS_NS {
                    return self.error("default namespace cannot be bound to xml or xmlns namespace");
                }
                scope.insert(String::new(), value.clone());
            } else if let Some(p) = name.strip_prefix("xmlns:") {
                if p == "xmlns" {
                    return self.error("the prefix \"xmlns\" cannot be declared");
                }
                if p == "xml" && value != XML_NS {
                    return self.error("the prefix \"xml\" can only be bound to the XML namespace");
                }
                if p != "xml" && (value == XML_NS || value == XMLNS_NS) {
                    return self.error(format!("the prefix \"{p}\" cannot be bound to a reserved namespace"));
                }
                if value.is_empty() {
                    return self.error(format!("the prefix \"{p}\" bound to no namespace"));
                }
                scope.insert(p.to_string(), value.clone());
            }
        }
        self.scopes.push(scope);
        let uri = match self.lookup(prefix) {
            Some(uri) => uri.to_string(),
            None if prefix.is_empty() => String::new(),
            None => {
                self.at = tag_start;
                return self.error(format!("the prefix \"{prefix}\" is not declared"));
            }
        };
        if prefix == "xmlns" {
            self.at = tag_start;
            return self.error("element cannot use the \"xmlns\" prefix");
        }
        for (name, _) in &attrs {
            if let Some((p, _)) = name.split_once(':')
                && p != "xmlns"
                && self.lookup(p).is_none()
            {
                self.at = tag_start;
                return self.error(format!("the prefix \"{p}\" is not declared"));
            }
        }
        let namespace = match uri.as_str() {
            XHTML_NS => Namespace::Html,
            SVG_NS => Namespace::Svg,
            MATHML_NS => Namespace::MathMl,
            _ => Namespace::Other,
        };
        let node = self.doc.create_element_ns(local, namespace);
        if namespace == Namespace::Other && !uri.is_empty() {
            self.doc.namespaces.insert(node, uri.clone());
        }
        if !prefix.is_empty() {
            self.doc.prefixes.insert(node, prefix.to_string());
        }
        let attrs: Vec<crate::Attribute> = attrs
            .into_iter()
            .map(|(name, value)| {
                // Unprefixed attributes have no namespace; `xmlns` and
                // `xmlns:*` are in the XMLNS namespace (Namespaces in XML §6.2).
                let ns = if name == "xmlns" {
                    Some(XMLNS_NS.to_string())
                } else {
                    name.split_once(':').and_then(|(p, _)| self.lookup(p)).map(str::to_string)
                };
                crate::Attribute { name, value, ns }
            })
            .collect();
        if let Some(e) = self.doc.element_mut(node) {
            e.attrs = attrs;
        }
        // An element's content goes in its template contents for <template>.
        let content_parent = if namespace == Namespace::Html && local == "template" { self.doc.template_contents(node).unwrap_or(node) } else { node };
        self.doc.append_child(parent, node);
        if self.eat("/>") {
            self.scopes.pop();
            return Ok(());
        }
        self.expect(">")?;
        self.content(content_parent, false)?;
        // The end tag.
        let end_start = self.at;
        self.expect("</")?;
        let end = self.name()?;
        if end != qname {
            self.at = end_start;
            return self.error(format!("the end tag </{end}> does not match <{qname}>"));
        }
        self.skip_space();
        self.expect(">")?;
        self.scopes.pop();
        Ok(())
    }

    fn attribute_value(&mut self) -> Result<String, XmlError> {
        let quote = match self.peek() {
            Some(q @ ('"' | '\'')) => q,
            _ => return self.error("an attribute value must be quoted"),
        };
        self.at += 1;
        let mut value = String::new();
        loop {
            match self.peek() {
                None => return self.error("unclosed attribute value"),
                Some(c) if c == quote => {
                    self.at += 1;
                    return Ok(value);
                }
                Some('<') => return self.error("\"<\" in an attribute value"),
                Some('&') => value.push_str(&self.reference()?),
                // XML 3.3.3: white space in attribute values becomes spaces.
                Some(c) if is_space(c) => {
                    value.push(' ');
                    self.at += 1;
                }
                Some(c) => {
                    value.push(c);
                    self.at += 1;
                }
            }
        }
    }

    /// A character or entity reference, starting at its `&`.
    fn reference(&mut self) -> Result<String, XmlError> {
        let start = self.at;
        self.expect("&")?;
        if self.eat("#") {
            let hex = self.eat("x");
            let digits_start = self.at;
            while self.peek().is_some_and(|c| if hex { c.is_ascii_hexdigit() } else { c.is_ascii_digit() }) {
                self.at += 1;
            }
            let digits: String = self.s[digits_start..self.at].iter().collect();
            let code = u32::from_str_radix(&digits, if hex { 16 } else { 10 }).ok();
            if !self.eat(";") {
                self.at = start;
                return self.error("a character reference without \";\"");
            }
            return match code.and_then(char::from_u32).filter(|&c| c != '\0') {
                Some(c) => Ok(c.to_string()),
                None => {
                    self.at = start;
                    self.error("a character reference to no character")
                }
            };
        }
        let name = match self.name() {
            Ok(name) => name,
            Err(_) => {
                self.at = start;
                return self.error("\"&\" not starting a reference (write &amp;)");
            }
        };
        if !self.eat(";") {
            self.at = start;
            return self.error(format!("the reference &{name} has no \";\""));
        }
        let text = match name.as_str() {
            "lt" => "<",
            "gt" => ">",
            "amp" => "&",
            "quot" => "\"",
            "apos" => "'",
            _ if self.entities.contains_key(&name) => {
                let value = self.entities[&name].clone();
                return Ok(value);
            }
            _ if self.html_entities => match crate::entities::exact(&name) {
                Some(text) => text,
                None => {
                    self.at = start;
                    return self.error(format!("the entity &{name}; is not defined"));
                }
            },
            _ => {
                self.at = start;
                return self.error(format!("the entity &{name}; is not defined"));
            }
        };
        Ok(text.to_string())
    }

    /// At `&name;` naming an entity the internal subset declares: the
    /// reference's length and the entity's text.
    fn declared_entity(&self) -> Option<(usize, String)> {
        if self.entities.is_empty() || self.peek() != Some('&') {
            return None;
        }
        let end = (self.at + 1..self.s.len().min(self.at + 200)).find(|&i| self.s[i] == ';')?;
        let name: String = self.s[self.at + 1..end].iter().collect();
        self.entities.get(&name).map(|value| (end + 1 - self.at, value.clone()))
    }

    /// The content of an element, up to its end tag (or EOF for a top-level fragment).
    fn content(&mut self, parent: NodeId, is_fragment: bool) -> Result<(), XmlError> {
        let mut text = String::new();
        loop {
            match self.peek() {
                None => {
                    if is_fragment {
                        if !text.is_empty() {
                            let node = self.doc.create_text(&std::mem::take(&mut text));
                            self.doc.append_child(parent, node);
                        }
                        return Ok(());
                    }
                    return self.error("unclosed element at the end of the document");
                }
                Some('<') => {
                    if self.starts_with("<![CDATA[") {
                        // A node of its own, after the text before it.
                        self.at += 9;
                        let data = self.until("]]>", "CDATA section")?;
                        if !text.is_empty() {
                            let node = self.doc.create_text(&std::mem::take(&mut text));
                            self.doc.append_child(parent, node);
                        }
                        let node = self.doc.create_text(&data);
                        self.doc.append_child(parent, node);
                        self.doc.cdata_sections.insert(node);
                        continue;
                    }
                    if !text.is_empty() {
                        let node = self.doc.create_text(&std::mem::take(&mut text));
                        self.doc.append_child(parent, node);
                    }
                    if self.starts_with("</") {
                        if is_fragment {
                            return self.error("unexpected closing tag");
                        }
                        return Ok(());
                    } else if self.starts_with("<!--") {
                        self.comment(parent)?;
                    } else if self.starts_with("<?") {
                        self.processing_instruction(parent)?;
                    } else if self.starts_with("<!") {
                        return self.error("markup declaration inside an element");
                    } else {
                        self.element(parent)?;
                    }
                }
                Some('&') => {
                    // A declared entity's text is markup: it goes back into the input.
                    if let Some((len, value)) = self.declared_entity() {
                        self.expanded += value.chars().count();
                        if self.expanded > MAX_EXPANSION {
                            return self.error("entities expand to too much text");
                        }
                        let replacement: Vec<char> = value.chars().collect();
                        self.s.splice(self.at..self.at + len, replacement);
                        continue;
                    }
                    text.push_str(&self.reference()?);
                }
                Some(']') if self.starts_with("]]>") => return self.error("\"]]>\" in text"),
                Some(c) => {
                    text.push(c);
                    self.at += 1;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dom::NodeData;

    fn element_names(doc: &Document) -> Vec<String> {
        doc.descendants(Document::ROOT).filter_map(|n| doc.element(n)).map(|e| format!("{}:{:?}", e.name, e.namespace)).collect()
    }

    #[test]
    fn xhtml_with_cdata_styles_and_namespaces() {
        let doc = parse_xml(
            "<?xml version=\"1.0\"?>\r\n<!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.0 Strict//EN\" \"x.dtd\" [ <!ENTITY e \"]>\"> ]>\n\
             <html xmlns=\"http://www.w3.org/1999/xhtml\" xmlns:s=\"http://www.w3.org/2000/svg\"><head><style><![CDATA[ div { color: red } ]]></style></head>\
             <body class='a&amp;b'>x&nbsp;&#65;&#x42;<!--c--><?pi data?><s:svg><s:rect s:x=\"1\" xlink:href=\"#a\" xmlns:xlink=\"http://www.w3.org/1999/xlink\"/></s:svg><br/><P>Up</P></body></html>",
        )
        .unwrap();
        assert_eq!(element_names(&doc), ["html:Html", "head:Html", "style:Html", "body:Html", "svg:Svg", "rect:Svg", "br:Html", "P:Html"]);
        let style = doc.find_element("style").unwrap();
        assert_eq!(doc.text_content(style), " div { color: red } ");
        assert!(doc.cdata_sections.contains(&doc.children(style)[0]));
        let body = doc.find_element("body").unwrap();
        assert_eq!(doc.attribute(body, "class"), Some("a&b"));
        assert_eq!(doc.text_content(body), "x\u{A0}ABUp");
        let rect = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.name == "rect")).unwrap();
        assert_eq!(doc.attribute(rect, "xlink:href"), Some("#a"));
        assert!(matches!(&doc.node(doc.children(Document::ROOT)[0]).data, NodeData::Doctype { name, .. } if name == "html"));
        assert!(doc.descendants(Document::ROOT).any(|n| matches!(&doc.node(n).data, NodeData::ProcessingInstruction { target, data } if target == "pi" && data == "data")));
    }

    #[test]
    fn entities_declared_in_the_internal_subset() {
        let doc = parse_xml(
            "<!DOCTYPE html [ <!ENTITY tree \"<span id='s'>leaf</span>\"> <!ENTITY % p \"x\"> <!ENTITY word 'w'> ]>\
             <html xmlns=\"http://www.w3.org/1999/xhtml\"><body title=\"&word;\"><p>a &tree; &word;</p></body></html>",
        )
        .unwrap();
        let span = doc.find_element("span").unwrap();
        assert_eq!(doc.attribute(span, "id"), Some("s"));
        assert_eq!(doc.text_content(doc.find_element("p").unwrap()), "a leaf w");
        assert_eq!(doc.attribute(doc.find_element("body").unwrap(), "title"), Some("w"));
        // Entities that refer to each other exponentially are stopped.
        let mut laughs = String::from("<!DOCTYPE a [ <!ENTITY l0 \"lol\">");
        for i in 1..20 {
            laughs.push_str(&format!("<!ENTITY l{i} \"&l{0};&l{0};&l{0};&l{0};\">", i - 1));
        }
        laughs.push_str("]><a>&l19;</a>");
        assert!(parse_xml(&laughs).unwrap_err().message.contains("too much"));
    }

    #[test]
    fn templates_get_their_contents() {
        let doc = parse_xml("<html xmlns=\"http://www.w3.org/1999/xhtml\"><body><template><b>t</b></template></body></html>").unwrap();
        let template = doc.find_element("template").unwrap();
        assert!(doc.children(template).is_empty());
        let contents = doc.template_contents(template).unwrap();
        assert_eq!(doc.text_content(contents), "t");
    }

    #[test]
    fn well_formedness_errors_say_where() {
        for (text, wanted) in [
            ("<a><b></a>", "does not match"),
            ("<a>", "unclosed element"),
            ("<a x=1/>", "must be quoted"),
            ("<a x='1' x='2'/>", "given twice"),
            ("<a>&nbsp;</a>", "not defined"),
            ("<a>&</a>", "not starting a reference"),
            ("<p:a/>", "not declared"),
            ("<a/><b/>", "more than one root"),
            ("text", "text before"),
            ("", "no root element"),
            ("<a>]]></a>", "in text"),
        ] {
            let error = parse_xml(text).unwrap_err();
            assert!(error.message.contains(wanted), "{text}: {error}");
        }
        let error = parse_xml("<a>\n  <b></c></a>").unwrap_err();
        assert_eq!((error.line, error.column), (2, 6));
    }
}
