//! The HTML tokenizer: the state machine from spec section 13.2.5.
//!
//! Every state of the spec is here under its own name, except the character
//! reference states (13.2.5.77 to 13.2.5.84), which are one routine because
//! they never have to wait for input. Parse errors are not reported; the
//! tokenizer always recovers the way the spec says to. Runs of characters come
//! out as one [`Token::Text`].

use crate::entities;
use std::borrow::Cow;
use std::collections::{HashSet, VecDeque};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Attribute {
    /// The qualified name (`xlink:href`).
    pub name: String,
    pub value: String,
    /// The namespace URL, for attributes set with a namespace (DOM 4.9.2).
    /// The local name is then what follows the prefix.
    pub ns: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Tag {
    pub name: String,
    pub attrs: Vec<Attribute>,
    pub self_closing: bool,
}

impl Tag {
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs.iter().find(|a| a.name == name).map(|a| a.value.as_str())
    }
}

/// `None` is the spec's "missing", which differs from the empty string.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Doctype {
    pub name: Option<String>,
    pub public_id: Option<String>,
    pub system_id: Option<String>,
    pub force_quirks: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Token {
    Doctype(Doctype),
    StartTag(Tag),
    EndTag(Tag),
    Comment(String),
    /// `<?target data?>`, a recent addition to the HTML syntax.
    ProcessingInstruction {
        target: String,
        data: String,
    },
    /// A run of character tokens. May contain U+0000: the tree builder decides
    /// what happens to those.
    Text(String),
    Eof,
}

/// The tokenizer states, named as in the spec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Data,
    Rcdata,
    Rawtext,
    ScriptData,
    Plaintext,
    TagOpen,
    EndTagOpen,
    TagName,
    RcdataLessThanSign,
    RcdataEndTagOpen,
    RcdataEndTagName,
    RawtextLessThanSign,
    RawtextEndTagOpen,
    RawtextEndTagName,
    ScriptDataLessThanSign,
    ScriptDataEndTagOpen,
    ScriptDataEndTagName,
    ScriptDataEscapeStart,
    ScriptDataEscapeStartDash,
    ScriptDataEscaped,
    ScriptDataEscapedDash,
    ScriptDataEscapedDashDash,
    ScriptDataEscapedLessThanSign,
    ScriptDataEscapedEndTagOpen,
    ScriptDataEscapedEndTagName,
    ScriptDataDoubleEscapeStart,
    ScriptDataDoubleEscaped,
    ScriptDataDoubleEscapedDash,
    ScriptDataDoubleEscapedDashDash,
    ScriptDataDoubleEscapedLessThanSign,
    ScriptDataDoubleEscapeEnd,
    BeforeAttributeName,
    AttributeName,
    AfterAttributeName,
    BeforeAttributeValue,
    AttributeValueDoubleQuoted,
    AttributeValueSingleQuoted,
    AttributeValueUnquoted,
    AfterAttributeValueQuoted,
    SelfClosingStartTag,
    BogusComment,
    MarkupDeclarationOpen,
    CommentStart,
    CommentStartDash,
    Comment,
    CommentLessThanSign,
    CommentLessThanSignBang,
    CommentLessThanSignBangDash,
    CommentLessThanSignBangDashDash,
    CommentEndDash,
    CommentEnd,
    CommentEndBang,
    Doctype,
    BeforeDoctypeName,
    DoctypeName,
    AfterDoctypeName,
    AfterDoctypePublicKeyword,
    BeforeDoctypePublicIdentifier,
    DoctypePublicIdentifierDoubleQuoted,
    DoctypePublicIdentifierSingleQuoted,
    AfterDoctypePublicIdentifier,
    BetweenDoctypePublicAndSystemIdentifiers,
    AfterDoctypeSystemKeyword,
    BeforeDoctypeSystemIdentifier,
    DoctypeSystemIdentifierDoubleQuoted,
    DoctypeSystemIdentifierSingleQuoted,
    AfterDoctypeSystemIdentifier,
    BogusDoctype,
    CdataSection,
    CdataSectionBracket,
    CdataSectionEnd,
    ProcessingInstructionOpen,
    ProcessingInstructionTarget,
    AfterProcessingInstructionTarget,
    ProcessingInstructionData,
    ProcessingInstructionQuestionable,
}

fn is_space(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\x0C' | ' ')
}

pub struct Tokenizer<'a> {
    input: Cow<'a, str>,
    pos: usize,
    prev_pos: usize,
    pub state: State,
    text: String,
    tag: Tag,
    is_end_tag: bool,
    attr_name: String,
    attr_value: String,
    in_attr: bool,
    comment: String,
    doctype: Doctype,
    pi_target: String,
    pi_data: String,
    /// The spec's temporary buffer.
    temp: String,
    last_start_tag: String,
    allow_cdata: bool,
    queue: VecDeque<Token>,
    done: bool,
    /// Names of the current tag's attributes, filled only once it has many,
    /// so that the duplicate check stays linear on huge attribute lists.
    attr_names: HashSet<String>,
    /// Recycled `Tag` buffer returned by the tree builder to avoid reallocating
    /// `name` and `attrs` on every start/end tag.
    spare_tag: Option<Tag>,
}

impl<'a> Tokenizer<'a> {
    pub fn new(input: &'a str) -> Self {
        // Preprocessing the input stream (13.2.3.5): normalise newlines.
        // Zero-copy borrow when input contains no CR bytes (the common case).
        let normalized = if input.as_bytes().contains(&b'\r') {
            let mut s = String::with_capacity(input.len());
            let bytes = input.as_bytes();
            let mut i = 0;
            let mut start = 0;
            while i < bytes.len() {
                if bytes[i] == b'\r' {
                    s.push_str(&input[start..i]);
                    s.push('\n');
                    i += 1;
                    if i < bytes.len() && bytes[i] == b'\n' {
                        i += 1;
                    }
                    start = i;
                } else {
                    i += 1;
                }
            }
            s.push_str(&input[start..]);
            Cow::Owned(s)
        } else {
            Cow::Borrowed(input)
        };
        Tokenizer {
            input: normalized,
            pos: 0,
            prev_pos: 0,
            state: State::Data,
            text: String::new(),
            tag: Tag::default(),
            is_end_tag: false,
            attr_name: String::new(),
            attr_value: String::new(),
            in_attr: false,
            comment: String::new(),
            doctype: Doctype::default(),
            pi_target: String::new(),
            pi_data: String::new(),
            temp: String::new(),
            last_start_tag: String::new(),
            allow_cdata: false,
            queue: VecDeque::new(),
            done: false,
            attr_names: HashSet::new(),
            spare_tag: None,
        }
    }

    /// Return a consumed `Tag` so the tokenizer can reuse its `name` and
    /// `attrs` heap buffers for the next tag.
    pub(crate) fn recycle_tag(&mut self, mut tag: Tag) {
        tag.name.clear();
        tag.attrs.clear();
        tag.self_closing = false;
        self.spare_tag = Some(tag);
    }

