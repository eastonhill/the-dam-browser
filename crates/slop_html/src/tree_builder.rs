//! Tree construction, spec section 13.2.6.
//!
//! This follows the current text of the standard, which differs from older
//! descriptions of the algorithm in two visible ways: `<select>` no longer has
//! insertion modes of its own (its content is parsed "in body", with `select`
//! acting as a scope boundary), and `<?target data?>` makes a processing
//! instruction node rather than a comment.
//!
//! Not implemented, because they need machinery this browser does not have
//! yet: running scripts (and with it `document.write`), declarative shadow
//! roots, `<template for>` patching and the parser-integrated sanitizer.

use crate::dom::{Document, ElementData, Namespace, NodeData, NodeId};
use crate::tokenizer::{Doctype, State, Tag, Token, Tokenizer};
use crate::{FragmentContext, ParseOptions};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Initial,
    BeforeHtml,
    BeforeHead,
    InHead,
    InHeadNoscript,
    AfterHead,
    InBody,
    Text,
    InTable,
    InTableText,
    InCaption,
    InColumnGroup,
    InTableBody,
    InRow,
    InCell,
    InTemplate,
    AfterBody,
    InFrameset,
    AfterFrameset,
    AfterAfterBody,
    AfterAfterFrameset,
}

/// An entry in the list of active formatting elements: a marker, or an
/// element with the token it was created for.
#[derive(Debug, Clone)]
enum Formatting {
    Marker,
    Element(NodeId, Tag),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    Default,
    ListItem,
    Button,
    Table,
}