    /// Used by the tree builder for `<title>`, `<script>` and friends.
    pub fn set_state(&mut self, state: State) {
        self.state = state;
    }

    /// Pretend a start tag with this name was the last one emitted, which is
    /// what makes `</name>` an "appropriate end tag" in the RCDATA, RAWTEXT
    /// and script data states. For fragment parsing and tests.
    pub fn set_last_start_tag(&mut self, name: &str) {
        self.last_start_tag = name.to_string();
    }

    /// Whether `<![CDATA[` opens a CDATA section: true while the tree
    /// builder's adjusted current node is not an HTML element. The tree
    /// builder updates this before asking for each token.
    pub fn set_allow_cdata(&mut self, allow: bool) {
        self.allow_cdata = allow;
    }

    pub fn next_token(&mut self) -> Token {
        loop {
            if let Some(token) = self.queue.pop_front() {
                return token;
            }
            if self.done {
                return Token::Eof;
            }
            self.step();
        }
    }

    #[inline(always)]
    fn consume(&mut self) -> Option<char> {
        self.prev_pos = self.pos;
        let bytes = self.input.as_bytes();
        if self.pos >= bytes.len() {
            return None;
        }
        let b = bytes[self.pos];
        if b < 128 {
            self.pos += 1;
            Some(b as char)
        } else {
            let c = self.input[self.pos..].chars().next()?;
            self.pos += c.len_utf8();
            Some(c)
        }
    }

    #[inline(always)]
    fn reconsume(&mut self, state: State) {
        self.pos = self.prev_pos;
        self.state = state;
    }

    fn lookahead_is(&self, word: &str, ignore_case: bool) -> bool {
        let rest = &self.input.as_bytes()[self.pos..];
        let w = word.as_bytes();
        if rest.len() < w.len() {
            return false;
        }
        if ignore_case {
            rest[..w.len()].eq_ignore_ascii_case(w)
        } else {
            &rest[..w.len()] == w
        }
    }

    /// Append UTF-8 slice starting at `self.prev_pos` up to (not including) the
    /// first ASCII stop byte to `self.text`.
    #[inline]
    fn copy_text_until_1(&mut self, s0: u8) {
        let bytes = self.input.as_bytes();
        let mut end = self.pos;
        while end < bytes.len() && bytes[end] != s0 {
            end += 1;
        }
        self.text.push_str(&self.input[self.prev_pos..end]);
        self.pos = end;
    }

    #[inline]
    fn copy_text_until_2(&mut self, s0: u8, s1: u8) {
        let bytes = self.input.as_bytes();
        let mut end = self.pos;
        while end < bytes.len() {
            let b = bytes[end];
            if b == s0 || b == s1 {
                break;
            }
            end += 1;
        }
        self.text.push_str(&self.input[self.prev_pos..end]);
        self.pos = end;
    }

    #[inline]
    fn copy_text_until_3(&mut self, s0: u8, s1: u8, s2: u8) {
        let bytes = self.input.as_bytes();
        let mut end = self.pos;
        while end < bytes.len() {
            let b = bytes[end];
            if b == s0 || b == s1 || b == s2 {
                break;
            }
            end += 1;
        }
        self.text.push_str(&self.input[self.prev_pos..end]);
        self.pos = end;
    }

    fn flush_text(&mut self) {
        if !self.text.is_empty() {
            self.queue.push_back(Token::Text(std::mem::take(&mut self.text)));
        }
    }

    fn emit(&mut self, token: Token) {
        self.flush_text();
        self.queue.push_back(token);
    }

    fn emit_eof(&mut self) {
        self.flush_text();
        self.queue.push_back(Token::Eof);
        self.done = true;
    }

    fn start_tag(&mut self, end: bool) {
        self.tag = self.spare_tag.take().unwrap_or_default();
        self.tag.name.clear();
        self.tag.attrs.clear();
        self.tag.self_closing = false;
        self.is_end_tag = end;
        self.in_attr = false;
        self.attr_name.clear();
        self.attr_value.clear();
        self.attr_names.clear();
    }

    fn start_attr(&mut self) {
        self.finish_attr();
        self.in_attr = true;
    }

    fn finish_attr(&mut self) {
        if !self.in_attr {
            return;
        }
        self.in_attr = false;
        let name = std::mem::take(&mut self.attr_name);
        let value = std::mem::take(&mut self.attr_value);
        // duplicate-attribute: the first one wins. A linear scan is fastest
        // for the usual handful of attributes; past that, a set.
        const SCAN_LIMIT: usize = 16;
        let duplicate = if self.tag.attrs.len() < SCAN_LIMIT {
            self.tag.attrs.iter().any(|a| a.name == name)
        } else {
            if self.attr_names.is_empty() {
                self.attr_names.extend(self.tag.attrs.iter().map(|a| a.name.clone()));
            }
            !self.attr_names.insert(name.clone())
        };
        if !duplicate {
            self.tag.attrs.push(Attribute { name, value, ns: None });
        }
    }

    fn emit_tag(&mut self) {
        self.finish_attr();
        let tag = std::mem::take(&mut self.tag);
        if self.is_end_tag {
            self.emit(Token::EndTag(tag));
        } else {
            self.last_start_tag.clone_from(&tag.name);
            self.emit(Token::StartTag(tag));
        }
    }

    fn emit_comment(&mut self) {
        let comment = std::mem::take(&mut self.comment);
        self.emit(Token::Comment(comment));
    }

    fn emit_doctype(&mut self) {
        let doctype = std::mem::take(&mut self.doctype);
        self.emit(Token::Doctype(doctype));
    }

    fn emit_pi(&mut self) {
        let target = std::mem::take(&mut self.pi_target);
        let data = std::mem::take(&mut self.pi_data);
        self.emit(Token::ProcessingInstruction { target, data });
    }

    /// "Convert the temporary buffer to a comment": a processing instruction
    /// with a bad target becomes a bogus comment starting with `?`.
    fn temp_to_comment(&mut self) {
        self.comment.clear();
        self.comment.push('?');
        self.comment.push_str(&self.temp);
    }

    /// An "appropriate end tag token" is one named like the last start tag.
    fn appropriate_end_tag(&self) -> bool {
        self.is_end_tag && !self.last_start_tag.is_empty() && self.tag.name == self.last_start_tag
    }

    /// The RCDATA, RAWTEXT, script data and script data escaped end tag name
    /// states, which only differ in the state they fall back to.
    fn raw_end_tag_name(&mut self, c: Option<char>, fallback: State) {
        match c {
            Some(c) if is_space(c) && self.appropriate_end_tag() => self.state = State::BeforeAttributeName,
            Some('/') if self.appropriate_end_tag() => self.state = State::SelfClosingStartTag,
            Some('>') if self.appropriate_end_tag() => {
                self.state = State::Data;
                self.emit_tag();
            }
            Some(c) if c.is_ascii_alphabetic() => {
                self.tag.name.push(c.to_ascii_lowercase());
                self.temp.push(c);
            }
            _ => {
                self.text.push_str("</");
                let temp = std::mem::take(&mut self.temp);
                self.text.push_str(&temp);
                self.reconsume(fallback);
            }
        }
    }

    /// The doctype was cut short: set force-quirks, emit it, then EOF.
    fn doctype_eof(&mut self) {
        self.doctype.force_quirks = true;
        self.emit_doctype();
        self.emit_eof();
    }

    /// One step of the state machine.
    fn step(&mut self) {
        use State::*;
        let c = self.consume();
        match self.state {
            Data => match c {
                Some('&') => self.char_ref(false),
                Some('<') => self.state = TagOpen,
                Some(_) => {
                    // U+0000 is emitted as is; the tree builder deals with it.
                    self.copy_text_until_2(b'&', b'<');
                }
                None => self.emit_eof(),
            },
            Rcdata => match c {
                Some('&') => self.char_ref(false),
                Some('<') => self.state = RcdataLessThanSign,
                Some('\0') => self.text.push('\u{FFFD}'),
                Some(_) => {
                    self.copy_text_until_3(b'&', b'<', 0);
                }
                None => self.emit_eof(),
            },
            Rawtext | ScriptData => match c {
                Some('<') => {
                    self.state = if self.state == Rawtext { RawtextLessThanSign } else { ScriptDataLessThanSign }
                }
                Some('\0') => self.text.push('\u{FFFD}'),
                Some(_) => {
                    self.copy_text_until_2(b'<', 0);
                }
                None => self.emit_eof(),
            },
            Plaintext => match c {
                Some('\0') => self.text.push('\u{FFFD}'),
                Some(_) => {
                    self.copy_text_until_1(0);
                }
                None => self.emit_eof(),
            },
            TagOpen => match c {
                Some('!') => self.state = MarkupDeclarationOpen,
                Some('/') => self.state = EndTagOpen,
                Some(c) if c.is_ascii_alphabetic() => {
                    self.start_tag(false);
                    self.reconsume(TagName);
                }
                Some('?') => {
                    self.temp.clear();
                    self.state = ProcessingInstructionOpen;
                }
                None => {
                    self.text.push('<');
                    self.emit_eof();
                }
                Some(_) => {
                    self.text.push('<');
                    self.reconsume(Data);
                }
            },
            EndTagOpen => match c {
                Some(c) if c.is_ascii_alphabetic() => {
                    self.start_tag(true);
                    self.reconsume(TagName);
                }
                Some('>') => self.state = Data,
                None => {
                    self.text.push_str("</");
                    self.emit_eof();
                }
                Some(_) => {
                    self.comment.clear();
                    self.reconsume(BogusComment);
                }
            },
            TagName => match c {
                Some(c) if is_space(c) => self.state = BeforeAttributeName,
                Some('/') => self.state = SelfClosingStartTag,
                Some('>') => {
                    self.state = Data;
                    self.emit_tag();
                }
                Some('\0') => self.tag.name.push('\u{FFFD}'),
                Some(c) if matches!(c, 'a'..='z' | '0'..='9' | '-') => {
                    let bytes = self.input.as_bytes();
                    let mut end = self.pos;
                    while end < bytes.len() && matches!(bytes[end], b'a'..=b'z' | b'0'..=b'9' | b'-') {
                        end += 1;
                    }
                    self.tag.name.push_str(&self.input[self.prev_pos..end]);
                    if end < bytes.len() {
                        match bytes[end] {
                            b'>' => {
                                self.pos = end + 1;
                                self.state = Data;
                                self.emit_tag();
                            }
                            b' ' | b'\t' | b'\n' | 0x0C => {
                                self.pos = end + 1;
                                self.state = BeforeAttributeName;
                            }
                            b'/' => {
                                self.pos = end + 1;
                                self.state = SelfClosingStartTag;
                            }
                            _ => self.pos = end,
                        }
                    } else {
                        self.pos = end;
                    }
                }
                Some(c) => self.tag.name.push(c.to_ascii_lowercase()),
                None => self.emit_eof(),
            },
            RcdataLessThanSign | RawtextLessThanSign => {
                let (open, back) = if self.state == RcdataLessThanSign {
                    (RcdataEndTagOpen, Rcdata)
                } else {
                    (RawtextEndTagOpen, Rawtext)
                };
                match c {
                    Some('/') => {
                        self.temp.clear();
                        self.state = open;
                    }
                    _ => {
                        self.text.push('<');
                        self.reconsume(back);
                    }
                }
            }
            RcdataEndTagOpen | RawtextEndTagOpen | ScriptDataEndTagOpen | ScriptDataEscapedEndTagOpen => {
                let (name, back) = match self.state {
                    RcdataEndTagOpen => (RcdataEndTagName, Rcdata),
                    RawtextEndTagOpen => (RawtextEndTagName, Rawtext),
                    ScriptDataEndTagOpen => (ScriptDataEndTagName, ScriptData),
                    _ => (ScriptDataEscapedEndTagName, ScriptDataEscaped),
                };
                match c {
                    Some(c) if c.is_ascii_alphabetic() => {
                        self.start_tag(true);
                        self.reconsume(name);
                    }
                    _ => {
                        self.text.push_str("</");
                        self.reconsume(back);
                    }
                }
            }
            RcdataEndTagName => self.raw_end_tag_name(c, Rcdata),
            RawtextEndTagName => self.raw_end_tag_name(c, Rawtext),
            ScriptDataEndTagName => self.raw_end_tag_name(c, ScriptData),
            ScriptDataEscapedEndTagName => self.raw_end_tag_name(c, ScriptDataEscaped),
            ScriptDataLessThanSign => match c {
                Some('/') => {
                    self.temp.clear();
                    self.state = ScriptDataEndTagOpen;
                }
                Some('!') => {
                    self.text.push_str("<!");
                    self.state = ScriptDataEscapeStart;
                }
                _ => {
                    self.text.push('<');
                    self.reconsume(ScriptData);
                }
            },
            ScriptDataEscapeStart => match c {
                Some('-') => {
                    self.text.push('-');
                    self.state = ScriptDataEscapeStartDash;
                }
                _ => self.reconsume(ScriptData),
            },
            ScriptDataEscapeStartDash => match c {
                Some('-') => {
                    self.text.push('-');
                    self.state = ScriptDataEscapedDashDash;
                }
                _ => self.reconsume(ScriptData),
            },
            ScriptDataEscaped => match c {
                Some('-') => {
                    self.text.push('-');
                    self.state = ScriptDataEscapedDash;
                }
                Some('<') => self.state = ScriptDataEscapedLessThanSign,
                Some('\0') => self.text.push('\u{FFFD}'),
                Some(_) => {
                    self.copy_text_until_3(b'-', b'<', 0);
                }
                None => self.emit_eof(),
            },
            ScriptDataEscapedDash => match c {
                Some('-') => {
                    self.text.push('-');
                    self.state = ScriptDataEscapedDashDash;
                }
                Some('<') => self.state = ScriptDataEscapedLessThanSign,
                Some('\0') => {
                    self.text.push('\u{FFFD}');
                    self.state = ScriptDataEscaped;
                }
                Some(c) => {
                    self.text.push(c);
                    self.state = ScriptDataEscaped;
                }
                None => self.emit_eof(),
            },
            ScriptDataEscapedDashDash => match c {
                Some('-') => self.text.push('-'),
                Some('<') => self.state = ScriptDataEscapedLessThanSign,
                Some('>') => {
                    self.text.push('>');
                    self.state = ScriptData;
                }
                Some('\0') => {
                    self.text.push('\u{FFFD}');
                    self.state = ScriptDataEscaped;
                }
                Some(c) => {
                    self.text.push(c);
                    self.state = ScriptDataEscaped;
                }
                None => self.emit_eof(),
            },
            ScriptDataEscapedLessThanSign => match c {
                Some('/') => {
                    self.temp.clear();
                    self.state = ScriptDataEscapedEndTagOpen;
                }
                Some(c) if c.is_ascii_alphabetic() => {
                    self.temp.clear();
                    self.text.push('<');
                    self.reconsume(ScriptDataDoubleEscapeStart);
                }
                _ => {
                    self.text.push('<');
                    self.reconsume(ScriptDataEscaped);
                }
            },
            ScriptDataDoubleEscapeStart | ScriptDataDoubleEscapeEnd => {
                // After "<script" (start) or "</script" (end) inside an escaped
                // section, switch between escaped and double escaped.
                let (if_script, otherwise) = if self.state == ScriptDataDoubleEscapeStart {
                    (ScriptDataDoubleEscaped, ScriptDataEscaped)
                } else {
                    (ScriptDataEscaped, ScriptDataDoubleEscaped)
                };
                match c {
                    Some(c) if is_space(c) || c == '/' || c == '>' => {
                        self.state = if self.temp == "script" { if_script } else { otherwise };
                        self.text.push(c);
                    }
                    Some(c) if c.is_ascii_alphabetic() => {
                        self.temp.push(c.to_ascii_lowercase());
                        self.text.push(c);
                    }
                    _ => self.reconsume(otherwise),
                }
            }
            ScriptDataDoubleEscaped => match c {
                Some('-') => {
                    self.text.push('-');
                    self.state = ScriptDataDoubleEscapedDash;
                }
                Some('<') => {
                    self.text.push('<');
                    self.state = ScriptDataDoubleEscapedLessThanSign;
                }
                Some('\0') => self.text.push('\u{FFFD}'),
                Some(_) => {
                    self.copy_text_until_3(b'-', b'<', 0);
                }
                None => self.emit_eof(),
            },
            ScriptDataDoubleEscapedDash => match c {
                Some('-') => {
                    self.text.push('-');
                    self.state = ScriptDataDoubleEscapedDashDash;
                }
                Some('<') => {
                    self.text.push('<');
                    self.state = ScriptDataDoubleEscapedLessThanSign;
                }
                Some('\0') => {
                    self.text.push('\u{FFFD}');
                    self.state = ScriptDataDoubleEscaped;
                }
                Some(c) => {
                    self.text.push(c);
                    self.state = ScriptDataDoubleEscaped;
                }
                None => self.emit_eof(),
            },
            ScriptDataDoubleEscapedDashDash => match c {
                Some('-') => self.text.push('-'),
                Some('<') => {
                    self.text.push('<');
                    self.state = ScriptDataDoubleEscapedLessThanSign;
                }
                Some('>') => {
                    self.text.push('>');
                    self.state = ScriptData;
                }
                Some('\0') => {
                    self.text.push('\u{FFFD}');
                    self.state = ScriptDataDoubleEscaped;
                }
                Some(c) => {
                    self.text.push(c);
                    self.state = ScriptDataDoubleEscaped;
                }
                None => self.emit_eof(),
            },
            ScriptDataDoubleEscapedLessThanSign => match c {
                Some('/') => {
                    self.temp.clear();
                    self.text.push('/');
                    self.state = ScriptDataDoubleEscapeEnd;
                }
                _ => self.reconsume(ScriptDataDoubleEscaped),
            },
            BeforeAttributeName => match c {
                Some(c) if is_space(c) => {
                    let bytes = self.input.as_bytes();
                    while self.pos < bytes.len() && matches!(bytes[self.pos], b' ' | b'\t' | b'\n' | 0x0C) {
                        self.pos += 1;
                    }
                }
                Some('/' | '>') | None => self.reconsume(AfterAttributeName),
                Some('=') => {
                    // unexpected-equals-sign-before-attribute-name
                    self.start_attr();
                    self.attr_name.push('=');
                    self.state = AttributeName;
                }
                Some(_) => {
                    self.start_attr();
                    self.reconsume(AttributeName);
                }
            },
            AttributeName => match c {
                Some(c) if is_space(c) => self.reconsume(AfterAttributeName),
                Some('/' | '>') | None => self.reconsume(AfterAttributeName),
                Some('=') => self.state = BeforeAttributeValue,
                Some('\0') => self.attr_name.push('\u{FFFD}'),
                Some(c) if matches!(c, 'a'..='z' | '0'..='9' | '-' | '_' | ':') => {
                    let bytes = self.input.as_bytes();
                    let mut end = self.pos;
                    while end < bytes.len() && matches!(bytes[end], b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b':') {
                        end += 1;
                    }
                    self.attr_name.push_str(&self.input[self.prev_pos..end]);
                    if end < bytes.len() {
                        match bytes[end] {
                            b'=' => {
                                self.pos = end + 1;
                                self.state = BeforeAttributeValue;
                            }
                            b'>' => {
                                self.pos = end + 1;
                                self.state = Data;
                                self.emit_tag();
                            }
                            b'/' => {
                                self.pos = end + 1;
                                self.state = SelfClosingStartTag;
                            }
                            b' ' | b'\t' | b'\n' | 0x0C => {
                                self.pos = end + 1;
                                self.state = AfterAttributeName;
                            }
                            _ => self.pos = end,
                        }
                    } else {
                        self.pos = end;
                    }
                }
                Some(c) => self.attr_name.push(c.to_ascii_lowercase()),
            },
            AfterAttributeName => match c {
                Some(c) if is_space(c) => {}
                Some('/') => self.state = SelfClosingStartTag,
                Some('=') => self.state = BeforeAttributeValue,
                Some('>') => {
                    self.state = Data;
                    self.emit_tag();
                }
                None => self.emit_eof(),
                Some(_) => {
                    self.start_attr();
                    self.reconsume(AttributeName);
                }
            },
            BeforeAttributeValue => match c {
                Some(c) if is_space(c) => {}
                Some('"') => self.state = AttributeValueDoubleQuoted,
                Some('\'') => self.state = AttributeValueSingleQuoted,
                Some('>') => {
                    // missing-attribute-value
                    self.state = Data;
                    self.emit_tag();
                }
                _ => self.reconsume(AttributeValueUnquoted),
            },
            AttributeValueDoubleQuoted | AttributeValueSingleQuoted => {
                let (quote, quote_b) = if self.state == AttributeValueDoubleQuoted { ('"', b'"') } else { ('\'', b'\'') };
                match c {
                    Some(c) if c == quote => self.state = AfterAttributeValueQuoted,
                    Some('&') => self.char_ref(true),
                    Some('\0') => self.attr_value.push('\u{FFFD}'),
                    Some(_) => {
                        let bytes = self.input.as_bytes();
                        let mut end = self.pos;
                        while end < bytes.len() {
                            let b = bytes[end];
                            if b == quote_b || b == b'&' || b == 0 {
                                break;
                            }
                            end += 1;
                        }
                        self.attr_value.push_str(&self.input[self.prev_pos..end]);
                        if end < bytes.len() && bytes[end] == quote_b {
                            match bytes.get(end + 1) {
                                Some(b' ' | b'\t' | b'\n' | 0x0C) => {
                                    self.pos = end + 2;
                                    self.state = BeforeAttributeName;
                                }
                                Some(b'>') => {
                                    self.pos = end + 2;
                                    self.state = Data;
                                    self.emit_tag();
                                }
                                _ => {
                                    self.pos = end + 1;
                                    self.state = AfterAttributeValueQuoted;
                                }
                            }
                        } else {
                            self.pos = end;
                        }
                    }
                    None => self.emit_eof(),
                }
            }
            AttributeValueUnquoted => match c {
                Some(c) if is_space(c) => self.state = BeforeAttributeName,
                Some('&') => self.char_ref(true),
                Some('>') => {
                    self.state = Data;
                    self.emit_tag();
                }
                Some('\0') => self.attr_value.push('\u{FFFD}'),
                Some(_) => {
                    let bytes = self.input.as_bytes();
                    let mut end = self.pos;
                    while end < bytes.len()
                        && !matches!(bytes[end], b' ' | b'\t' | b'\n' | 0x0C | b'&' | b'>' | 0)
                    {
                        end += 1;
                    }
                    self.attr_value.push_str(&self.input[self.prev_pos..end]);
                    if end < bytes.len() {
                        match bytes[end] {
                            b' ' | b'\t' | b'\n' | 0x0C => {
                                self.pos = end + 1;
                                self.state = BeforeAttributeName;
                            }
                            b'>' => {
                                self.pos = end + 1;
                                self.state = Data;
                                self.emit_tag();
                            }
                            _ => self.pos = end,
                        }
                    } else {
                        self.pos = end;
                    }
                }
                None => self.emit_eof(),
            },
            AfterAttributeValueQuoted => match c {
                Some(c) if is_space(c) => self.state = BeforeAttributeName,
                Some('/') => self.state = SelfClosingStartTag,
                Some('>') => {
                    self.state = Data;
                    self.emit_tag();
                }
                None => self.emit_eof(),
                Some(_) => self.reconsume(BeforeAttributeName),
            },
            SelfClosingStartTag => match c {
                Some('>') => {
                    self.tag.self_closing = true;
                    self.state = Data;
                    self.emit_tag();
                }
                None => self.emit_eof(),
                Some(_) => self.reconsume(BeforeAttributeName),
            },
            BogusComment => match c {
                Some('>') => {
                    self.state = Data;
                    self.emit_comment();
                }
                Some('\0') => self.comment.push('\u{FFFD}'),
                Some(_) => {
                    let bytes = self.input.as_bytes();
                    let mut end = self.pos;
                    while end < bytes.len() && bytes[end] != b'>' && bytes[end] != 0 {
                        end += 1;
                    }
                    self.comment.push_str(&self.input[self.prev_pos..end]);
                    if end < bytes.len() && bytes[end] == b'>' {
                        self.pos = end + 1;
                        self.state = Data;
                        self.emit_comment();
                    } else {
                        self.pos = end;
                    }
                }
                None => {
                    self.emit_comment();
                    self.emit_eof();
                }
            },
            MarkupDeclarationOpen => {
                self.pos = self.prev_pos; // look at the input after "<!" without consuming
                if self.lookahead_is("--", false) {
                    self.pos += 2;
                    self.comment.clear();
                    self.state = CommentStart;
                } else if self.lookahead_is("doctype", true) {
                    self.pos += 7;
                    self.state = Doctype;
                } else if self.lookahead_is("[CDATA[", false) {
                    if !self.text.is_empty() {
                        // Whether this is a CDATA section depends on the tree
                        // builder's adjusted current node, and the text before
                        // it can still change that node (by reconstructing
                        // formatting elements). Hand the text over first and
                        // come back to this state on the next call.
                        self.flush_text();
                        return;
                    }
                    self.pos += 7;
                    if self.allow_cdata {
                        self.state = CdataSection;
                    } else {
                        // cdata-in-html-content
                        self.comment.clear();
                        self.comment.push_str("[CDATA[");
                        self.state = BogusComment;
                    }
                } else {
                    // incorrectly-opened-comment
                    self.comment.clear();
                    self.state = BogusComment;
                }
            }
            CommentStart => match c {
                Some('-') => self.state = CommentStartDash,
                Some('>') => {
                    // abrupt-closing-of-empty-comment
                    self.state = Data;
                    self.emit_comment();
                }
                _ => self.reconsume(Comment),
            },
            CommentStartDash => match c {
                Some('-') => self.state = CommentEnd,
                Some('>') => {
                    self.state = Data;
                    self.emit_comment();
                }
                None => {
                    self.emit_comment();
                    self.emit_eof();
                }
                Some(_) => {
                    self.comment.push('-');
                    self.reconsume(Comment);
                }
            },
            Comment => match c {
                Some('<') => {
                    self.comment.push('<');
                    self.state = CommentLessThanSign;
                }
                Some('-') => self.state = CommentEndDash,
                Some('\0') => self.comment.push('\u{FFFD}'),
                Some(_) => {
                    let bytes = self.input.as_bytes();
                    let mut end = self.pos;
                    while end < bytes.len() {
                        let b = bytes[end];
                        if b == b'<' || b == b'-' || b == 0 {
                            break;
                        }
                        end += 1;
                    }
                    self.comment.push_str(&self.input[self.prev_pos..end]);
                    self.pos = end;
                }
                None => {
                    self.emit_comment();
                    self.emit_eof();
                }
            },
            CommentLessThanSign => match c {
                Some('!') => {
                    self.comment.push('!');
                    self.state = CommentLessThanSignBang;
                }
                Some('<') => self.comment.push('<'),
                _ => self.reconsume(Comment),
            },
            CommentLessThanSignBang => match c {
                Some('-') => self.state = CommentLessThanSignBangDash,
                _ => self.reconsume(Comment),
            },
            CommentLessThanSignBangDash => match c {
                Some('-') => self.state = CommentLessThanSignBangDashDash,
                _ => self.reconsume(CommentEndDash),
            },
            // The only difference between "<!--" inside a comment and not is
            // the nested-comment parse error.
            CommentLessThanSignBangDashDash => self.reconsume(CommentEnd),
            CommentEndDash => match c {
                Some('-') => self.state = CommentEnd,
                None => {
                    self.emit_comment();
                    self.emit_eof();
                }
                Some(_) => {
                    self.comment.push('-');
                    self.reconsume(Comment);
                }
            },
            CommentEnd => match c {
                Some('>') => {
                    self.state = Data;
                    self.emit_comment();
                }
                Some('!') => self.state = CommentEndBang,
                Some('-') => self.comment.push('-'),
                None => {
                    self.emit_comment();
                    self.emit_eof();
                }
                Some(_) => {
                    self.comment.push_str("--");
                    self.reconsume(Comment);
                }
            },
            CommentEndBang => match c {
                Some('-') => {
                    self.comment.push_str("--!");
                    self.state = CommentEndDash;
                }
                Some('>') => {
                    // incorrectly-closed-comment
                    self.state = Data;
                    self.emit_comment();
                }
                None => {
                    self.emit_comment();
                    self.emit_eof();
                }
                Some(_) => {
                    self.comment.push_str("--!");
                    self.reconsume(Comment);
                }
            },
            Doctype => match c {
                Some(c) if is_space(c) => self.state = BeforeDoctypeName,
                Some('>') => self.reconsume(BeforeDoctypeName),
                None => {
                    self.doctype = crate::tokenizer::Doctype::default();
                    self.doctype_eof();
                }
                Some(_) => self.reconsume(BeforeDoctypeName),
            },
            BeforeDoctypeName => {
                self.doctype = crate::tokenizer::Doctype::default();
                match c {
                    Some(c) if is_space(c) => {}
                    Some('>') => {
                        // missing-doctype-name
                        self.doctype.force_quirks = true;
                        self.state = Data;
                        self.emit_doctype();
                    }
                    None => self.doctype_eof(),
                    Some(c) => {
                        let c = if c == '\0' { '\u{FFFD}' } else { c.to_ascii_lowercase() };
                        self.doctype.name = Some(c.to_string());
                        self.state = DoctypeName;
                    }
                }
            }
            DoctypeName => match c {
                Some(c) if is_space(c) => self.state = AfterDoctypeName,
                Some('>') => {
                    self.state = Data;
                    self.emit_doctype();
                }
                None => self.doctype_eof(),
                Some(c) => {
                    let c = if c == '\0' { '\u{FFFD}' } else { c.to_ascii_lowercase() };
                    self.doctype.name.get_or_insert_with(String::new).push(c);
                }
            },
            AfterDoctypeName => match c {
                Some(c) if is_space(c) => {}
                Some('>') => {
                    self.state = Data;
                    self.emit_doctype();
                }
                None => self.doctype_eof(),
                Some(_) => {
                    self.pos = self.prev_pos;
                    if self.lookahead_is("public", true) {
                        self.pos += 6;
                        self.state = AfterDoctypePublicKeyword;
                    } else if self.lookahead_is("system", true) {
                        self.pos += 6;
                        self.state = AfterDoctypeSystemKeyword;
                    } else {
                        // invalid-character-sequence-after-doctype-name
                        self.doctype.force_quirks = true;
                        self.state = BogusDoctype;
                    }
                }
            },
            AfterDoctypePublicKeyword | BeforeDoctypePublicIdentifier => match c {
                Some(c) if is_space(c) => self.state = BeforeDoctypePublicIdentifier,
                Some('"') => {
                    self.doctype.public_id = Some(String::new());
                    self.state = DoctypePublicIdentifierDoubleQuoted;
                }
                Some('\'') => {
                    self.doctype.public_id = Some(String::new());
                    self.state = DoctypePublicIdentifierSingleQuoted;
                }
                Some('>') => {
                    // missing-doctype-public-identifier
                    self.doctype.force_quirks = true;
                    self.state = Data;
                    self.emit_doctype();
                }
                None => self.doctype_eof(),
                Some(_) => {
                    self.doctype.force_quirks = true;
                    self.reconsume(BogusDoctype);
                }
            },
            DoctypePublicIdentifierDoubleQuoted | DoctypePublicIdentifierSingleQuoted => {
                let quote = if self.state == DoctypePublicIdentifierDoubleQuoted { '"' } else { '\'' };
                match c {
                    Some(c) if c == quote => self.state = AfterDoctypePublicIdentifier,
                    Some('>') => {
                        // abrupt-doctype-public-identifier
                        self.doctype.force_quirks = true;
                        self.state = Data;
                        self.emit_doctype();
                    }
                    None => self.doctype_eof(),
                    Some(c) => {
                        let c = if c == '\0' { '\u{FFFD}' } else { c };
                        self.doctype.public_id.get_or_insert_with(String::new).push(c);
                    }
                }
            }
            AfterDoctypePublicIdentifier | BetweenDoctypePublicAndSystemIdentifiers => match c {
                Some(c) if is_space(c) => self.state = BetweenDoctypePublicAndSystemIdentifiers,
                Some('>') => {
                    self.state = Data;
                    self.emit_doctype();
                }
                Some('"') => {
                    self.doctype.system_id = Some(String::new());
                    self.state = DoctypeSystemIdentifierDoubleQuoted;
                }
                Some('\'') => {
                    self.doctype.system_id = Some(String::new());
                    self.state = DoctypeSystemIdentifierSingleQuoted;
                }
                None => self.doctype_eof(),
                Some(_) => {
                    self.doctype.force_quirks = true;
                    self.reconsume(BogusDoctype);
                }
            },
            AfterDoctypeSystemKeyword | BeforeDoctypeSystemIdentifier => match c {
                Some(c) if is_space(c) => self.state = BeforeDoctypeSystemIdentifier,
                Some('"') => {
                    self.doctype.system_id = Some(String::new());
                    self.state = DoctypeSystemIdentifierDoubleQuoted;
                }
                Some('\'') => {
                    self.doctype.system_id = Some(String::new());
                    self.state = DoctypeSystemIdentifierSingleQuoted;
                }
                Some('>') => {
                    // missing-doctype-system-identifier
                    self.doctype.force_quirks = true;
                    self.state = Data;
                    self.emit_doctype();
                }
                None => self.doctype_eof(),
                Some(_) => {
                    self.doctype.force_quirks = true;
                    self.reconsume(BogusDoctype);
                }
            },
            DoctypeSystemIdentifierDoubleQuoted | DoctypeSystemIdentifierSingleQuoted => {
                let quote = if self.state == DoctypeSystemIdentifierDoubleQuoted { '"' } else { '\'' };
                match c {
                    Some(c) if c == quote => self.state = AfterDoctypeSystemIdentifier,
                    Some('>') => {
                        // abrupt-doctype-system-identifier
                        self.doctype.force_quirks = true;
                        self.state = Data;
                        self.emit_doctype();
                    }
                    None => self.doctype_eof(),
                    Some(c) => {
                        let c = if c == '\0' { '\u{FFFD}' } else { c };
                        self.doctype.system_id.get_or_insert_with(String::new).push(c);
                    }
                }
            }
            AfterDoctypeSystemIdentifier => match c {
                Some(c) if is_space(c) => {}
                Some('>') => {
                    self.state = Data;
                    self.emit_doctype();
                }
                None => self.doctype_eof(),
                // unexpected-character-after-doctype-system-identifier: this
                // one does not set force-quirks.
                Some(_) => self.reconsume(BogusDoctype),
            },
            BogusDoctype => match c {
                Some('>') => {
                    self.state = Data;
                    self.emit_doctype();
                }
                None => {
                    self.emit_doctype();
                    self.emit_eof();
                }
                Some(_) => {}
            },
            CdataSection => match c {
                Some(']') => self.state = CdataSectionBracket,
                Some(_) => {
                    self.copy_text_until_1(b']');
                }
                None => self.emit_eof(),
            },
            CdataSectionBracket => match c {
                Some(']') => self.state = CdataSectionEnd,
                _ => {
                    self.text.push(']');
                    self.reconsume(CdataSection);
                }
            },
            CdataSectionEnd => match c {
                Some(']') => self.text.push(']'),
                Some('>') => self.state = Data,
                _ => {
                    self.text.push_str("]]");
                    self.reconsume(CdataSection);
                }
            },
            ProcessingInstructionOpen => match c {
                Some(c) if c.is_ascii_alphabetic() || c == '_' => self.reconsume(ProcessingInstructionTarget),
                None => self.emit_eof(),
                Some(_) => {
                    // invalid-first-character-of-processing-instruction-target
                    self.temp_to_comment();
                    self.reconsume(BogusComment);
                }
            },
            ProcessingInstructionTarget => match c {
                Some(c) if is_space(c) || c == '?' || c == '>' => {
                    if self.temp.eq_ignore_ascii_case("xml") || self.temp.eq_ignore_ascii_case("xml-stylesheet") {
                        // disallowed-processing-instruction-target
                        self.temp_to_comment();
                        self.reconsume(BogusComment);
                    } else {
                        self.pi_target = std::mem::take(&mut self.temp);
                        self.pi_data.clear();
                        self.reconsume(AfterProcessingInstructionTarget);
                    }
                }
                Some(c) if c.is_ascii_alphanumeric() || c == '-' || c == '_' => self.temp.push(c),
                None => self.emit_eof(),
                Some(_) => {
                    // invalid-processing-instruction-target
                    self.temp_to_comment();
                    self.reconsume(BogusComment);
                }
            },
            AfterProcessingInstructionTarget => match c {
                Some(c) if is_space(c) => {}
                _ => self.reconsume(ProcessingInstructionData),
            },
            ProcessingInstructionData => match c {
                Some('?') => self.state = ProcessingInstructionQuestionable,
                Some('>') => {
                    self.state = Data;
                    self.emit_pi();
                }
                None => self.emit_eof(),
                Some(c) => self.pi_data.push(c),
            },
            ProcessingInstructionQuestionable => match c {
                Some('>') => {
                    self.state = Data;
                    self.emit_pi();
                }
                None => self.emit_eof(),
                Some(_) => {
                    self.pi_data.push('?');
                    self.reconsume(ProcessingInstructionData);
                }
            },
        }
    }