/// A token as the insertion modes see it. Character tokens arrive in runs of
/// one kind: only whitespace, a single U+0000, or anything else.
#[derive(Clone, Copy)]
enum Tok<'a> {
    Doctype(&'a Doctype),
    Start(&'a Tag),
    End(&'a Tag),
    Comment(&'a str),
    Pi(&'a str, &'a str),
    Space(&'a str),
    Null,
    Chars(&'a str),
    Eof,
}

/// What a rule did with a token: handled it, or asked for it to be processed
/// again (after switching the insertion mode).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Flow {
    Done,
    Reprocess,
}
use Flow::{Done, Reprocess};

/// The spec allows a limit on nesting depth; this is the one Blink and WebKit
/// use. An element opened deeper than this becomes a sibling of the element it
/// would have been a child of. It keeps the "has an element in scope" walks,
/// and everything that later recurses over the tree, bounded.
const MAX_DEPTH: usize = 512;

fn is_whitespace_char(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\x0C' | '\r' | ' ')
}

fn tag(name: &str) -> Tag {
    Tag { name: name.to_string(), ..Tag::default() }
}

/// The HTML elements of the "special" category (13.2.4.2). Sorted.
const SPECIAL: &[&str] = &[
    "address",
    "applet",
    "area",
    "article",
    "aside",
    "base",
    "basefont",
    "bgsound",
    "blockquote",
    "body",
    "br",
    "button",
    "caption",
    "center",
    "col",
    "colgroup",
    "dd",
    "details",
    "dir",
    "div",
    "dl",
    "dt",
    "embed",
    "fieldset",
    "figcaption",
    "figure",
    "footer",
    "form",
    "frame",
    "frameset",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "head",
    "header",
    "hgroup",
    "hr",
    "html",
    "iframe",
    "img",
    "input",
    "keygen",
    "li",
    "link",
    "listing",
    "main",
    "marquee",
    "menu",
    "meta",
    "nav",
    "noembed",
    "noframes",
    "noscript",
    "object",
    "ol",
    "p",
    "param",
    "plaintext",
    "pre",
    "script",
    "search",
    "section",
    "select",
    "source",
    "style",
    "summary",
    "table",
    "tbody",
    "td",
    "template",
    "textarea",
    "tfoot",
    "th",
    "thead",
    "title",
    "tr",
    "track",
    "ul",
    "wbr",
    "xmp",
];

fn is_special_html(name: &str) -> bool {
    SPECIAL.binary_search(&name).is_ok()
}

fn is_implied_end(name: &str) -> bool {
    matches!(name, "dd" | "dt" | "li" | "optgroup" | "option" | "p" | "rb" | "rp" | "rt" | "rtc")
}

fn is_heading(name: &str) -> bool {
    matches!(name, "h1" | "h2" | "h3" | "h4" | "h5" | "h6")
}

/// Start tags that make foreign content (SVG/MathML) hand back to HTML.
const FOREIGN_BREAKOUT: &[&str] = &[
    "b",
    "big",
    "blockquote",
    "body",
    "br",
    "center",
    "code",
    "dd",
    "div",
    "dl",
    "dt",
    "em",
    "embed",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "head",
    "hr",
    "i",
    "img",
    "li",
    "listing",
    "menu",
    "meta",
    "nobr",
    "ol",
    "p",
    "pre",
    "ruby",
    "s",
    "small",
    "span",
    "strong",
    "strike",
    "sub",
    "sup",
    "table",
    "tt",
    "u",
    "ul",
    "var",
];

/// SVG element names that are not all lower case (13.2.6.5).
const SVG_TAG_NAMES: &[(&str, &str)] = &[
    ("altglyph", "altGlyph"),
    ("altglyphdef", "altGlyphDef"),
    ("altglyphitem", "altGlyphItem"),
    ("animatecolor", "animateColor"),
    ("animatemotion", "animateMotion"),
    ("animatetransform", "animateTransform"),
    ("clippath", "clipPath"),
    ("feblend", "feBlend"),
    ("fecolormatrix", "feColorMatrix"),
    ("fecomponenttransfer", "feComponentTransfer"),
    ("fecomposite", "feComposite"),
    ("feconvolvematrix", "feConvolveMatrix"),
    ("fediffuselighting", "feDiffuseLighting"),
    ("fedisplacementmap", "feDisplacementMap"),
    ("fedistantlight", "feDistantLight"),
    ("fedropshadow", "feDropShadow"),
    ("feflood", "feFlood"),
    ("fefunca", "feFuncA"),
    ("fefuncb", "feFuncB"),
    ("fefuncg", "feFuncG"),
    ("fefuncr", "feFuncR"),
    ("fegaussianblur", "feGaussianBlur"),
    ("feimage", "feImage"),
    ("femerge", "feMerge"),
    ("femergenode", "feMergeNode"),
    ("femorphology", "feMorphology"),
    ("feoffset", "feOffset"),
    ("fepointlight", "fePointLight"),
    ("fespecularlighting", "feSpecularLighting"),
    ("fespotlight", "feSpotLight"),
    ("fetile", "feTile"),
    ("feturbulence", "feTurbulence"),
    ("foreignobject", "foreignObject"),
    ("glyphref", "glyphRef"),
    ("lineargradient", "linearGradient"),
    ("radialgradient", "radialGradient"),
    ("textpath", "textPath"),
];

/// "Adjust SVG attributes" (13.2.6.1). Sorted, for binary search.
const SVG_ATTR_NAMES: &[(&str, &str)] = &[
    ("attributename", "attributeName"),
    ("attributetype", "attributeType"),
    ("basefrequency", "baseFrequency"),
    ("baseprofile", "baseProfile"),
    ("calcmode", "calcMode"),
    ("clippathunits", "clipPathUnits"),
    ("diffuseconstant", "diffuseConstant"),
    ("edgemode", "edgeMode"),
    ("filterunits", "filterUnits"),
    ("glyphref", "glyphRef"),
    ("gradienttransform", "gradientTransform"),
    ("gradientunits", "gradientUnits"),
    ("kernelmatrix", "kernelMatrix"),
    ("kernelunitlength", "kernelUnitLength"),
    ("keypoints", "keyPoints"),
    ("keysplines", "keySplines"),
    ("keytimes", "keyTimes"),
    ("lengthadjust", "lengthAdjust"),
    ("limitingconeangle", "limitingConeAngle"),
    ("markerheight", "markerHeight"),
    ("markerunits", "markerUnits"),
    ("markerwidth", "markerWidth"),
    ("maskcontentunits", "maskContentUnits"),
    ("maskunits", "maskUnits"),
    ("numoctaves", "numOctaves"),
    ("pathlength", "pathLength"),
    ("patterncontentunits", "patternContentUnits"),
    ("patterntransform", "patternTransform"),
    ("patternunits", "patternUnits"),
    ("pointsatx", "pointsAtX"),
    ("pointsaty", "pointsAtY"),
    ("pointsatz", "pointsAtZ"),
    ("preservealpha", "preserveAlpha"),
    ("preserveaspectratio", "preserveAspectRatio"),
    ("primitiveunits", "primitiveUnits"),
    ("refx", "refX"),
    ("refy", "refY"),
    ("repeatcount", "repeatCount"),
    ("repeatdur", "repeatDur"),
    ("requiredextensions", "requiredExtensions"),
    ("requiredfeatures", "requiredFeatures"),
    ("specularconstant", "specularConstant"),
    ("specularexponent", "specularExponent"),
    ("spreadmethod", "spreadMethod"),
    ("startoffset", "startOffset"),
    ("stddeviation", "stdDeviation"),
    ("stitchtiles", "stitchTiles"),
    ("surfacescale", "surfaceScale"),
    ("systemlanguage", "systemLanguage"),
    ("tablevalues", "tableValues"),
    ("targetx", "targetX"),
    ("targety", "targetY"),
    ("textlength", "textLength"),
    ("viewbox", "viewBox"),
    ("viewtarget", "viewTarget"),
    ("xchannelselector", "xChannelSelector"),
    ("ychannelselector", "yChannelSelector"),
    ("zoomandpan", "zoomAndPan"),
];

/// Public identifier prefixes that put a document in quirks mode
/// (13.2.6.4.1), in lower case.
const QUIRKY_PUBLIC_PREFIXES: &[&str] = &[
    "+//silmaril//dtd html pro v0r11 19970101//",
    "-//as//dtd html 3.0 aswedit + extensions//",
    "-//advasoft ltd//dtd html 3.0 aswedit + extensions//",
    "-//ietf//dtd html 2.0 level 1//",
    "-//ietf//dtd html 2.0 level 2//",
    "-//ietf//dtd html 2.0 strict level 1//",
    "-//ietf//dtd html 2.0 strict level 2//",
    "-//ietf//dtd html 2.0 strict//",
    "-//ietf//dtd html 2.0//",
    "-//ietf//dtd html 2.1e//",
    "-//ietf//dtd html 3.0//",
    "-//ietf//dtd html 3.2 final//",
    "-//ietf//dtd html 3.2//",
    "-//ietf//dtd html 3//",
    "-//ietf//dtd html level 0//",
    "-//ietf//dtd html level 1//",
    "-//ietf//dtd html level 2//",
    "-//ietf//dtd html level 3//",
    "-//ietf//dtd html strict level 0//",
    "-//ietf//dtd html strict level 1//",
    "-//ietf//dtd html strict level 2//",
    "-//ietf//dtd html strict level 3//",
    "-//ietf//dtd html strict//",
    "-//ietf//dtd html//",
    "-//metrius//dtd metrius presentational//",
    "-//microsoft//dtd internet explorer 2.0 html strict//",
    "-//microsoft//dtd internet explorer 2.0 html//",
    "-//microsoft//dtd internet explorer 2.0 tables//",
    "-//microsoft//dtd internet explorer 3.0 html strict//",
    "-//microsoft//dtd internet explorer 3.0 html//",
    "-//microsoft//dtd internet explorer 3.0 tables//",
    "-//netscape comm. corp.//dtd html//",
    "-//netscape comm. corp.//dtd strict html//",
    "-//o'reilly and associates//dtd html 2.0//",
    "-//o'reilly and associates//dtd html extended 1.0//",
    "-//o'reilly and associates//dtd html extended relaxed 1.0//",
    "-//sq//dtd html 2.0 hotmetal + extensions//",
    "-//softquad software//dtd hotmetal pro 6.0::19990601::extensions to html 4.0//",
    "-//softquad//dtd hotmetal pro 4.0::19971010::extensions to html 4.0//",
    "-//spyglass//dtd html 2.0 extended//",
    "-//sun microsystems corp.//dtd hotjava html//",
    "-//sun microsystems corp.//dtd hotjava strict html//",
    "-//w3c//dtd html 3 1995-03-24//",
    "-//w3c//dtd html 3.2 draft//",
    "-//w3c//dtd html 3.2 final//",
    "-//w3c//dtd html 3.2//",
    "-//w3c//dtd html 3.2s draft//",
    "-//w3c//dtd html 4.0 frameset//",
    "-//w3c//dtd html 4.0 transitional//",
    "-//w3c//dtd html experimental 19960712//",
    "-//w3c//dtd html experimental 970421//",
    "-//w3c//dtd w3 html//",
    "-//w3o//dtd w3 html 3.0//",
    "-//webtechs//dtd mozilla html 2.0//",
    "-//webtechs//dtd mozilla html//",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Quirks {
    No,
    Limited,
    Full,
}

/// Which rendering mode a DOCTYPE token selects.
fn doctype_quirks(d: &Doctype) -> Quirks {
    let public = d.public_id.as_deref().map(str::to_ascii_lowercase);
    let system = d.system_id.as_deref().map(str::to_ascii_lowercase);
    let public_str = public.as_deref().unwrap_or("");
    let system_missing_or_empty = system.as_deref().unwrap_or("").is_empty();
    let html401 = public_str.starts_with("-//w3c//dtd html 4.01 frameset//")
        || public_str.starts_with("-//w3c//dtd html 4.01 transitional//");
    if d.force_quirks
        || d.name.as_deref() != Some("html")
        || matches!(public_str, "-//w3o//dtd w3 html strict 3.0//en//" | "-/w3c/dtd html 4.0 transitional/en" | "html")
        || system.as_deref() == Some("http://www.ibm.com/data/dtd/v11/ibmxhtml1-transitional.dtd")
        || QUIRKY_PUBLIC_PREFIXES.iter().any(|p| public_str.starts_with(p))
        || (system_missing_or_empty && html401)
    {
        return Quirks::Full;
    }
    if public_str.starts_with("-//w3c//dtd xhtml 1.0 frameset//")
        || public_str.starts_with("-//w3c//dtd xhtml 1.0 transitional//")
        || (!system_missing_or_empty && html401)
    {
        return Quirks::Limited;
    }
    Quirks::No
}

pub struct TreeBuilder {
    doc: Document,
    scripting: bool,
    iframe_srcdoc: bool,
    mode: Mode,
    original_mode: Mode,
    template_modes: Vec<Mode>,
    open: Vec<NodeId>,
    formatting: Vec<Formatting>,
    head: Option<NodeId>,
    form: Option<NodeId>,
    /// The fragment case: a detached copy of the context element.
    context: Option<NodeId>,
    frameset_ok: bool,
    foster_parenting: bool,
    ignore_next_newline: bool,
    pending_table_text: String,
    /// `option` and `select` elements on the stack of open elements, which
    /// have something to do when the parser is done with their children.
    watched: Vec<NodeId>,
    tokenizer_state: Option<State>,
    stopped: bool,
}

impl Default for TreeBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl TreeBuilder {
    pub fn new() -> Self {
        Self::with_options(&ParseOptions::default())
    }

    pub fn with_options(options: &ParseOptions) -> Self {
        let mut doc = Document::new();
        doc.scripting = options.scripting;
        TreeBuilder {
            doc,
            scripting: options.scripting,
            iframe_srcdoc: options.iframe_srcdoc,
            mode: Mode::Initial,
            original_mode: Mode::Initial,
            template_modes: Vec::new(),
            open: Vec::new(),
            formatting: Vec::new(),
            head: None,
            form: None,
            context: None,
            frameset_ok: true,
            foster_parenting: false,
            ignore_next_newline: false,
            pending_table_text: String::new(),
            watched: Vec::new(),
            tokenizer_state: None,
            stopped: false,
        }
    }

    /// Parse a complete document.
    pub fn parse(mut self, html: &str) -> Document {
        self.doc.nodes.reserve((html.len() / 16).min(65_536));
        let mut tokenizer = Tokenizer::new(html);
        self.run(&mut tokenizer);
        self.doc
    }

    /// The HTML fragment parsing algorithm, spec section 13.4. The nodes that
    /// result are the children of the returned document's root.
    pub fn parse_fragment(mut self, html: &str, context: &FragmentContext) -> Document {
        self.doc.nodes.reserve((html.len() / 16).min(65_536));
        self.doc.quirks_mode = context.quirks_mode;
        self.doc.limited_quirks_mode = context.limited_quirks_mode && !context.quirks_mode;

        let mut tokenizer = Tokenizer::new(html);
        let element = context.element;
        if element.namespace == Namespace::Html {
            let state = match element.name.as_str() {
                "title" | "textarea" => State::Rcdata,
                "style" | "xmp" | "iframe" | "noembed" | "noframes" => State::Rawtext,
                "script" => State::ScriptData,
                "noscript" if self.scripting => State::Rawtext,
                "plaintext" => State::Plaintext,
                _ => State::Data,
            };
            tokenizer.set_state(state);
            // There is no start tag, so no end tag is "appropriate" and the
            // raw text states run to the end of the input.
        }

        let context_node = self.doc.create(NodeData::Element(element.clone()));
        self.context = Some(context_node);
        let root = self.doc.create(NodeData::Element(ElementData::new("html", Namespace::Html)));
        self.doc.append(Document::ROOT, root);
        self.open.push(root);
        if element.is_html("template") {
            self.template_modes.push(Mode::InTemplate);
        }
        self.reset_insertion_mode();
        if context.in_form {
            // Only whether the pointer is set matters, unless the context
            // element is itself the form.
            self.form = Some(if element.is_html("form") {
                context_node
            } else {
                self.doc.create(NodeData::Element(ElementData::new("form", Namespace::Html)))
            });
        }

        self.run(&mut tokenizer);

        // Hand back the children of the root element, not the element.
        let children = std::mem::take(&mut self.doc.nodes[root].children);
        self.doc.detach(root);
        for child in children {
            self.doc.nodes[child].parent = None;
            self.doc.append(Document::ROOT, child);
        }
        self.doc
    }

    fn run(&mut self, tokenizer: &mut Tokenizer<'_>) {
        while !self.stopped {
            let allow_cdata = self
                .adjusted_current()
                .is_some_and(|n| self.doc.element(n).is_some_and(|e| e.namespace != Namespace::Html));
            tokenizer.set_allow_cdata(allow_cdata);
            let token = tokenizer.next_token();
            let eof = token == Token::Eof;
            if let Some(tag) = self.process_owned(token) {
                tokenizer.recycle_tag(tag);
            }
            if let Some(state) = self.tokenizer_state.take() {
                tokenizer.set_state(state);
            }
            if eof {
                break;
            }
        }
        // "Stop parsing" pops everything that is still open.
        self.open.clear();
        self.finish_closed_elements();
    }

    // ----- The tree construction dispatcher ----------------------------------------------

    fn process_owned(&mut self, token: Token) -> Option<Tag> {
        let ignore_newline = std::mem::take(&mut self.ignore_next_newline);
        let mut recycled = None;
        match token {
            Token::Text(text) => {
                if ignore_newline && text.starts_with('\n') {
                    self.process_text(&text[1..]);
                } else {
                    self.process_text_owned(text);
                }
            }
            Token::Doctype(ref d) => self.dispatch(Tok::Doctype(d)),
            Token::StartTag(t) => {
                self.dispatch(Tok::Start(&t));
                recycled = Some(t);
            }
            Token::EndTag(t) => {
                self.dispatch(Tok::End(&t));
                recycled = Some(t);
            }
            Token::Comment(ref c) => self.dispatch(Tok::Comment(c)),
            Token::ProcessingInstruction { ref target, ref data } => self.dispatch(Tok::Pi(target, data)),
            Token::Eof => self.dispatch(Tok::Eof),
        }
        if !self.watched.is_empty() {
            self.finish_closed_elements();
        }
        recycled
    }

    /// Owned-string fast path for [`TreeBuilder::process_text`], moving `text`
    /// directly into the created `NodeData::Text` without copying.
    fn process_text_owned(&mut self, text: String) {
        if text.is_empty() {
            return;
        }
        if !text.as_bytes().contains(&0) {
            let has_text = if self.frameset_ok {
                text.bytes().any(|b| !matches!(b, b'\t' | b'\n' | 0x0C | b'\r' | b' '))
            } else {
                false
            };
            if !self.uses_html_rules(Tok::Chars(&text)) {
                self.insert_text_owned(text);
                self.frameset_ok &= !has_text;
                return;
            }
            match self.mode {
                Mode::Text => return self.insert_text_owned(text),
                Mode::InBody | Mode::InCell | Mode::InCaption => {
                    self.reconstruct_formatting();
                    self.insert_text_owned(text);
                    self.frameset_ok &= !has_text;
                    return;
                }
                _ => {}
            }
        }
        self.process_text(&text);
    }

    /// Character tokens. The rules often tell whitespace, U+0000 and other
    /// characters apart, so the text is cut into runs of one kind each.
    fn process_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        // The common case needs no cutting up: in these modes whitespace and
        // other characters are inserted the same way.
        if !text.contains('\0') {
            let has_text = !text.chars().all(is_whitespace_char);
            if !self.uses_html_rules(Tok::Chars(text)) {
                self.insert_text(text);
                self.frameset_ok &= !has_text;
                return;
            }
            match self.mode {
                Mode::Text => return self.insert_text(text),
                Mode::InBody | Mode::InCell | Mode::InCaption => {
                    self.reconstruct_formatting();
                    self.insert_text(text);
                    self.frameset_ok &= !has_text;
                    return;
                }
                _ => {}
            }
        }
        let mut rest = text;
        while let Some(first) = rest.chars().next() {
            let (run, tok) = if first == '\0' {
                (1, Tok::Null)
            } else if is_whitespace_char(first) {
                let end = rest.find(|c: char| !is_whitespace_char(c)).unwrap_or(rest.len());
                (end, Tok::Space(&rest[..end]))
            } else {
                let end = rest.find(|c: char| c == '\0' || is_whitespace_char(c)).unwrap_or(rest.len());
                (end, Tok::Chars(&rest[..end]))
            };
            self.dispatch(tok);
            rest = &rest[run..];
        }
    }

    /// Whether the token goes to the insertion mode rules ("HTML content")
    /// rather than the rules for foreign content.
    fn uses_html_rules(&self, t: Tok) -> bool {
        let Some(node) = self.adjusted_current() else {
            return true;
        };
        let Some(e) = self.doc.element(node) else {
            return true;
        };
        if e.namespace == Namespace::Html {
            return true;
        }
        let is_chars = matches!(t, Tok::Space(_) | Tok::Null | Tok::Chars(_));
        if self.is_mathml_text_integration_point(node) {
            if let Tok::Start(tag) = t
                && tag.name != "mglyph"
                && tag.name != "malignmark"
            {
                return true;
            }
            if is_chars {
                return true;
            }
        }
        if e.namespace == Namespace::MathMl
            && e.name == "annotation-xml"
            && let Tok::Start(tag) = t
            && tag.name == "svg"
        {
            return true;
        }
        if self.is_html_integration_point(node) && (is_chars || matches!(t, Tok::Start(_))) {
            return true;
        }
        matches!(t, Tok::Eof)
    }

    fn dispatch(&mut self, t: Tok) {
        // Every "reprocess" comes with a change of insertion mode or a pop of
        // the stack, so this ends; the counter is a guard against bugs only.
        for _ in 0..10_000 {
            let flow = if self.uses_html_rules(t) { self.html_rules(t) } else { self.foreign_rules(t) };
            if flow == Done || self.stopped {
                return;
            }
        }
    }

    /// The rules of the current insertion mode.
    fn html_rules(&mut self, t: Tok) -> Flow {
        match self.mode {
            Mode::Initial => self.initial(t),
            Mode::BeforeHtml => self.before_html(t),
            Mode::BeforeHead => self.before_head(t),
            Mode::InHead => self.in_head(t),
            Mode::InHeadNoscript => self.in_head_noscript(t),
            Mode::AfterHead => self.after_head(t),
            Mode::InBody => self.in_body(t),
            Mode::Text => self.text(t),
            Mode::InTable => self.in_table(t),
            Mode::InTableText => self.in_table_text(t),
            Mode::InCaption => self.in_caption(t),
            Mode::InColumnGroup => self.in_column_group(t),
            Mode::InTableBody => self.in_table_body(t),
            Mode::InRow => self.in_row(t),
            Mode::InCell => self.in_cell(t),
            Mode::InTemplate => self.in_template(t),
            Mode::AfterBody => self.after_body(t),
            Mode::InFrameset => self.in_frameset(t),
            Mode::AfterFrameset => self.after_frameset(t),
            Mode::AfterAfterBody => self.after_after_body(t),
            Mode::AfterAfterFrameset => self.after_after_frameset(t),
        }
    }

    // ----- Helpers: the stack of open elements -------------------------------------------

    fn current(&self) -> Option<NodeId> {
        self.open.last().copied()
    }

    /// The context element while only the root is open (fragment case),
    /// otherwise the current node.
    fn adjusted_current(&self) -> Option<NodeId> {
        match self.context {
            Some(context) if self.open.len() == 1 => Some(context),
            _ => self.current(),
        }
    }

    fn is_html(&self, id: NodeId, name: &str) -> bool {
        self.doc.element(id).is_some_and(|e| e.is_html(name))
    }

    fn is_html_any(&self, id: NodeId, names: &[&str]) -> bool {
        self.doc.element(id).is_some_and(|e| e.namespace == Namespace::Html && names.contains(&e.name.as_str()))
    }

    fn current_is(&self, name: &str) -> bool {
        self.current().is_some_and(|c| self.is_html(c, name))
    }

    fn current_is_any(&self, names: &[&str]) -> bool {
        self.current().is_some_and(|c| self.is_html_any(c, names))
    }

    fn is_mathml_text_integration_point(&self, id: NodeId) -> bool {
        self.doc.element(id).is_some_and(|e| {
            e.namespace == Namespace::MathMl && matches!(e.name.as_str(), "mi" | "mo" | "mn" | "ms" | "mtext")
        })
    }

    fn is_html_integration_point(&self, id: NodeId) -> bool {
        let Some(e) = self.doc.element(id) else {
            return false;
        };
        match e.namespace {
            Namespace::MathMl => {
                e.name == "annotation-xml"
                    && e.attr("encoding").is_some_and(|v| {
                        v.eq_ignore_ascii_case("text/html") || v.eq_ignore_ascii_case("application/xhtml+xml")
                    })
            }
            Namespace::Svg => matches!(e.name.as_str(), "foreignObject" | "desc" | "title"),
            Namespace::Html | Namespace::Other => false,
        }
    }

    fn is_special(&self, id: NodeId) -> bool {
        let Some(e) = self.doc.element(id) else {
            return false;
        };
        match e.namespace {
            Namespace::Html => is_special_html(&e.name),
            Namespace::MathMl => matches!(e.name.as_str(), "mi" | "mo" | "mn" | "ms" | "mtext" | "annotation-xml"),
            Namespace::Svg => matches!(e.name.as_str(), "foreignObject" | "desc" | "title"),
            Namespace::Other => false,
        }
    }

    /// "Has an element in a specific scope": walk down from the current node
    /// until `target` matches or a scope boundary is hit.
    fn has_in_scope(&self, target: impl Fn(NodeId, &ElementData) -> bool, scope: Scope) -> bool {
        for &id in self.open.iter().rev() {
            let Some(e) = self.doc.element(id) else {
                continue;
            };
            if target(id, e) {
                return true;
            }
            let name = e.name.as_str();
            let boundary = match (scope, e.namespace) {
                (Scope::Table, Namespace::Html) => matches!(name, "html" | "table" | "template"),
                (Scope::Table, _) => false,
                (_, Namespace::Html) => {
                    matches!(
                        name,
                        "applet"
                            | "caption"
                            | "html"
                            | "table"
                            | "td"
                            | "th"
                            | "marquee"
                            | "object"
                            | "select"
                            | "template"
                    ) || (scope == Scope::ListItem && matches!(name, "ol" | "ul"))
                        || (scope == Scope::Button && name == "button")
                }
                (_, Namespace::MathMl) => {
                    matches!(name, "mi" | "mo" | "mn" | "ms" | "mtext" | "annotation-xml")
                }
                (_, Namespace::Svg) => matches!(name, "foreignObject" | "desc" | "title"),
                (_, Namespace::Other) => false,
            };
            if boundary {
                return false;
            }
        }
        false
    }

    fn in_scope(&self, name: &str, scope: Scope) -> bool {
        self.has_in_scope(|_, e| e.is_html(name), scope)
    }

    fn in_scope_any(&self, names: &[&str], scope: Scope) -> bool {
        self.has_in_scope(|_, e| e.namespace == Namespace::Html && names.contains(&e.name.as_str()), scope)
    }

    fn pop(&mut self) -> Option<NodeId> {
        self.open.pop()
    }

    /// Pop elements until an HTML element with this name has been popped.
    fn pop_until(&mut self, name: &str) {
        while let Some(id) = self.pop() {
            if self.is_html(id, name) {
                break;
            }
        }
    }

    fn pop_until_any(&mut self, names: &[&str]) {
        while let Some(id) = self.pop() {
            if self.is_html_any(id, names) {
                break;
            }
        }
    }

    /// Pop the current node unless it is the root element, which stays on the
    /// stack until the parser finishes.
    fn pop_not_root(&mut self) {
        if self.open.len() > 1 {
            self.open.pop();
        }
    }

    fn generate_implied_end_tags(&mut self, except: Option<&str>) {
        while let Some(c) = self.current() {
            let implied = self.doc.element(c).is_some_and(|e| {
                e.namespace == Namespace::Html && is_implied_end(&e.name) && Some(e.name.as_str()) != except
            });
            if !implied {
                break;
            }
            self.pop();
        }
    }

    fn generate_all_implied_end_tags_thoroughly(&mut self) {
        while let Some(c) = self.current() {
            let implied = self.doc.element(c).is_some_and(|e| {
                e.namespace == Namespace::Html
                    && (is_implied_end(&e.name)
                        || matches!(
                            e.name.as_str(),
                            "caption" | "colgroup" | "tbody" | "td" | "tfoot" | "th" | "thead" | "tr"
                        ))
            });
            if !implied {
                break;
            }
            self.pop();
        }
    }

    fn close_p_element(&mut self) {
        self.generate_implied_end_tags(Some("p"));
        self.pop_until("p");
    }

    fn close_p_if_in_button_scope(&mut self) {
        if self.in_scope("p", Scope::Button) {
            self.close_p_element();
        }
    }

    /// "Clear the stack back to a table / table body / table row context."
    fn clear_stack_back_to(&mut self, names: &[&str]) {
        while self.open.len() > 1 && !self.current_is_any(names) {
            self.pop();
        }
    }

    fn remove_from_stack(&mut self, id: NodeId) {
        if let Some(index) = self.open.iter().rposition(|&n| n == id) {
            self.open.remove(index);
        }
    }

    fn has_template_on_stack(&self) -> bool {
        self.open.iter().any(|&n| self.is_html(n, "template"))
    }

    fn parsing_template_contents(&self) -> bool {
        self.has_template_on_stack() || self.context.is_some_and(|c| self.is_html(c, "template"))
    }

    // ----- Helpers: inserting nodes ------------------------------------------------------

    /// "The appropriate place for inserting a node": (parent, insert-before
    /// sibling).
    fn insertion_place(&self, override_target: Option<NodeId>) -> (NodeId, Option<NodeId>) {
        let mut target = override_target.or(self.current()).unwrap_or(Document::ROOT);
        let mut before = None;
        if self.foster_parenting && self.is_html_any(target, &["table", "tbody", "tfoot", "thead", "tr"]) {
            // Foster parenting: misnested content in a table goes before it.
            match self.open.iter().rposition(|&n| self.is_html_any(n, &["template", "table"])) {
                None => return (self.open.first().copied().unwrap_or(Document::ROOT), None),
                Some(pos) => {
                    let last = self.open[pos];
                    if self.is_html(last, "template") {
                        target = last;
                    } else if let Some(parent) = self.doc.parent(last) {
                        target = parent;
                        before = Some(last);
                    } else {
                        target = self.open[pos.saturating_sub(1)];
                    }
                }
            }
        }
        // Inserting "into a template" means into its contents (HTML §13.2.6.1
        // step 3), even when foster parenting chose a position before a table
        // whose parent is a <template> element.
        if let Some(contents) = self.doc.template_contents(target) {
            return (contents, None);
        }
        (target, before)
    }

    fn place(&mut self, node: NodeId, (parent, before): (NodeId, Option<NodeId>)) {
        // A Document has at most one element child; later ones are dropped.
        if matches!(self.doc.node(parent).data, NodeData::Document)
            && self.doc.element(node).is_some()
            && self.doc.children(parent).iter().any(|&c| self.doc.element(c).is_some())
        {
            return;
        }
        // Host-including cycle guard: if `node` is an inclusive ancestor of
        // `parent` (including via shadow roots or template contents), drop it.
        if self.doc.is_inclusive_ancestor(node, parent) {
            return;
        }
        match before {
            Some(b) => self.doc.insert_before_node(parent, node, b),
            None => self.doc.append(parent, node),
        }
    }

    /// "Create an element for a token", with the attribute and tag name
    /// fix-ups for foreign content.
    fn create_element(&mut self, tag: &Tag, namespace: Namespace) -> NodeId {
        let mut name = tag.name.clone();
        let mut attrs = tag.attrs.clone();
        match namespace {
            Namespace::Html | Namespace::Other => {}
            Namespace::MathMl => {
                // "Adjust MathML attributes."
                for a in &mut attrs {
                    if a.name == "definitionurl" {
                        a.name = "definitionURL".to_string();
                    }
                }
            }
            Namespace::Svg => {
                if let Ok(i) = SVG_TAG_NAMES.binary_search_by(|(lower, _)| lower.cmp(&name.as_str())) {
                    name = SVG_TAG_NAMES[i].1.to_string();
                }
                // "Adjust SVG attributes."
                for a in &mut attrs {
                    if let Ok(i) = SVG_ATTR_NAMES.binary_search_by(|(lower, _)| lower.cmp(&a.name.as_str())) {
                        a.name = SVG_ATTR_NAMES[i].1.to_string();
                    }
                }
            }
        }
        // "Adjust foreign attributes": they keep their qualified name and
        // get the namespace of their prefix.
        if namespace != Namespace::Html {
            for a in &mut attrs {
                if let Some((prefix, _)) = crate::dom::foreign_attribute(&a.name) {
                    a.ns = Some(crate::dom::prefix_namespace(prefix).to_string());
                }
            }
        }
        self.doc.create(NodeData::Element(ElementData { name, namespace, attrs }))
    }

    /// "Insert a foreign element": create it, insert it at the appropriate
    /// place and push it onto the stack of open elements.
    fn insert_element_ns(&mut self, tag: &Tag, namespace: Namespace) -> NodeId {
        if self.open.len() >= MAX_DEPTH {
            self.pop();
        }
        let place = self.insertion_place(None);
        let id = self.create_element(tag, namespace);
        self.place(id, place);
        self.open.push(id);
        if namespace == Namespace::Html && matches!(tag.name.as_str(), "option" | "select") {
            self.watched.push(id);
        }
        id
    }

    fn insert_element(&mut self, tag: &Tag) -> NodeId {
        self.insert_element_ns(tag, Namespace::Html)
    }

    /// Insert and immediately pop: void elements like `<br>` and `<img>`.
    fn insert_void(&mut self, tag: &Tag) {
        self.insert_element(tag);
        self.pop();
    }

    fn insert_text(&mut self, text: &str) {
        let (parent, before) = self.insertion_place(None);
        if matches!(self.doc.node(parent).data, NodeData::Document) {
            return; // a Document cannot hold text
        }
        self.doc.insert_text(parent, before, text);
    }

    fn insert_text_owned(&mut self, text: String) {
        let (parent, before) = self.insertion_place(None);
        if matches!(self.doc.node(parent).data, NodeData::Document) {
            return; // a Document cannot hold text
        }
        self.doc.insert_text_owned(parent, before, text);
    }

    fn insert_comment(&mut self, text: &str) {
        let place = self.insertion_place(None);
        let id = self.doc.create(NodeData::Comment(text.to_string()));
        self.place(id, place);
    }

    fn insert_comment_in(&mut self, text: &str, parent: NodeId) {
        let id = self.doc.create(NodeData::Comment(text.to_string()));
        self.doc.append(parent, id);
    }

    fn insert_pi(&mut self, target: &str, data: &str) {
        let place = self.insertion_place(None);
        let id =
            self.doc.create(NodeData::ProcessingInstruction { target: target.to_string(), data: data.to_string() });
        self.place(id, place);
    }

    fn insert_pi_in(&mut self, target: &str, data: &str, parent: NodeId) {
        let id =
            self.doc.create(NodeData::ProcessingInstruction { target: target.to_string(), data: data.to_string() });
        self.doc.append(parent, id);
    }

    /// Comments and processing instructions that are inserted at the
    /// appropriate place in most modes. Returns false for other tokens.
    fn insert_comment_or_pi(&mut self, t: Tok) -> bool {
        match t {
            Tok::Comment(c) => self.insert_comment(c),
            Tok::Pi(target, data) => self.insert_pi(target, data),
            _ => return false,
        }
        true
    }

    /// The same, for the modes that put them in a fixed parent.
    fn insert_comment_or_pi_in(&mut self, t: Tok, parent: NodeId) -> bool {
        match t {
            Tok::Comment(c) => self.insert_comment_in(c, parent),
            Tok::Pi(target, data) => self.insert_pi_in(target, data, parent),
            _ => return false,
        }
        true
    }

    /// The root `html` element (the first on the stack), or the document
    /// before there is one.
    fn root_element(&self) -> NodeId {
        self.open.first().copied().unwrap_or(Document::ROOT)
    }

    /// The generic raw text / RCDATA element parsing algorithms (13.2.6.2).
    fn parse_text_element(&mut self, tag: &Tag, state: State) {
        self.insert_element(tag);
        self.tokenizer_state = Some(state);
        self.original_mode = self.mode;
        self.mode = Mode::Text;
    }

    /// Add the attributes of a stray `<html>` or `<body>` tag to the existing
    /// element, unless it already has them.
    fn merge_attributes(&mut self, id: NodeId, tag: &Tag) {
        if let Some(e) = self.doc.element_mut(id) {
            for a in &tag.attrs {
                if e.attr(&a.name).is_none() {
                    e.attrs.push(a.clone());
                }
            }
        }
    }

    // ----- Helpers: <selectedcontent> ----------------------------------------------------

    /// "Finish parsing the children of an element" for the elements that
    /// left the stack of open elements while the last token was processed.
    /// Only `option` and `select` have such steps here: they copy the chosen
    /// option into the select's `<selectedcontent>` elements (the option and
    /// select "HTML element children parsed steps").
    fn finish_closed_elements(&mut self) {
        let mut closed = Vec::new();
        let open = &self.open;
        self.watched.retain(|id| {
            let still_open = open.contains(id);
            if !still_open {
                closed.push(*id);
            }
            still_open
        });
        // Innermost first, the order in which they are popped.
        for id in closed.into_iter().rev() {
            if self.is_html(id, "option") {
                let Some(select) = self.nearest_ancestor_select(id) else {
                    continue;
                };
                if self.doc.attribute(select, "multiple").is_none() && self.selected_option(select) == Some(id) {
                    for target in self.selectedcontent_elements(select) {
                        self.clone_option_children(id, target, true);
                    }
                }
            } else if self.doc.attribute(id, "multiple").is_some() {
                // With `multiple`, every option is copied, as an option.
                let options = self.option_list(id);
                for target in self.selectedcontent_elements(id) {
                    self.doc.remove_children(target);
                    for &option in &options {
                        let copy = self.doc.clone_node(option, false);
                        self.clone_option_children(option, copy, false);
                        self.doc.append(target, copy);
                    }
                }
            }
        }
    }

    /// "Get the nearest ancestor select" of an option.
    fn nearest_ancestor_select(&self, id: NodeId) -> Option<NodeId> {
        let mut seen_optgroup = false;
        let mut current = self.doc.parent(id);
        while let Some(ancestor) = current {
            if let Some(e) = self.doc.element(ancestor).filter(|e| e.namespace == Namespace::Html) {
                match e.name.as_str() {
                    "datalist" | "hr" | "option" | "selectedcontent" => return None,
                    "optgroup" if seen_optgroup => return None,
                    "optgroup" => seen_optgroup = true,
                    "select" => return Some(ancestor),
                    _ => {}
                }
            }
            current = self.doc.parent(ancestor);
        }
        None
    }

    /// A select's "list of options", in tree order.
    fn option_list(&self, select: NodeId) -> Vec<NodeId> {
        self.doc
            .descendants(select)
            .filter(|&n| self.is_html(n, "option") && self.nearest_ancestor_select(n) == Some(select))
            .collect()
    }

    /// The option a single-choice select shows: what the "selectedness
    /// setting algorithm" arrives at for freshly parsed options. That is the
    /// last one with a `selected` attribute, else the first that is not
    /// disabled (for a drop-down, not a list box).
    fn selected_option(&self, select: NodeId) -> Option<NodeId> {
        let options = self.option_list(select);
        if let Some(&last) = options.iter().rev().find(|&&o| self.doc.attribute(o, "selected").is_some()) {
            return Some(last);
        }
        let display_size = self.doc.attribute(select, "size").and_then(|v| v.trim().parse::<u32>().ok()).unwrap_or(1);
        if display_size > 1 {
            return None;
        }
        options.into_iter().find(|&o| self.doc.attribute(o, "disabled").is_none())
    }

    /// The select's descendant `<selectedcontent>` elements that are not
    /// "disabled" (nested in an option, another selectedcontent or select).
    fn selectedcontent_elements(&self, select: NodeId) -> Vec<NodeId> {
        self.doc
            .descendants(select)
            .filter(|&n| self.is_html(n, "selectedcontent"))
            .filter(|&n| {
                let mut current = self.doc.parent(n);
                while let Some(ancestor) = current {
                    if ancestor == select {
                        return true;
                    }
                    if self.is_html_any(ancestor, &["select", "option", "selectedcontent"]) {
                        return false;
                    }
                    current = self.doc.parent(ancestor);
                }
                false
            })
            .collect()
    }

    /// "Clone an option's children" into `target`, optionally replacing what
    /// is there. Scripts and embedded content are not copied.
    fn clone_option_children(&mut self, option: NodeId, target: NodeId, replace: bool) {
        let excluded = |data: &NodeData| match data {
            NodeData::Element(e) => match e.namespace {
                Namespace::Html => matches!(e.name.as_str(), "script" | "frame" | "iframe" | "embed" | "object"),
                Namespace::Svg => e.name == "script",
                Namespace::MathMl | Namespace::Other => false,
            },
            _ => false,
        };
        if replace {
            self.doc.remove_children(target);
        }
        let children = self.doc.children(option).to_vec();
        for child in children {
            if !excluded(&self.doc.node(child).data) {
                let copy = self.doc.clone_filtered(child, true, &excluded);
                self.doc.append(target, copy);
            }
        }
    }

    // ----- Helpers: the list of active formatting elements ----------------------------

    fn formatting_position(&self, id: NodeId) -> Option<usize> {
        self.formatting.iter().rposition(|f| matches!(f, Formatting::Element(n, _) if *n == id))
    }

    /// Push onto the list of active formatting elements, with the "Noah's Ark
    /// clause": at most three identical elements after the last marker.
    fn push_formatting(&mut self, id: NodeId, tag: &Tag) {
        let same = |other: &Tag| {
            other.name == tag.name
                && other.attrs.len() == tag.attrs.len()
                && other.attrs.iter().all(|a| tag.attrs.iter().any(|b| a == b))
        };
        let mut matches = Vec::new();
        for (i, entry) in self.formatting.iter().enumerate().rev() {
            match entry {
                Formatting::Marker => break,
                Formatting::Element(_, other) if same(other) => matches.push(i),
                Formatting::Element(..) => {}
            }
        }
        if matches.len() >= 3 {
            // The earliest one is the last found walking backwards.
            self.formatting.remove(matches[matches.len() - 1]);
        }
        self.formatting.push(Formatting::Element(id, tag.clone()));
    }

    fn reconstruct_formatting(&mut self) {
        let is_open = |this: &Self, entry: &Formatting| match entry {
            Formatting::Marker => true,
            Formatting::Element(id, _) => this.open.contains(id),
        };
        match self.formatting.last() {
            None => return,
            Some(entry) if is_open(self, entry) => return,
            Some(_) => {}
        }
        // Rewind to just after the last marker or open element...
        let mut index = self.formatting.len() - 1;
        while index > 0 && !is_open(self, &self.formatting[index - 1]) {
            index -= 1;
        }
        // ...and reopen everything from there.
        while index < self.formatting.len() {
            let Formatting::Element(_, tag) = self.formatting[index].clone() else {
                break;
            };
            let id = self.insert_element(&tag);
            self.formatting[index] = Formatting::Element(id, tag);
            index += 1;
        }
    }

    fn clear_formatting_to_marker(&mut self) {
        while let Some(entry) = self.formatting.pop() {
            if matches!(entry, Formatting::Marker) {
                break;
            }
        }
    }

    /// The last formatting element with this name after the last marker.
    fn formatting_element_named(&self, name: &str) -> Option<(usize, NodeId)> {
        for (i, entry) in self.formatting.iter().enumerate().rev() {
            match entry {
                Formatting::Marker => return None,
                Formatting::Element(id, _) if self.is_html(*id, name) => return Some((i, *id)),
                Formatting::Element(..) => {}
            }
        }
        None
    }

    /// The adoption agency algorithm: what makes `<b><p></b></p>` work.
    fn adoption_agency(&mut self, token: &Tag) {
        let subject = token.name.as_str();
        if let Some(current) = self.current()
            && self.is_html(current, subject)
            && self.formatting_position(current).is_none()
        {
            self.pop();
            return;
        }
        for _ in 0..8 {
            let Some((formatting_index, formatting_element)) = self.formatting_element_named(subject) else {
                self.any_other_end_tag(token);
                return;
            };
            let Some(stack_index) = self.open.iter().rposition(|&n| n == formatting_element) else {
                self.formatting.remove(formatting_index);
                return;
            };
            if !self.has_in_scope(|id, _| id == formatting_element, Scope::Default) {
                return;
            }
            // The furthest block: the topmost special element below the
            // formatting element in the stack.
            let furthest = (stack_index + 1..self.open.len()).find(|&i| self.is_special(self.open[i]));
            let Some(furthest_index) = furthest else {
                self.open.truncate(stack_index);
                self.formatting.remove(formatting_index);
                return;
            };
            if stack_index == 0 {
                return; // cannot happen: the root element is not a formatting element
            }
            let furthest_block = self.open[furthest_index];
            let common_ancestor = self.open[stack_index - 1];
            // The bookmark: where in the list the replacement will go.
            let mut bookmark = formatting_index;
            let mut node_index = furthest_index;
            let mut last_node = furthest_block;
            let mut inner_loop_counter = 0;
            loop {
                inner_loop_counter += 1;
                // "The element immediately above node in the stack", also
                // when node itself has just been removed from it.
                node_index -= 1;
                let node = self.open[node_index];
                if node == formatting_element {
                    break;
                }
                let mut position = self.formatting_position(node);
                if inner_loop_counter > 3
                    && let Some(p) = position.take()
                {
                    self.formatting.remove(p);
                    if p < bookmark {
                        bookmark -= 1;
                    }
                }
                let Some(position) = position else {
                    self.open.remove(node_index);
                    continue;
                };
                // Replace node by a fresh element for the same token.
                let Formatting::Element(_, tag) = self.formatting[position].clone() else {
                    continue;
                };
                let replacement = self.create_element(&tag, Namespace::Html);
                self.formatting[position] = Formatting::Element(replacement, tag);
                self.open[node_index] = replacement;
                if last_node == furthest_block {
                    bookmark = position + 1;
                }
                self.doc.append(replacement, last_node);
                last_node = replacement;
            }
            // Put what was collected where the formatting element's parent is.
            let place = self.insertion_place(Some(common_ancestor));
            self.doc.detach(last_node);
            self.place(last_node, place);

            // A new element for the formatting element's token takes over the
            // furthest block's children and becomes its only child.
            let Formatting::Element(_, tag) = self.formatting[formatting_index_of(self, formatting_element)].clone()
            else {
                return;
            };
            let new_element = self.create_element(&tag, Namespace::Html);
            for child in std::mem::take(&mut self.doc.nodes[furthest_block].children) {
                self.doc.nodes[child].parent = None;
                self.doc.append(new_element, child);
            }
            self.doc.append(furthest_block, new_element);

            let old_position = formatting_index_of(self, formatting_element);
            self.formatting.remove(old_position);
            if old_position < bookmark {
                bookmark -= 1;
            }
            let bookmark = bookmark.min(self.formatting.len());
            self.formatting.insert(bookmark, Formatting::Element(new_element, tag));

            self.remove_from_stack(formatting_element);
            match self.open.iter().rposition(|&n| n == furthest_block) {
                Some(i) => self.open.insert(i + 1, new_element),
                None => self.open.push(new_element),
            }
        }

        fn formatting_index_of(this: &TreeBuilder, id: NodeId) -> usize {
            this.formatting_position(id).unwrap_or(0)
        }
    }

    /// "Any other end tag" in the "in body" insertion mode.
    fn any_other_end_tag(&mut self, tag: &Tag) {
        for i in (0..self.open.len()).rev() {
            let node = self.open[i];
            if self.is_html(node, &tag.name) {
                self.generate_implied_end_tags(Some(&tag.name));
                self.open.truncate(i.min(self.open.len()));
                return;
            }
            if self.is_special(node) {
                return;
            }
        }
    }

    // ----- Helpers: insertion modes ------------------------------------------------------

    fn reset_insertion_mode(&mut self) {
        for i in (0..self.open.len()).rev() {
            let last = i == 0;
            let node = match self.context {
                Some(context) if last => context,
                _ => self.open[i],
            };
            let Some(e) = self.doc.element(node) else {
                continue;
            };
            if e.namespace == Namespace::Html {
                let mode = match e.name.as_str() {
                    "td" | "th" if !last => Some(Mode::InCell),
                    "tr" => Some(Mode::InRow),
                    "tbody" | "thead" | "tfoot" => Some(Mode::InTableBody),
                    "caption" => Some(Mode::InCaption),
                    "colgroup" => Some(Mode::InColumnGroup),
                    "table" => Some(Mode::InTable),
                    "template" => Some(self.template_modes.last().copied().unwrap_or(Mode::InBody)),
                    "head" if !last => Some(Mode::InHead),
                    "body" => Some(Mode::InBody),
                    "frameset" => Some(Mode::InFrameset),
                    "html" => Some(if self.head.is_none() { Mode::BeforeHead } else { Mode::AfterHead }),
                    _ => None,
                };
                if let Some(mode) = mode {
                    self.mode = mode;
                    return;
                }
            }
            if last {
                break;
            }
        }
        self.mode = Mode::InBody;
    }

    fn close_cell(&mut self) {
        self.generate_implied_end_tags(None);
        self.pop_until_any(&["td", "th"]);
        self.clear_formatting_to_marker();
        self.mode = Mode::InRow;
    }

    fn stop(&mut self) -> Flow {
        self.stopped = true;
        Done
    }

    // ----- The insertion modes -----------------------------------------------------------

    /// 13.2.6.4.1 The "initial" insertion mode
    fn initial(&mut self, t: Tok) -> Flow {
        match t {
            Tok::Space(_) => return Done,
            Tok::Comment(_) | Tok::Pi(..) => {
                self.insert_comment_or_pi_in(t, Document::ROOT);
                return Done;
            }
            Tok::Doctype(d) => {
                let doctype = self.doc.create(NodeData::Doctype {
                    name: d.name.clone().unwrap_or_default(),
                    public_id: d.public_id.clone().unwrap_or_default(),
                    system_id: d.system_id.clone().unwrap_or_default(),
                });
                self.doc.append(Document::ROOT, doctype);
                if !self.iframe_srcdoc {
                    let quirks = doctype_quirks(d);
                    self.doc.quirks_mode = quirks == Quirks::Full;
                    self.doc.limited_quirks_mode = quirks == Quirks::Limited;
                }
                self.mode = Mode::BeforeHtml;
                return Done;
            }
            _ => {}
        }
        if !self.iframe_srcdoc {
            self.doc.quirks_mode = true;
        }
        self.mode = Mode::BeforeHtml;
        Reprocess
    }

    /// 13.2.6.4.2 The "before html" insertion mode
    fn before_html(&mut self, t: Tok) -> Flow {
        match t {
            Tok::Doctype(_) | Tok::Space(_) => return Done,
            Tok::Comment(_) | Tok::Pi(..) => {
                self.insert_comment_or_pi_in(t, Document::ROOT);
                return Done;
            }
            Tok::Start(tag) if tag.name == "html" => {
                let html = self.create_element(tag, Namespace::Html);
                self.place(html, (Document::ROOT, None));
                self.open.push(html);
                self.mode = Mode::BeforeHead;
                return Done;
            }
            Tok::End(tag) if !matches!(tag.name.as_str(), "head" | "body" | "html" | "br") => {
                return Done;
            }
            _ => {}
        }
        let html = self.create_element(&tag("html"), Namespace::Html);
        self.place(html, (Document::ROOT, None));
        self.open.push(html);
        self.mode = Mode::BeforeHead;
        Reprocess
    }

    /// 13.2.6.4.3 The "before head" insertion mode
    fn before_head(&mut self, t: Tok) -> Flow {
        match t {
            Tok::Space(_) | Tok::Doctype(_) => return Done,
            Tok::Comment(_) | Tok::Pi(..) => {
                self.insert_comment_or_pi(t);
                return Done;
            }
            Tok::Start(tag) if tag.name == "html" => return self.in_body(t),
            Tok::Start(tag) if tag.name == "head" => {
                self.head = Some(self.insert_element(tag));
                self.mode = Mode::InHead;
                return Done;
            }
            Tok::End(tag) if !matches!(tag.name.as_str(), "head" | "body" | "html" | "br") => {
                return Done;
            }
            _ => {}
        }
        self.head = Some(self.insert_element(&tag("head")));
        self.mode = Mode::InHead;
        Reprocess
    }

    /// 13.2.6.4.4 The "in head" insertion mode
    fn in_head(&mut self, t: Tok) -> Flow {
        match t {
            Tok::Space(s) => {
                self.insert_text(s);
                return Done;
            }
            Tok::Comment(_) | Tok::Pi(..) => {
                self.insert_comment_or_pi(t);
                return Done;
            }
            Tok::Doctype(_) => return Done,
            Tok::Start(tag) => match tag.name.as_str() {
                "html" => return self.in_body(t),
                "base" | "basefont" | "bgsound" | "link" | "meta" => {
                    // (A <meta charset> would change the encoding here; the
                    // input is already decoded text.)
                    self.insert_void(tag);
                    return Done;
                }
                "title" => {
                    self.parse_text_element(tag, State::Rcdata);
                    return Done;
                }
                "noscript" if self.scripting => {
                    self.parse_text_element(tag, State::Rawtext);
                    return Done;
                }
                "noframes" | "style" => {
                    self.parse_text_element(tag, State::Rawtext);
                    return Done;
                }
                "noscript" => {
                    self.insert_element(tag);
                    self.mode = Mode::InHeadNoscript;
                    return Done;
                }
                "script" => {
                    // Scripts are not run, so this is the raw text algorithm
                    // with a different tokenizer state.
                    self.parse_text_element(tag, State::ScriptData);
                    return Done;
                }
                "template" => {
                    self.formatting.push(Formatting::Marker);
                    self.frameset_ok = false;
                    self.mode = Mode::InTemplate;
                    self.template_modes.push(Mode::InTemplate);
                    // Declarative shadow roots are not supported: the element
                    // is always inserted as a plain template.
                    self.insert_element(tag);
                    return Done;
                }
                "head" => return Done,
                _ => {}
            },
            Tok::End(tag) => match tag.name.as_str() {
                "head" => {
                    self.pop();
                    self.mode = Mode::AfterHead;
                    return Done;
                }
                "body" | "html" | "br" => {}
                "template" => {
                    if !self.has_template_on_stack() {
                        return Done;
                    }
                    self.generate_all_implied_end_tags_thoroughly();
                    self.pop_until("template");
                    self.clear_formatting_to_marker();
                    self.template_modes.pop();
                    self.reset_insertion_mode();
                    return Done;
                }
                _ => return Done,
            },
            _ => {}
        }
        self.pop();
        self.mode = Mode::AfterHead;
        Reprocess
    }

    /// 13.2.6.4.5 The "in head noscript" insertion mode
    fn in_head_noscript(&mut self, t: Tok) -> Flow {
        match t {
            Tok::Doctype(_) => return Done,
            Tok::Start(tag) if tag.name == "html" => return self.in_body(t),
            Tok::End(tag) if tag.name == "noscript" => {
                self.pop();
                self.mode = Mode::InHead;
                return Done;
            }
            Tok::Space(_) | Tok::Comment(_) | Tok::Pi(..) => return self.in_head(t),
            Tok::Start(tag)
                if matches!(tag.name.as_str(), "basefont" | "bgsound" | "link" | "meta" | "noframes" | "style") =>
            {
                return self.in_head(t);
            }
            Tok::End(tag) if tag.name == "br" => {}
            Tok::Start(tag) if matches!(tag.name.as_str(), "head" | "noscript") => return Done,
            Tok::End(_) => return Done,
            _ => {}
        }
        self.pop();
        self.mode = Mode::InHead;
        Reprocess
    }

    /// 13.2.6.4.6 The "after head" insertion mode
    fn after_head(&mut self, t: Tok) -> Flow {
        match t {
            Tok::Space(s) => {
                self.insert_text(s);
                return Done;
            }
            Tok::Comment(_) | Tok::Pi(..) => {
                self.insert_comment_or_pi(t);
                return Done;
            }
            Tok::Doctype(_) => return Done,
            Tok::Start(tag) => match tag.name.as_str() {
                "html" => return self.in_body(t),
                "body" => {
                    self.insert_element(tag);
                    self.frameset_ok = false;
                    self.mode = Mode::InBody;
                    return Done;
                }
                "frameset" => {
                    self.insert_element(tag);
                    self.mode = Mode::InFrameset;
                    return Done;
                }
                "base" | "basefont" | "bgsound" | "link" | "meta" | "noframes" | "script" | "style" | "template"
                | "title" => {
                    let Some(head) = self.head else { return Done };
                    self.open.push(head);
                    let flow = self.in_head(t);
                    self.remove_from_stack(head);
                    return flow;
                }
                "head" => return Done,
                _ => {}
            },
            Tok::End(tag) => match tag.name.as_str() {
                "template" => return self.in_head(t),
                "body" | "html" | "br" => {}
                _ => return Done,
            },
            _ => {}
        }
        self.insert_element(&tag("body"));
        self.frameset_ok = true;
        self.mode = Mode::InBody;
        Reprocess
    }

    /// 13.2.6.4.7 The "in body" insertion mode
    fn in_body(&mut self, t: Tok) -> Flow {
        match t {
            Tok::Null | Tok::Doctype(_) => Done,
            Tok::Space(s) => {
                self.reconstruct_formatting();
                self.insert_text(s);
                Done
            }
            Tok::Chars(s) => {
                self.reconstruct_formatting();
                self.insert_text(s);
                self.frameset_ok = false;
                Done
            }
            Tok::Comment(_) | Tok::Pi(..) => {
                self.insert_comment_or_pi(t);
                Done
            }
            Tok::Eof => {
                if !self.template_modes.is_empty() {
                    return self.in_template(t);
                }
                self.stop()
            }
            Tok::Start(tag) => self.in_body_start(t, tag),
            Tok::End(tag) => self.in_body_end(t, tag),
        }
    }

    fn in_body_start(&mut self, t: Tok, tag: &Tag) -> Flow {
        match tag.name.as_str() {
            "html" => {
                if !self.has_template_on_stack()
                    && let Some(&html) = self.open.first()
                {
                    self.merge_attributes(html, tag);
                }
            }
            "base" | "basefont" | "bgsound" | "link" | "meta" | "noframes" | "script" | "style" | "template"
            | "title" => {
                return self.in_head(t);
            }
            "body" => {
                if self.open.len() > 1 && self.is_html(self.open[1], "body") && !self.has_template_on_stack() {
                    self.frameset_ok = false;
                    self.merge_attributes(self.open[1], tag);
                }
            }
            "frameset" => {
                if self.open.len() > 1 && self.is_html(self.open[1], "body") && self.frameset_ok {
                    self.doc.detach(self.open[1]);
                    self.open.truncate(1);
                    self.insert_element(tag);
                    self.mode = Mode::InFrameset;
                }
            }
            "address" | "article" | "aside" | "blockquote" | "center" | "details" | "dialog" | "dir" | "div" | "dl"
            | "fieldset" | "figcaption" | "figure" | "footer" | "header" | "hgroup" | "main" | "menu" | "nav"
            | "ol" | "p" | "search" | "section" | "summary" | "ul" => {
                self.close_p_if_in_button_scope();
                self.insert_element(tag);
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.close_p_if_in_button_scope();
                if self.current().is_some_and(|c| {
                    self.doc.element(c).is_some_and(|e| e.namespace == Namespace::Html && is_heading(&e.name))
                }) {
                    self.pop();
                }
                self.insert_element(tag);
            }
            "pre" | "listing" => {
                self.close_p_if_in_button_scope();
                self.insert_element(tag);
                self.ignore_next_newline = true;
                self.frameset_ok = false;
            }
            "form" => {
                let in_template = self.parsing_template_contents();
                if self.form.is_some() && !in_template {
                    return Done;
                }
                self.close_p_if_in_button_scope();
                let form = self.insert_element(tag);
                if !in_template {
                    self.form = Some(form);
                }
            }
            "li" | "dd" | "dt" => {
                self.frameset_ok = false;
                let closes: &[&str] = if tag.name == "li" { &["li"] } else { &["dd", "dt"] };
                for i in (0..self.open.len()).rev() {
                    let node = self.open[i];
                    if self.is_html_any(node, closes) {
                        let name = self.doc.element(node).map(|e| e.name.clone()).unwrap_or_default();
                        self.generate_implied_end_tags(Some(&name));
                        self.pop_until(&name);
                        break;
                    }
                    if self.is_special(node) && !self.is_html_any(node, &["address", "div", "p"]) {
                        break;
                    }
                }
                self.close_p_if_in_button_scope();
                self.insert_element(tag);
            }
            "plaintext" => {
                self.close_p_if_in_button_scope();
                self.insert_element(tag);
                self.tokenizer_state = Some(State::Plaintext);
            }
            "button" => {
                if self.in_scope("button", Scope::Default) {
                    self.generate_implied_end_tags(None);
                    self.pop_until("button");
                }
                self.reconstruct_formatting();
                self.insert_element(tag);
                self.frameset_ok = false;
            }
            "a" => {
                if let Some((_, existing)) = self.formatting_element_named("a") {
                    self.adoption_agency(tag);
                    if let Some(position) = self.formatting_position(existing) {
                        self.formatting.remove(position);
                    }
                    self.remove_from_stack(existing);
                }
                self.reconstruct_formatting();
                let id = self.insert_element(tag);
                self.push_formatting(id, tag);
            }
            "b" | "big" | "code" | "em" | "font" | "i" | "s" | "small" | "strike" | "strong" | "tt" | "u" => {
                self.reconstruct_formatting();
                let id = self.insert_element(tag);
                self.push_formatting(id, tag);
            }
            "nobr" => {
                self.reconstruct_formatting();
                if self.in_scope("nobr", Scope::Default) {
                    self.adoption_agency(tag);
                    self.reconstruct_formatting();
                }
                let id = self.insert_element(tag);
                self.push_formatting(id, tag);
            }
            "applet" | "marquee" | "object" => {
                self.reconstruct_formatting();
                self.insert_element(tag);
                self.formatting.push(Formatting::Marker);
                self.frameset_ok = false;
            }
            "table" => {
                if !self.doc.quirks_mode {
                    self.close_p_if_in_button_scope();
                }
                self.insert_element(tag);
                self.frameset_ok = false;
                self.mode = Mode::InTable;
            }
            "area" | "br" | "embed" | "img" | "keygen" | "wbr" => {
                self.reconstruct_formatting();
                self.insert_void(tag);
                self.frameset_ok = false;
            }
            "input" => {
                if self.context.is_some_and(|c| self.is_html(c, "select")) {
                    return Done;
                }
                if self.in_scope("select", Scope::Default) {
                    self.pop_until("select");
                }
                self.reconstruct_formatting();
                self.insert_void(tag);
                if !tag.attr("type").is_some_and(|v| v.eq_ignore_ascii_case("hidden")) {
                    self.frameset_ok = false;
                }
            }
            "param" | "source" | "track" => self.insert_void(tag),
            "hr" => {
                self.close_p_if_in_button_scope();
                if self.in_scope("select", Scope::Default) {
                    self.generate_implied_end_tags(None);
                }
                self.insert_void(tag);
                self.frameset_ok = false;
            }
            "image" => {
                // "Don't ask."
                let img = Tag { name: "img".to_string(), ..tag.clone() };
                return self.in_body(Tok::Start(&img));
            }
            "textarea" => {
                self.insert_element(tag);
                self.ignore_next_newline = true;
                self.tokenizer_state = Some(State::Rcdata);
                self.original_mode = self.mode;
                self.frameset_ok = false;
                self.mode = Mode::Text;
            }
            "xmp" => {
                self.close_p_if_in_button_scope();
                self.reconstruct_formatting();
                self.frameset_ok = false;
                self.parse_text_element(tag, State::Rawtext);
            }
            "iframe" => {
                self.frameset_ok = false;
                self.parse_text_element(tag, State::Rawtext);
            }
            "noembed" => self.parse_text_element(tag, State::Rawtext),
            "noscript" if self.scripting => self.parse_text_element(tag, State::Rawtext),
            "select" => {
                if self.context.is_some_and(|c| self.is_html(c, "select")) {
                    return Done;
                }
                if self.in_scope("select", Scope::Default) {
                    self.pop_until("select");
                } else {
                    self.reconstruct_formatting();
                    self.insert_element(tag);
                    self.frameset_ok = false;
                }
            }
            "option" => {
                if self.in_scope("select", Scope::Default) {
                    self.generate_implied_end_tags(Some("optgroup"));
                } else if self.current_is("option") {
                    self.pop();
                }
                self.reconstruct_formatting();
                self.insert_element(tag);
            }
            "optgroup" => {
                if self.in_scope("select", Scope::Default) {
                    self.generate_implied_end_tags(None);
                } else if self.current_is("option") {
                    self.pop();
                }
                self.reconstruct_formatting();
                self.insert_element(tag);
            }
            "rb" | "rtc" => {
                if self.in_scope("ruby", Scope::Default) {
                    self.generate_implied_end_tags(None);
                }
                self.insert_element(tag);
            }
            "rp" | "rt" => {
                if self.in_scope("ruby", Scope::Default) {
                    self.generate_implied_end_tags(Some("rtc"));
                }
                self.insert_element(tag);
            }
            "math" | "svg" => {
                self.reconstruct_formatting();
                let namespace = if tag.name == "math" { Namespace::MathMl } else { Namespace::Svg };
                self.insert_element_ns(tag, namespace);
                if tag.self_closing {
                    self.pop();
                }
            }
            "caption" | "col" | "colgroup" | "frame" | "head" | "tbody" | "td" | "tfoot" | "th" | "thead" | "tr" => {}
            _ => {
                self.reconstruct_formatting();
                self.insert_element(tag);
            }
        }
        Done
    }

    fn in_body_end(&mut self, t: Tok, tag: &Tag) -> Flow {
        match tag.name.as_str() {
            "template" => return self.in_head(t),
            "body" | "html" => {
                if !self.in_scope("body", Scope::Default) {
                    return Done;
                }
                self.mode = Mode::AfterBody;
                if tag.name == "html" {
                    return Reprocess;
                }
            }
            "address" | "article" | "aside" | "blockquote" | "button" | "center" | "details" | "dialog" | "dir"
            | "div" | "dl" | "fieldset" | "figcaption" | "figure" | "footer" | "header" | "hgroup" | "listing"
            | "main" | "menu" | "nav" | "ol" | "pre" | "search" | "section" | "select" | "summary" | "ul" => {
                if self.in_scope(&tag.name, Scope::Default) {
                    self.generate_implied_end_tags(None);
                    self.pop_until(&tag.name);
                }
            }
            "form" => {
                if !self.parsing_template_contents() {
                    let Some(node) = self.form.take() else {
                        return Done;
                    };
                    if !self.has_in_scope(|id, _| id == node, Scope::Default) {
                        return Done;
                    }
                    self.generate_implied_end_tags(None);
                    self.remove_from_stack(node);
                } else if self.in_scope("form", Scope::Default) {
                    self.generate_implied_end_tags(None);
                    self.pop_until("form");
                }
            }
            "p" => {
                if !self.in_scope("p", Scope::Button) {
                    self.insert_element(&crate::tree_builder::tag("p"));
                }
                self.close_p_element();
            }
            "li" => {
                if self.in_scope("li", Scope::ListItem) {
                    self.generate_implied_end_tags(Some("li"));
                    self.pop_until("li");
                }
            }
            "dd" | "dt" => {
                if self.in_scope(&tag.name, Scope::Default) {
                    self.generate_implied_end_tags(Some(&tag.name));
                    self.pop_until(&tag.name);
                }
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                if self.in_scope_any(&["h1", "h2", "h3", "h4", "h5", "h6"], Scope::Default) {
                    self.generate_implied_end_tags(None);
                    self.pop_until_any(&["h1", "h2", "h3", "h4", "h5", "h6"]);
                }
            }
            "a" | "b" | "big" | "code" | "em" | "font" | "i" | "nobr" | "s" | "small" | "strike" | "strong" | "tt"
            | "u" => {
                self.adoption_agency(tag);
            }
            "applet" | "marquee" | "object" => {
                if self.in_scope(&tag.name, Scope::Default) {
                    self.generate_implied_end_tags(None);
                    self.pop_until(&tag.name);
                    self.clear_formatting_to_marker();
                }
            }
            "br" => {
                // "Act as if this was a <br> start tag token with no attributes."
                let br = crate::tree_builder::tag("br");
                return self.in_body(Tok::Start(&br));
            }
            _ => self.any_other_end_tag(tag),
        }
        Done
    }

    /// 13.2.6.4.8 The "text" insertion mode
    fn text(&mut self, t: Tok) -> Flow {
        match t {
            Tok::Space(s) | Tok::Chars(s) => {
                self.insert_text(s);
                Done
            }
            Tok::Null => {
                self.insert_text("\u{FFFD}"); // cannot happen: the tokenizer replaces these
                Done
            }
            Tok::Eof => {
                self.pop();
                self.mode = self.original_mode;
                Reprocess
            }
            Tok::End(_) => {
                // Including </script>: there is no script to run.
                self.pop();
                self.mode = self.original_mode;
                Done
            }
            _ => Done,
        }
    }

    /// 13.2.6.4.9 The "in table" insertion mode
    fn in_table(&mut self, t: Tok) -> Flow {
        const TABLE_CONTEXT: &[&str] = &["table", "template", "html"];
        match t {
            Tok::Space(_) | Tok::Null | Tok::Chars(_)
                if self.current_is_any(&["table", "tbody", "template", "tfoot", "thead", "tr"]) =>
            {
                self.pending_table_text.clear();
                self.original_mode = self.mode;
                self.mode = Mode::InTableText;
                return Reprocess;
            }
            Tok::Comment(_) | Tok::Pi(..) => {
                self.insert_comment_or_pi(t);
                return Done;
            }
            Tok::Doctype(_) => return Done,
            Tok::Start(tag) => match tag.name.as_str() {
                "caption" => {
                    self.clear_stack_back_to(TABLE_CONTEXT);
                    self.formatting.push(Formatting::Marker);
                    self.insert_element(tag);
                    self.mode = Mode::InCaption;
                    return Done;
                }
                "colgroup" => {
                    self.clear_stack_back_to(TABLE_CONTEXT);
                    self.insert_element(tag);
                    self.mode = Mode::InColumnGroup;
                    return Done;
                }
                "col" => {
                    self.clear_stack_back_to(TABLE_CONTEXT);
                    self.insert_element(&crate::tree_builder::tag("colgroup"));
                    self.mode = Mode::InColumnGroup;
                    return Reprocess;
                }
                "tbody" | "tfoot" | "thead" => {
                    self.clear_stack_back_to(TABLE_CONTEXT);
                    self.insert_element(tag);
                    self.mode = Mode::InTableBody;
                    return Done;
                }
                "td" | "th" | "tr" => {
                    self.clear_stack_back_to(TABLE_CONTEXT);
                    self.insert_element(&crate::tree_builder::tag("tbody"));
                    self.mode = Mode::InTableBody;
                    return Reprocess;
                }
                "table" => {
                    if !self.in_scope("table", Scope::Table) {
                        return Done;
                    }
                    self.pop_until("table");
                    self.reset_insertion_mode();
                    return Reprocess;
                }
                "style" | "script" | "template" => return self.in_head(t),
                "input" if tag.attr("type").is_some_and(|v| v.eq_ignore_ascii_case("hidden")) => {
                    self.insert_void(tag);
                    return Done;
                }
                "form" => {
                    let in_template = self.parsing_template_contents();
                    if self.form.is_some() && !in_template {
                        return Done;
                    }
                    let form = self.insert_element(tag);
                    if !in_template {
                        self.form = Some(form);
                    }
                    self.pop();
                    return Done;
                }
                _ => {}
            },
            Tok::End(tag) => match tag.name.as_str() {
                "table" => {
                    if self.in_scope("table", Scope::Table) {
                        self.pop_until("table");
                        self.reset_insertion_mode();
                    }
                    return Done;
                }
                "body" | "caption" | "col" | "colgroup" | "html" | "tbody" | "td" | "tfoot" | "th" | "thead" | "tr" => {
                    return Done;
                }
                "template" => return self.in_head(t),
                _ => {}
            },
            Tok::Eof => return self.in_body(t),
            _ => {}
        }
        // Anything else: process "in body" with foster parenting.
        self.foster_parenting = true;
        let flow = self.in_body(t);
        self.foster_parenting = false;
        flow
    }

    /// 13.2.6.4.10 The "in table text" insertion mode
    fn in_table_text(&mut self, t: Tok) -> Flow {
        match t {
            Tok::Null => Done,
            Tok::Space(s) | Tok::Chars(s) => {
                self.pending_table_text.push_str(s);
                Done
            }
            _ => {
                let text = std::mem::take(&mut self.pending_table_text);
                if text.chars().all(is_whitespace_char) {
                    self.insert_text(&text);
                } else {
                    // The "anything else" entry of "in table", for characters.
                    self.foster_parenting = true;
                    self.reconstruct_formatting();
                    self.insert_text(&text);
                    self.frameset_ok = false;
                    self.foster_parenting = false;
                }
                self.mode = self.original_mode;
                Reprocess
            }
        }
    }

    /// 13.2.6.4.11 The "in caption" insertion mode
    fn in_caption(&mut self, t: Tok) -> Flow {
        let (close, reprocess) = match t {
            Tok::End(tag) if tag.name == "caption" => (true, false),
            Tok::Start(tag)
                if matches!(
                    tag.name.as_str(),
                    "caption" | "col" | "colgroup" | "tbody" | "td" | "tfoot" | "th" | "thead" | "tr"
                ) =>
            {
                (true, true)
            }
            Tok::End(tag) if tag.name == "table" => (true, true),
            Tok::End(tag)
                if matches!(
                    tag.name.as_str(),
                    "body" | "col" | "colgroup" | "html" | "tbody" | "td" | "tfoot" | "th" | "thead" | "tr"
                ) =>
            {
                return Done;
            }
            _ => (false, false),
        };
        if !close {
            return self.in_body(t);
        }
        if !self.in_scope("caption", Scope::Table) {
            return Done;
        }
        self.generate_implied_end_tags(None);
        self.pop_until("caption");
        self.clear_formatting_to_marker();
        self.mode = Mode::InTable;
        if reprocess { Reprocess } else { Done }
    }

    /// 13.2.6.4.12 The "in column group" insertion mode
    fn in_column_group(&mut self, t: Tok) -> Flow {
        match t {
            Tok::Space(s) => {
                self.insert_text(s);
                return Done;
            }
            Tok::Comment(_) | Tok::Pi(..) => {
                self.insert_comment_or_pi(t);
                return Done;
            }
            Tok::Doctype(_) => return Done,
            Tok::Start(tag) => match tag.name.as_str() {
                "html" => return self.in_body(t),
                "col" => {
                    self.insert_void(tag);
                    return Done;
                }
                "template" => return self.in_head(t),
                _ => {}
            },
            Tok::End(tag) => match tag.name.as_str() {
                "colgroup" => {
                    if self.current_is("colgroup") {
                        self.pop();
                        self.mode = Mode::InTable;
                    }
                    return Done;
                }
                "col" => return Done,
                "template" => return self.in_head(t),
                _ => {}
            },
            Tok::Eof => return self.in_body(t),
            _ => {}
        }
        if !self.current_is("colgroup") {
            return Done;
        }
        self.pop();
        self.mode = Mode::InTable;
        Reprocess
    }

    /// 13.2.6.4.13 The "in table body" insertion mode
    fn in_table_body(&mut self, t: Tok) -> Flow {
        const BODY_CONTEXT: &[&str] = &["tbody", "tfoot", "thead", "template", "html"];
        match t {
            Tok::Start(tag) => match tag.name.as_str() {
                "tr" => {
                    self.clear_stack_back_to(BODY_CONTEXT);
                    self.insert_element(tag);
                    self.mode = Mode::InRow;
                    return Done;
                }
                "th" | "td" => {
                    self.clear_stack_back_to(BODY_CONTEXT);
                    self.insert_element(&crate::tree_builder::tag("tr"));
                    self.mode = Mode::InRow;
                    return Reprocess;
                }
                "caption" | "col" | "colgroup" | "tbody" | "tfoot" | "thead" => {
                    return self.leave_table_body();
                }
                _ => {}
            },
            Tok::End(tag) => match tag.name.as_str() {
                "tbody" | "tfoot" | "thead" => {
                    if self.in_scope(&tag.name, Scope::Table) {
                        self.clear_stack_back_to(BODY_CONTEXT);
                        self.pop_not_root();
                        self.mode = Mode::InTable;
                    }
                    return Done;
                }
                "table" => return self.leave_table_body(),
                "body" | "caption" | "col" | "colgroup" | "html" | "td" | "th" | "tr" => {
                    return Done;
                }
                _ => {}
            },
            _ => {}
        }
        self.in_table(t)
    }

    /// The table section ends because of a token that belongs to the table.
    fn leave_table_body(&mut self) -> Flow {
        if !self.in_scope_any(&["tbody", "thead", "tfoot"], Scope::Table) {
            return Done;
        }
        self.clear_stack_back_to(&["tbody", "tfoot", "thead", "template", "html"]);
        self.pop_not_root();
        self.mode = Mode::InTable;
        Reprocess
    }

    /// 13.2.6.4.14 The "in row" insertion mode
    fn in_row(&mut self, t: Tok) -> Flow {
        const ROW_CONTEXT: &[&str] = &["tr", "template", "html"];
        let reprocess = match t {
            Tok::Start(tag) => match tag.name.as_str() {
                "th" | "td" => {
                    self.clear_stack_back_to(ROW_CONTEXT);
                    self.insert_element(tag);
                    self.mode = Mode::InCell;
                    self.formatting.push(Formatting::Marker);
                    return Done;
                }
                "caption" | "col" | "colgroup" | "tbody" | "tfoot" | "thead" | "tr" => true,
                _ => return self.in_table(t),
            },
            Tok::End(tag) => match tag.name.as_str() {
                "tr" => false,
                "table" => true,
                "tbody" | "tfoot" | "thead" => {
                    if !self.in_scope(&tag.name, Scope::Table) {
                        return Done;
                    }
                    true
                }
                "body" | "caption" | "col" | "colgroup" | "html" | "td" | "th" => return Done,
                _ => return self.in_table(t),
            },
            _ => return self.in_table(t),
        };
        // Close the row.
        if !self.in_scope("tr", Scope::Table) {
            return Done;
        }
        self.clear_stack_back_to(ROW_CONTEXT);
        self.pop_not_root();
        self.mode = Mode::InTableBody;
        if reprocess { Reprocess } else { Done }
    }

    /// 13.2.6.4.15 The "in cell" insertion mode
    fn in_cell(&mut self, t: Tok) -> Flow {
        match t {
            Tok::End(tag) => match tag.name.as_str() {
                "td" | "th" => {
                    if self.in_scope(&tag.name, Scope::Table) {
                        self.generate_implied_end_tags(None);
                        self.pop_until(&tag.name);
                        self.clear_formatting_to_marker();
                        self.mode = Mode::InRow;
                    }
                    Done
                }
                "body" | "caption" | "col" | "colgroup" | "html" => Done,
                "table" | "tbody" | "tfoot" | "thead" | "tr" => {
                    if !self.in_scope(&tag.name, Scope::Table) {
                        return Done;
                    }
                    self.close_cell();
                    Reprocess
                }
                _ => self.in_body(t),
            },
            Tok::Start(tag)
                if matches!(
                    tag.name.as_str(),
                    "caption" | "col" | "colgroup" | "tbody" | "td" | "tfoot" | "th" | "thead" | "tr"
                ) =>
            {
                if !self.in_scope_any(&["td", "th"], Scope::Table) {
                    return Done; // the spec asserts this cannot happen
                }
                self.close_cell();
                Reprocess
            }
            _ => self.in_body(t),
        }
    }

    /// 13.2.6.4.16 The "in template" insertion mode
    fn in_template(&mut self, t: Tok) -> Flow {
        let mode = match t {
            Tok::Space(_) | Tok::Null | Tok::Chars(_) | Tok::Comment(_) | Tok::Pi(..) | Tok::Doctype(_) => {
                return self.in_body(t);
            }
            Tok::Start(tag) => match tag.name.as_str() {
                "base" | "basefont" | "bgsound" | "link" | "meta" | "noframes" | "script" | "style" | "template"
                | "title" => {
                    return self.in_head(t);
                }
                "caption" | "colgroup" | "tbody" | "tfoot" | "thead" => Mode::InTable,
                "col" => Mode::InColumnGroup,
                "tr" => Mode::InTableBody,
                "td" | "th" => Mode::InRow,
                _ => Mode::InBody,
            },
            Tok::End(tag) => {
                if tag.name == "template" {
                    return self.in_head(t);
                }
                return Done;
            }
            Tok::Eof => {
                if !self.has_template_on_stack() {
                    return self.stop();
                }
                self.pop_until("template");
                self.clear_formatting_to_marker();
                self.template_modes.pop();
                self.reset_insertion_mode();
                return Reprocess;
            }
        };
        self.template_modes.pop();
        self.template_modes.push(mode);
        self.mode = mode;
        Reprocess
    }

    /// 13.2.6.4.17 The "after body" insertion mode
    fn after_body(&mut self, t: Tok) -> Flow {
        match t {
            Tok::Space(_) => return self.in_body(t),
            Tok::Comment(_) | Tok::Pi(..) => {
                let root = self.root_element();
                self.insert_comment_or_pi_in(t, root);
                return Done;
            }
            Tok::Doctype(_) => return Done,
            Tok::Start(tag) if tag.name == "html" => return self.in_body(t),
            Tok::End(tag) if tag.name == "html" => {
                if self.context.is_none() {
                    self.mode = Mode::AfterAfterBody;
                }
                return Done;
            }
            Tok::Eof => return self.stop(),
            _ => {}
        }
        self.mode = Mode::InBody;
        Reprocess
    }

    /// 13.2.6.4.18 The "in frameset" insertion mode
    fn in_frameset(&mut self, t: Tok) -> Flow {
        match t {
            Tok::Space(s) => self.insert_text(s),
            Tok::Comment(_) | Tok::Pi(..) => {
                self.insert_comment_or_pi(t);
            }
            Tok::Start(tag) => match tag.name.as_str() {
                "html" => return self.in_body(t),
                "frameset" => {
                    self.insert_element(tag);
                }
                "frame" => self.insert_void(tag),
                "noframes" => return self.in_head(t),
                _ => {}
            },
            Tok::End(tag) if tag.name == "frameset" => {
                if self.open.len() > 1 {
                    self.pop();
                    if self.context.is_none() && !self.current_is("frameset") {
                        self.mode = Mode::AfterFrameset;
                    }
                }
            }
            Tok::Eof => return self.stop(),
            _ => {}
        }
        Done
    }

    /// 13.2.6.4.19 The "after frameset" insertion mode
    fn after_frameset(&mut self, t: Tok) -> Flow {
        match t {
            Tok::Space(s) => self.insert_text(s),
            Tok::Comment(_) | Tok::Pi(..) => {
                self.insert_comment_or_pi(t);
            }
            Tok::Start(tag) if tag.name == "html" => return self.in_body(t),
            Tok::End(tag) if tag.name == "html" => self.mode = Mode::AfterAfterFrameset,
            Tok::Start(tag) if tag.name == "noframes" => return self.in_head(t),
            Tok::Eof => return self.stop(),
            _ => {}
        }
        Done
    }

    /// 13.2.6.4.20 The "after after body" insertion mode
    fn after_after_body(&mut self, t: Tok) -> Flow {
        match t {
            Tok::Comment(_) | Tok::Pi(..) => {
                self.insert_comment_or_pi_in(t, Document::ROOT);
                return Done;
            }
            Tok::Doctype(_) | Tok::Space(_) => return self.in_body(t),
            Tok::Start(tag) if tag.name == "html" => return self.in_body(t),
            Tok::Eof => return self.stop(),
            _ => {}
        }
        self.mode = Mode::InBody;
        Reprocess
    }

    /// 13.2.6.4.21 The "after after frameset" insertion mode
    fn after_after_frameset(&mut self, t: Tok) -> Flow {
        match t {
            Tok::Comment(_) | Tok::Pi(..) => {
                self.insert_comment_or_pi_in(t, Document::ROOT);
                Done
            }
            Tok::Doctype(_) | Tok::Space(_) => self.in_body(t),
            Tok::Start(tag) if tag.name == "html" => self.in_body(t),
            Tok::Start(tag) if tag.name == "noframes" => self.in_head(t),
            Tok::Eof => self.stop(),
            _ => Done,
        }
    }

    /// 13.2.6.5 The rules for parsing tokens in foreign content
    fn foreign_rules(&mut self, t: Tok) -> Flow {
        match t {
            Tok::Null => self.insert_text("\u{FFFD}"),
            Tok::Space(s) => self.insert_text(s),
            Tok::Chars(s) => {
                self.insert_text(s);
                self.frameset_ok = false;
            }
            Tok::Comment(_) | Tok::Pi(..) => {
                self.insert_comment_or_pi(t);
            }
            Tok::Doctype(_) | Tok::Eof => {}
            Tok::Start(tag) => {
                let breaks_out = FOREIGN_BREAKOUT.contains(&tag.name.as_str())
                    || (tag.name == "font"
                        && tag.attrs.iter().any(|a| matches!(a.name.as_str(), "color" | "face" | "size")));
                if breaks_out {
                    return self.break_out_of_foreign_content(t);
                }
                let namespace =
                    self.adjusted_current().and_then(|n| self.doc.element(n)).map_or(Namespace::Html, |e| e.namespace);
                self.insert_element_ns(tag, namespace);
                if tag.self_closing {
                    // (An SVG <script/> would run here.)
                    self.pop();
                }
            }
            Tok::End(tag) => {
                if matches!(tag.name.as_str(), "br" | "p") {
                    return self.break_out_of_foreign_content(t);
                }
                // "Any other end tag", which also covers </script>.
                let Some(mut i) = self.open.len().checked_sub(1) else {
                    return Done;
                };
                let bottom = i;
                loop {
                    let node = self.open[i];
                    let e = self.doc.element(node);
                    if i != bottom && e.is_none_or(|e| e.namespace == Namespace::Html) {
                        return self.html_rules(t);
                    }
                    if i == 0 {
                        return Done;
                    }
                    if e.is_some_and(|e| e.name.eq_ignore_ascii_case(&tag.name)) {
                        self.open.truncate(i);
                        return Done;
                    }
                    i -= 1;
                }
            }
        }
        Done
    }

    /// An HTML-only tag inside SVG or MathML: close the foreign elements and
    /// handle the token as HTML.
    fn break_out_of_foreign_content(&mut self, t: Tok) -> Flow {
        while self.open.len() > 1 {
            let Some(current) = self.current() else { break };
            let is_html = self.doc.element(current).is_none_or(|e| e.namespace == Namespace::Html);
            if is_html || self.is_mathml_text_integration_point(current) || self.is_html_integration_point(current) {
                break;
            }
            self.pop();
        }
        self.html_rules(t)
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        Document, FragmentContext, Namespace, ParseOptions, parse, parse_fragment, parse_fragment_with, parse_with,
    };

    fn expect(html: &str, tree: &str) {
        let expected: String = tree.lines().map(|l| format!("{}\n", l.trim_start())).collect();
        assert_eq!(parse(html).dump(), expected, "for input {html:?}");
    }

    #[test]
    fn implied_elements() {
        expect(
            "hi",
            "| <html>
             |   <head>
             |   <body>
             |     \"hi\"",
        );
        expect(
            "<!DOCTYPE html><title>T</title><p>one<p>two",
            "| <!DOCTYPE html>
             | <html>
             |   <head>
             |     <title>
             |       \"T\"
             |   <body>
             |     <p>
             |       \"one\"
             |     <p>
             |       \"two\"",
        );
    }

    #[test]
    fn quirks_mode_detection() {
        let modes = |html: &str| {
            let doc = parse(html);
            (doc.quirks_mode, doc.limited_quirks_mode)
        };
        assert_eq!(modes("<p>"), (true, false));
        assert_eq!(modes("<!DOCTYPE html><p>"), (false, false));
        assert_eq!(modes("<!DOCTYPE html PUBLIC \"-//W3C//DTD HTML 3.2 Final//EN\">"), (true, false));
        assert_eq!(modes("<!DOCTYPE HTML PUBLIC \"-//W3C//DTD HTML 4.01 Transitional//EN\">"), (true, false));
        assert_eq!(
            modes(
                "<!DOCTYPE HTML PUBLIC \"-//W3C//DTD HTML 4.01 Transitional//EN\" \"http://www.w3.org/TR/html4/loose.dtd\">"
            ),
            (false, true)
        );
        assert_eq!(
            modes(
                "<!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.0 Transitional//EN\" \"http://www.w3.org/TR/xhtml1/DTD/xhtml1-transitional.dtd\">"
            ),
            (false, true)
        );
        assert_eq!(modes("<!DOCTYPE HTML PUBLIC \"-//W3C//DTD HTML 4.01//EN\">"), (false, false));
    }

    #[test]
    fn adoption_agency() {
        expect(
            "<b>1<p>2</b>3</p>",
            "| <html>
             |   <head>
             |   <body>
             |     <b>
             |       \"1\"
             |     <p>
             |       <b>
             |         \"2\"
             |       \"3\"",
        );
        expect(
            "<a href=1>x<a href=2>y",
            "| <html>
             |   <head>
             |   <body>
             |     <a>
             |       href=\"1\"
             |       \"x\"
             |     <a>
             |       href=\"2\"
             |       \"y\"",
        );
    }

    #[test]
    fn tables_and_foster_parenting() {
        expect(
            "<table>a<tr><td>b</table>",
            "| <html>
             |   <head>
             |   <body>
             |     \"a\"
             |     <table>
             |       <tbody>
             |         <tr>
             |           <td>
             |             \"b\"",
        );
        expect(
            "<table><td>1<td>2<tr><th>3</table>",
            "| <html>
             |   <head>
             |   <body>
             |     <table>
             |       <tbody>
             |         <tr>
             |           <td>
             |             \"1\"
             |           <td>
             |             \"2\"
             |         <tr>
             |           <th>
             |             \"3\"",
        );
    }

    #[test]
    fn raw_text_elements() {
        expect(
            "<script>if (a<b) x=\"</p>\"</script><textarea>\n<b>&amp;</textarea>",
            "| <html>
             |   <head>
             |     <script>
             |       \"if (a<b) x=\"</p>\"\"
             |   <body>
             |     <textarea>
             |       \"<b>&\"",
        );
    }

    #[test]
    fn attributes_and_comments() {
        expect(
            "<!--c--><div id=a class='b c'>x</div><!--d-->",
            "| <!-- c -->
             | <html>
             |   <head>
             |   <body>
             |     <div>
             |       class=\"b c\"
             |       id=\"a\"
             |       \"x\"
             |     <!-- d -->",
        );
    }

    #[test]
    fn svg_is_foreign_content() {
        expect(
            "<svg viewbox='0 0 1 1'><lineargradient/><circle/></svg><p>x",
            "| <html>
             |   <head>
             |   <body>
             |     <svg svg>
             |       viewBox=\"0 0 1 1\"
             |       <svg linearGradient>
             |       <svg circle>
             |     <p>
             |       \"x\"",
        );
    }

    #[test]
    fn pre_drops_leading_newline() {
        expect(
            "<pre>\n\nx</pre>",
            "| <html>
             |   <head>
             |   <body>
             |     <pre>
             |       \"\nx\"",
        );
    }

    #[test]
    fn template_contents_are_not_children() {
        let doc = parse("<template><p>x</p></template><div>y</div>");
        let template = doc.find_element("template").unwrap();
        assert!(doc.children(template).is_empty());
        let contents = doc.template_contents(template).unwrap();
        assert_eq!(doc.dump_children(contents), "| <p>\n|   \"x\"\n");
        // Not reachable by walking the document, so not styled or rendered.
        assert_eq!(doc.find_element("p"), None);
        assert_eq!(doc.text_content(Document::ROOT), "y");
        assert_eq!(doc.template_contents(doc.find_element("div").unwrap()), None);
    }

    #[test]
    fn noscript_depends_on_scripting() {
        let off = parse("<body><noscript><p>x</p></noscript>");
        assert!(off.find_element("p").is_some());
        let on =
            parse_with("<body><noscript><p>x</p></noscript>", &ParseOptions { scripting: true, ..Default::default() });
        assert!(on.find_element("p").is_none());
        assert_eq!(on.text_content(on.find_element("noscript").unwrap()), "<p>x</p>");
    }

    #[test]
    fn fragments() {
        let td = crate::ElementData::new("td", Namespace::Html);
        let doc = parse_fragment("a<b>c</b><td>ignored", &td);
        assert_eq!(doc.dump(), "| \"a\"\n| <b>\n|   \"c\"\n| \"ignored\"\n");

        let tr = crate::ElementData::new("tr", Namespace::Html);
        assert_eq!(parse_fragment("<td>1<td>2", &tr).dump(), "| <td>\n|   \"1\"\n| <td>\n|   \"2\"\n");

        let title = crate::ElementData::new("title", Namespace::Html);
        assert_eq!(parse_fragment("<b>&amp;</b>", &title).dump(), "| \"<b>&</b>\"\n");

        let svg = crate::ElementData::new("svg", Namespace::Svg);
        assert_eq!(parse_fragment("<circle/><![CDATA[x]]>", &svg).dump(), "| <svg circle>\n| \"x\"\n");

        // Inside a form, a nested <form> start tag is ignored.
        let div = crate::ElementData::new("div", Namespace::Html);
        let context = FragmentContext { in_form: true, ..FragmentContext::new(&div) };
        let doc = parse_fragment_with("<form><input>", &context, &ParseOptions::default());
        assert_eq!(doc.dump(), "| <input>\n");
    }

    #[test]
    fn deep_nesting_is_capped() {
        let doc = parse(&"<div>".repeat(5000));
        let mut depth = 0;
        let mut node = doc.find_element("body").unwrap();
        while let Some(&child) = doc.children(node).first() {
            node = child;
            depth += 1;
        }
        assert!(depth < 600, "depth {depth}");
        assert_eq!(doc.descendants(Document::ROOT).count(), 5003);
    }

    /// Throw random tag soup at the parser; it must never panic.
    #[test]
    fn random_tag_soup_does_not_panic() {
        const PIECES: &[&str] = &[
            "<p>",
            "</p>",
            "<b>",
            "</b>",
            "<i>",
            "</i>",
            "<a href=x>",
            "</a>",
            "<table>",
            "</table>",
            "<tr>",
            "</tr>",
            "<td>",
            "</td>",
            "<th>",
            "<tbody>",
            "<caption>",
            "</caption>",
            "<colgroup>",
            "<col>",
            "<div>",
            "</div>",
            "<li>",
            "<ul>",
            "</ul>",
            "<select>",
            "<option>",
            "</select>",
            "<svg>",
            "</svg>",
            "<math>",
            "<mi>",
            "<foreignObject>",
            "<script>",
            "</script>",
            "<style>",
            "<title>",
            "</title>",
            "<textarea>",
            "<pre>",
            "<html>",
            "</html>",
            "<body>",
            "</body>",
            "<head>",
            "</head>",
            "<nobr>",
            "<form>",
            "</form>",
            "<button>",
            "<h1>",
            "</h2>",
            "<template>",
            "</template>",
            "<frameset>",
            "<noscript>",
            "<br/>",
            "</br>",
            "<!--",
            "-->",
            "<!DOCTYPE html>",
            "x",
            " ",
            "&amp;",
            "&",
            "<",
            ">",
            "\"",
            "'",
            "=",
            "<marquee>",
            "</object>",
            "<hr>",
            "<dd>",
            "<dt>",
            "<rb>",
            "<rt>",
            "<ruby>",
            "<plaintext>",
            "<xmp>",
            "<iframe>",
            "<image>",
            "\0",
            "<![CDATA[",
            "]]>",
            "<?pi x?>",
            "<optgroup>",
            "<input>",
            "</frameset>",
            "<frame>",
            "<annotation-xml encoding=text/html>",
            "<desc>",
            "</svg>",
            "</math>",
            "<font color=red>",
            "</template>",
            "<object>",
            "<applet>",
            "</table>",
        ];
        const CONTEXTS: &[(&str, Namespace)] = &[
            ("div", Namespace::Html),
            ("table", Namespace::Html),
            ("tr", Namespace::Html),
            ("select", Namespace::Html),
            ("template", Namespace::Html),
            ("html", Namespace::Html),
            ("frameset", Namespace::Html),
            ("svg", Namespace::Svg),
            ("foreignObject", Namespace::Svg),
            ("mi", Namespace::MathMl),
        ];
        let mut seed: u64 = 0x5EED;
        for round in 0..4000 {
            let mut html = String::new();
            for _ in 0..40 {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                html.push_str(PIECES[(seed >> 33) as usize % PIECES.len()]);
            }
            let doc = if round % 2 == 0 {
                parse_with(&html, &ParseOptions { scripting: round % 4 == 0, ..Default::default() })
            } else {
                let (name, namespace) = CONTEXTS[round / 2 % CONTEXTS.len()];
                parse_fragment(&html, &crate::ElementData::new(name, namespace))
            };
            let _ = doc.dump();
            let _ = doc.outer_html(Document::ROOT);
        }
    }

    #[test]
    fn title_helper() {
        assert_eq!(parse("<title>  a \n b </title>").title().as_deref(), Some("a b"));
    }

    #[test]
    fn foster_parenting_into_template_element_redirects_to_contents() {
        use super::{TreeBuilder, tag};
        let mut tb = TreeBuilder::new();
        let html = tb.doc.create_element("html");
        let body = tb.doc.create_element("body");
        let tmpl = tb.doc.create_element("template");
        let table = tb.doc.create_element("table");
        tb.doc.append(Document::ROOT, html);
        tb.doc.append(html, body);
        tb.doc.append(body, tmpl);
        // Simulate script moving <table> to be a direct child of <template>.
        tb.doc.append(tmpl, table);
        tb.open = vec![html, body, table];
        tb.foster_parenting = true;

        let b = tb.insert_element(&tag("b"));
        tb.pop();
        tb.insert_text("FOSTERTEXT");
        let contents = tb.doc.template_contents(tmpl).unwrap();
        assert_eq!(tb.doc.parent(table), Some(tmpl));
        assert_eq!(tb.doc.parent(b), Some(contents));
        assert_eq!(tb.doc.text_content(contents), "FOSTERTEXT");

        // Verify foster parenting into another Document with an element child drops the node.
        let other_doc = tb.doc.create_document();
        tb.doc.append(other_doc, table);
        let dropped = tb.insert_element(&tag("i"));
        tb.pop();
        assert_eq!(tb.doc.parent(dropped), None);
        assert_eq!(tb.doc.children(other_doc), &[table]);
    }

    #[test]
    fn adoption_agency_cycle_guards() {
        use super::{TreeBuilder, tag};

        // 1. Same-tree cycle: common_ancestor moved inside furthest_block.
        let mut tb = TreeBuilder::new();
        let html = tb.doc.create_element("html");
        let body = tb.doc.create_element("body");
        let ca = tb.doc.create_element("div");
        let b = tb.doc.create_element("b");
        let fb = tb.doc.create_element("p");
        tb.doc.append(Document::ROOT, html);
        tb.doc.append(html, body);
        tb.doc.append(body, fb);
        tb.doc.append(fb, ca);
        tb.open = vec![html, body, ca, b, fb];
        tb.push_formatting(b, &tag("b"));
        tb.adoption_agency(&tag("b"));
        assert_eq!(tb.doc.parent(fb), None, "cycle-inducing move must leave furthest_block detached");
        let new_b = tb.doc.parent(ca).expect("ca moved into newly created <b>");
        assert_eq!(tb.doc.element(new_b).map(|e| e.name.as_str()), Some("b"));
        assert_eq!(tb.doc.parent(new_b), Some(fb));

        // 2. Host-including cycle via <template> contents.
        let mut tb = TreeBuilder::new();
        let html = tb.doc.create_element("html");
        let body = tb.doc.create_element("body");
        let ca = tb.doc.create_element("div");
        let b = tb.doc.create_element("b");
        let fb = tb.doc.create_element("p");
        let tmpl = tb.doc.create_element("template");
        let contents = tb.doc.template_contents(tmpl).unwrap();
        tb.doc.append(Document::ROOT, html);
        tb.doc.append(html, body);
        tb.doc.append(body, fb);
        tb.doc.append(fb, tmpl);
        tb.doc.append(contents, ca);
        tb.open = vec![html, body, ca, b, fb];
        tb.push_formatting(b, &tag("b"));
        tb.adoption_agency(&tag("b"));
        assert_eq!(tb.doc.parent(fb), None, "template-contents cycle must leave furthest_block detached");

        // 3. Host-including cycle via shadow root.
        let mut tb = TreeBuilder::new();
        let html = tb.doc.create_element("html");
        let body = tb.doc.create_element("body");
        let ca = tb.doc.create_element("div");
        let b = tb.doc.create_element("b");
        let fb = tb.doc.create_element("p");
        let host = tb.doc.create_element("span");
        let root = tb.doc.attach_shadow(host);
        tb.doc.append(Document::ROOT, html);
        tb.doc.append(html, body);
        tb.doc.append(body, fb);
        tb.doc.append(fb, host);
        tb.doc.append(root, ca);
        tb.open = vec![html, body, ca, b, fb];
        tb.push_formatting(b, &tag("b"));
        tb.adoption_agency(&tag("b"));
        assert_eq!(tb.doc.parent(fb), None, "shadow-root cycle must leave furthest_block detached");
    }

    #[test]
    fn cdata_in_integration_point_fragments() {
        for tag_name in ["mi", "mo", "mn", "ms", "mtext"] {
            let ctx = crate::ElementData::new(tag_name, Namespace::MathMl);
            assert_eq!(parse_fragment("x<![CDATA[y]]>", &ctx).dump(), "| \"xy\"\n");
            assert_eq!(parse_fragment("<![CDATA[y]]>", &ctx).dump(), "| \"y\"\n");
        }
        for tag_name in ["foreignObject", "desc", "title"] {
            let ctx = crate::ElementData::new(tag_name, Namespace::Svg);
            assert_eq!(parse_fragment("x<![CDATA[y]]>", &ctx).dump(), "| \"xy\"\n");
            assert_eq!(parse_fragment("<![CDATA[y]]>", &ctx).dump(), "| \"y\"\n");
        }
        let div = crate::ElementData::new("div", Namespace::Html);
        assert_eq!(parse_fragment("x<![CDATA[y]]>", &div).dump(), "| \"x\"\n| <!-- [CDATA[y]] -->\n");
    }

    #[test]
    fn doctype_system_id_empty_vs_missing_and_empty_name() {
        // HTML 4.01 Transitional/Frameset with empty or missing system ID -> quirks.
        let empty_sys = parse(r#"<!DOCTYPE HTML PUBLIC "-//W3C//DTD HTML 4.01 Transitional//" "">"#);
        assert!(empty_sys.quirks_mode && !empty_sys.limited_quirks_mode);
        let missing_sys = parse(r#"<!DOCTYPE HTML PUBLIC "-//W3C//DTD HTML 4.01 Frameset//">"#);
        assert!(missing_sys.quirks_mode && !missing_sys.limited_quirks_mode);
        // Non-empty system ID -> limited-quirks.
        let nonempty_sys = parse(r#"<!DOCTYPE HTML PUBLIC "-//W3C//DTD HTML 4.01 Frameset//" "x">"#);
        assert!(!nonempty_sys.quirks_mode && nonempty_sys.limited_quirks_mode);
        // Empty public and system IDs on HTML5 doctype -> no-quirks (standards mode).
        let empty_ids = parse(r#"<!doctype html PUBLIC "" "">"#);
        assert!(!empty_ids.quirks_mode && !empty_ids.limited_quirks_mode);
        // Missing doctype name -> empty string in DOM, quirks mode.
        let no_name = parse("<!doctype>");
        assert!(no_name.quirks_mode);
        assert!(matches!(
            &no_name.node(no_name.children(Document::ROOT)[0]).data,
            crate::NodeData::Doctype { name, .. } if name.is_empty()
        ));
    }

    #[test]
    fn misnested_form_in_template_and_head_noscript() {
        let doc = parse("<div>A<template><br>BC<form>D<div>E</form>F</div>G</template>H</div>");
        let div = doc.find_element("div").unwrap();
        assert_eq!(doc.inner_html(div), "A<template><br>BC<form>D<div>E</div></form>FG</template>H");

        // In head noscript with scripting off, stray <head> start tag is ignored.
        let doc = parse("<!DOCTYPE html><head><noscript><head><style></style>");
        let noscript = doc.find_element("noscript").unwrap();
        let first = doc.children(noscript)[0];
        assert!(doc.element(first).is_some_and(|e| e.is_html("style")));
    }
}