    /// The character reference states (13.2.5.77 onwards), entered after an
    /// `&`. The result goes to the current attribute's value when "consumed as
    /// part of an attribute", else to the pending text; where the spec flushes
    /// the temporary buffer unchanged, the `&` alone is output and the rest is
    /// left for the return state, which treats those characters the same way.
    fn char_ref(&mut self, in_attribute: bool) {
        let bytes = self.input.as_bytes();
        match bytes.get(self.pos).copied() {
            Some(b'#') => {
                if let Some(c) = self.numeric_char_ref() {
                    if in_attribute {
                        self.attr_value.push(c);
                    } else {
                        self.text.push(c);
                    }
                    return;
                }
            }
            Some(b) if b.is_ascii_alphanumeric() => {
                // Named character reference state. Without a match this is the
                // ambiguous ampersand state, which just copies.
                let rest = &bytes[self.pos..];
                if let Some((len, value)) = entities::longest_match(rest) {
                    // "for historical reasons": `?a=1&copy=2` in an attribute.
                    let legacy_in_attr = in_attribute
                        && rest[len - 1] != b';'
                        && rest.get(len).is_some_and(|&n| n == b'=' || n.is_ascii_alphanumeric());
                    if !legacy_in_attr {
                        self.pos += len;
                        if in_attribute {
                            self.attr_value.push_str(value);
                        } else {
                            self.text.push_str(value);
                        }
                        return;
                    }
                }
            }
            _ => {}
        }
        if in_attribute {
            self.attr_value.push('&');
        } else {
            self.text.push('&');
        }
    }

    /// `&#123;` or `&#x7B;`, positioned at the `#`. None (and nothing
    /// consumed) when there are no digits.
    fn numeric_char_ref(&mut self) -> Option<char> {
        let bytes = self.input.as_bytes();
        let mut pos = self.pos + 1;
        let hex = matches!(bytes.get(pos), Some(b'x' | b'X'));
        if hex {
            pos += 1;
        }
        let radix = if hex { 16 } else { 10 };
        let mut code: u32 = 0;
        let digits_start = pos;
        while let Some(&b) = bytes.get(pos) {
            let Some(d) = (b as char).to_digit(radix) else { break };
            // Anything above U+10FFFF is replaced later; just do not overflow.
            code = code.saturating_mul(radix).saturating_add(d).min(0x11_0000);
            pos += 1;
        }
        if pos == digits_start {
            return None; // absence-of-digits-in-numeric-character-reference
        }
        if bytes.get(pos) == Some(&b';') {
            pos += 1;
        }
        self.pos = pos;
        Some(entities::numeric(code))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(html: &str) -> Vec<Token> {
        let mut t = Tokenizer::new(html);
        let mut out = Vec::new();
        loop {
            let tok = t.next_token();
            if tok == Token::Eof {
                return out;
            }
            out.push(tok);
        }
    }

    fn start(name: &str, attrs: &[(&str, &str)]) -> Token {
        Token::StartTag(Tag {
            name: name.into(),
            attrs: attrs.iter().map(|(n, v)| Attribute { name: n.to_string(), value: v.to_string(), ns: None }).collect(),
            self_closing: false,
        })
    }

    #[test]
    fn duplicate_attributes_on_long_lists() {
        // Past the linear-scan limit the set takes over; the first of each
        // name still wins, and the set does not leak into the next tag.
        let names: Vec<String> = (0..40).map(|i| format!("a{i}")).collect();
        let mut html = String::from("<p ");
        for n in &names {
            html.push_str(&format!("{n}=1 "));
        }
        html.push_str("a3=2 a39=2 new=3><q a1=x a1=y>");
        let toks = tokens(&html);
        let Token::StartTag(p) = &toks[0] else { panic!() };
        assert_eq!(p.attrs.len(), 41);
        assert_eq!(p.attrs[3].value, "1");
        assert_eq!(p.attrs[39].value, "1");
        assert_eq!(p.attrs[40].name, "new");
        assert_eq!(toks[1], start("q", &[("a1", "x")]));
    }

    #[test]
    fn tags_and_attributes() {
        assert_eq!(
            tokens("<A HREF='x' data-y=\"1\" checked z=w id=a id=b>hi</a>"),
            vec![
                start("a", &[("href", "x"), ("data-y", "1"), ("checked", ""), ("z", "w"), ("id", "a")]),
                Token::Text("hi".into()),
                Token::EndTag(Tag { name: "a".into(), ..Tag::default() }),
            ]
        );
    }

    #[test]
    fn comments_and_doctype() {
        let toks = tokens("<!DOCTYPE html><!-- a -- b --><!--><!x>");
        assert_eq!(toks[0], Token::Doctype(Doctype { name: Some("html".into()), ..Doctype::default() }));
        assert_eq!(toks[1], Token::Comment(" a -- b ".into()));
        assert_eq!(toks[2], Token::Comment("".into()));
        assert_eq!(toks[3], Token::Comment("x".into()));

        let toks =
            tokens("<!DOCTYPE HTML PUBLIC \"-//W3C//DTD HTML 4.01//EN\" 'http://www.w3.org/TR/html4/strict.dtd'>");
        let Token::Doctype(d) = &toks[0] else { panic!() };
        assert_eq!(d.public_id.as_deref(), Some("-//W3C//DTD HTML 4.01//EN"));
        assert_eq!(d.system_id.as_deref(), Some("http://www.w3.org/TR/html4/strict.dtd"));
        assert!(!d.force_quirks);
    }

    #[test]
    fn processing_instructions() {
        assert_eq!(
            tokens("<?php x ?><?xml version='1.0'?><?1>"),
            vec![
                Token::ProcessingInstruction { target: "php".into(), data: "x ".into() },
                Token::Comment("?xml version='1.0'?".into()),
                Token::Comment("?1".into()),
            ]
        );
    }

    #[test]
    fn character_references() {
        assert_eq!(
            tokens("&amp;&lt;&copy &notit; &#x41;&#66;&#128;&#0; &zzz; & &#; &#x;"),
            vec![Token::Text("&<© ¬it; AB€\u{FFFD} &zzz; & &#; &#x;".into())]
        );
        // In attributes, legacy entities followed by '=' or alphanumerics stay literal.
        assert_eq!(tokens("<a href='?a&copy=1&amp;b&copyx'>")[0], start("a", &[("href", "?a&copy=1&b&copyx")]));
    }

    #[test]
    fn raw_text_with_appropriate_end_tag() {
        let mut t = Tokenizer::new("<script>a</b>c</scriptx></script>d");
        assert_eq!(t.next_token(), start("script", &[]));
        t.set_state(State::ScriptData);
        assert_eq!(t.next_token(), Token::Text("a</b>c</scriptx>".into()));
        assert!(matches!(t.next_token(), Token::EndTag(tag) if tag.name == "script"));
        assert_eq!(t.next_token(), Token::Text("d".into()));
    }

    #[test]
    fn script_data_double_escaped() {
        let mut t = Tokenizer::new("<script><!--<script></script>--></script>d");
        assert_eq!(t.next_token(), start("script", &[]));
        t.set_state(State::ScriptData);
        assert_eq!(t.next_token(), Token::Text("<!--<script></script>-->".into()));
        assert!(matches!(t.next_token(), Token::EndTag(tag) if tag.name == "script"));
    }

    #[test]
    fn cdata_only_when_allowed() {
        assert_eq!(tokens("<![CDATA[x]]>"), vec![Token::Comment("[CDATA[x]]".into())]);
        let mut t = Tokenizer::new("<![CDATA[x]]y]]>z");
        t.set_allow_cdata(true);
        assert_eq!(t.next_token(), Token::Text("x]]yz".into()));
    }

    #[test]
    fn newlines_are_normalised() {
        assert_eq!(tokens("a\r\nb\rc"), vec![Token::Text("a\nb\nc".into())]);
        // CR followed by plain text then LF produces two separate newlines.
        assert_eq!(tokens("before\rABCDEF\nafter"), vec![Token::Text("before\nABCDEF\nafter".into())]);
        assert_eq!(
            tokens("<input value=\"before\rABCDEF\nafter\" title='before\r\nafter'>")[0],
            start("input", &[("value", "before\nABCDEF\nafter"), ("title", "before\nafter")])
        );
    }

    #[test]
    fn ambiguous_ampersand_attribute_vs_data() {
        let s = "?a=b&c=d&a0b=c&copy=1&noti=n&not=in&notin=&notin;&not;&;& &";
        assert_eq!(
            tokens(&format!("<a href='{s}'>{s}</a>")),
            vec![
                start("a", &[("href", "?a=b&c=d&a0b=c&copy=1&noti=n&not=in&notin=\u{2209}\u{AC}&;& &")]),
                Token::Text("?a=b&c=d&a0b=c\u{A9}=1\u{AC}i=n\u{AC}=in\u{AC}in=\u{2209}\u{AC}&;& &".into()),
                Token::EndTag(Tag { name: "a".into(), ..Tag::default() }),
            ]
        );
    }

    #[test]
    fn doctype_missing_vs_empty_identifiers() {
        assert_eq!(
            tokens("<!doctype>"),
            vec![Token::Doctype(Doctype { name: None, public_id: None, system_id: None, force_quirks: true })]
        );
        assert_eq!(
            tokens(r#"<!doctype html PUBLIC "" "">"#),
            vec![Token::Doctype(Doctype {
                name: Some("html".into()),
                public_id: Some(String::new()),
                system_id: Some(String::new()),
                force_quirks: false,
            })]
        );
    }

    #[test]
    fn fast_path_attribute_and_bogus_comment_edges() {
        assert_eq!(
            tokens("<div   disabled  a=foo&amp;bar\0baz  b='x'c=\"y\"/><!abc\0def>"),
            vec![
                Token::StartTag(Tag {
                    name: "div".into(),
                    attrs: vec![
                        Attribute { name: "disabled".into(), value: String::new(), ns: None },
                        Attribute { name: "a".into(), value: "foo&bar\u{FFFD}baz".into(), ns: None },
                        Attribute { name: "b".into(), value: "x".into(), ns: None },
                        Attribute { name: "c".into(), value: "y".into(), ns: None },
                    ],
                    self_closing: true,
                }),
                Token::Comment("abc\u{FFFD}def".into()),
            ]
        );
    }
}
