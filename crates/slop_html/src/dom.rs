//! The DOM: an arena of nodes addressed by [`NodeId`].
//!
//! Nodes are never freed: removing a node only detaches it from its parent,
//! and its id stays valid (a script may still hold on to it).

use crate::tokenizer::Attribute;
use std::sync::Arc;

pub type NodeId = usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Namespace {
    Html,
    Svg,
    MathMl,
    /// Any other namespace, or none: elements of XML documents that the
    /// browser gives no meaning (an RSS `<script>` is not a script). The
    /// namespace itself is in [`Document::namespaces`].
    Other,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ElementData {
    /// Local name. Lower case for HTML; SVG keeps its camelCase names.
    pub name: String,
    pub namespace: Namespace,
    /// Attributes by qualified name. The namespaced attributes the parser
    /// makes on SVG and MathML elements keep their prefix here
    /// (`xlink:href`, `xml:lang`); see [`foreign_attribute`].
    pub attrs: Vec<Attribute>,
}

impl ElementData {
    pub fn new(name: &str, namespace: Namespace) -> Self {
        ElementData { name: name.to_string(), namespace, attrs: Vec::new() }
    }

    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs.iter().find(|a| a.name == name).map(|a| a.value.as_str())
    }

    pub fn attr_null_ns(&self, name: &str) -> Option<&str> {
        self.attrs.iter().find(|a| a.ns.is_none() && a.name == name).map(|a| a.value.as_str())
    }

    pub fn is_html(&self, name: &str) -> bool {
        self.namespace == Namespace::Html && self.name == name
    }
}

/// The spec's "adjust foreign attributes" table: for an attribute name on an
/// SVG or MathML element, the (prefix, local name) of the namespaced attribute
/// it becomes, if any. `xmlns` itself has no prefix.
pub fn foreign_attribute(name: &str) -> Option<(&'static str, &'static str)> {
    Some(match name {
        "xlink:actuate" => ("xlink", "actuate"),
        "xlink:arcrole" => ("xlink", "arcrole"),
        "xlink:href" => ("xlink", "href"),
        "xlink:role" => ("xlink", "role"),
        "xlink:show" => ("xlink", "show"),
        "xlink:title" => ("xlink", "title"),
        "xlink:type" => ("xlink", "type"),
        "xml:lang" => ("xml", "lang"),
        "xml:space" => ("xml", "space"),
        "xmlns" => ("", "xmlns"),
        "xmlns:xlink" => ("xmlns", "xlink"),
        _ => return None,
    })
}

/// The namespace of a prefix that [`foreign_attribute`] gives (`""` is
/// `xmlns` itself).
pub fn prefix_namespace(prefix: &str) -> &'static str {
    match prefix {
        "xlink" => "http://www.w3.org/1999/xlink",
        "xml" => "http://www.w3.org/XML/1998/namespace",
        _ => "http://www.w3.org/2000/xmlns/",
    }
}

/// An attribute's local name: its qualified name without the prefix, for
/// attributes in a namespace.
pub fn attr_local_name(a: &Attribute) -> &str {
    match (&a.ns, a.name.split_once(':')) {
        (Some(_), Some((_, local))) => local,
        _ => &a.name,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum NodeData {
    Document,
    Doctype {
        name: String,
        public_id: String,
        system_id: String,
    },
    Element(ElementData),
    Text(String),
    Comment(String),
    ProcessingInstruction {
        target: String,
        data: String,
    },
    /// A parentless container: the contents of a `<template>`, or a fragment
    /// made with [`Document::create_fragment`].
    DocumentFragment,
}

#[derive(Debug, Clone)]
pub struct Node {
    pub parent: Option<NodeId>,
    pub children: Vec<NodeId>,
    pub data: NodeData,
    /// For an HTML `<template>` element: the [`NodeData::DocumentFragment`]
    /// holding its contents. Those are not children of the element, so they
    /// are neither styled nor rendered.
    pub template_contents: Option<NodeId>,
    /// For a shadow host: its shadow root, a fragment whose `parent` is the
    /// host although it is not among the host's children.
    pub shadow_root: Option<NodeId>,
    /// Where this node sits in its parent's `children`, as a slot number:
    /// the position is `index - parent.child_base` (wrapping). Kept up to
    /// date by every mutation in this crate so that sibling navigation and
    /// removal need no search. Only a hint: [`Document::index_in_parent`]
    /// checks it and falls back to a search, so a `children` vector edited by
    /// hand cannot make it return a wrong answer.
    index: usize,
    /// Offset of this node's children's slot numbers (see `index`). Moving it
    /// renumbers every child at once, so removing or inserting at the front
    /// of a long child list costs no renumbering, and in the middle only the
    /// shorter side is renumbered, as in a deque.
    child_base: usize,
    /// For a shadow root: how it was attached.
    shadow_init: Option<ShadowRootInit>,
    /// For a shadow root: its `referenceTarget` ID string (Shadow DOM Reference Target).
    shadow_reference_target: Option<String>,
}

/// A shadow root's mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShadowRootMode {
    #[default]
    Open,
    Closed,
}

/// A shadow root's slot assignment mode (DOM §4.2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SlotAssignmentMode {
    #[default]
    Named,
    Manual,
}

/// The settings a shadow root is attached with (`attachShadow()`'s
/// `ShadowRootInit`, or the `shadowroot*` attributes of a declarative
/// `<template>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ShadowRootInit {
    pub mode: ShadowRootMode,
    pub delegates_focus: bool,
    /// Cloning the host clones the shadow root too.
    pub clonable: bool,
    /// `getHTML({serializableShadowRoots: true})` includes it.
    pub serializable: bool,
    /// Made by the parser from a `<template shadowrootmode>`.
    pub declarative: bool,
    /// `"named"` (default) or `"manual"`.
    pub slot_assignment: SlotAssignmentMode,
    /// `<template shadowrootmode=... shadowrootcustomelementregistry>`:
    /// declarative shadow root starts with a `null` custom element registry.
    pub custom_element_registry_null: bool,
}

/// What [`Document::get_html`] includes besides the light tree: the spec's
/// `serializableShadowRoots` and `shadowRoots` options.
#[derive(Debug, Clone, Copy, Default)]
pub struct SerializeOptions<'a> {
    /// Serialize the shadow roots marked serializable.
    pub serializable_shadow_roots: bool,
    /// Serialize these shadow roots whatever their flag says.
    pub shadow_roots: &'a [NodeId],
}

/// HTML section 4.13.3, "valid custom element name": starts with an ASCII
/// lower-case letter, contains a hyphen, has no ASCII upper-case letters or
/// forbidden HTML tag characters, and is not one of the reserved SVG/MathML names.
pub fn is_valid_custom_element_name(name: &str) -> bool {
    const RESERVED: [&str; 8] =
        ["annotation-xml", "color-profile", "font-face", "font-face-src", "font-face-uri", "font-face-format", "font-face-name", "missing-glyph"];
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes[0].is_ascii_lowercase()
        && bytes.contains(&b'-')
        && !bytes.iter().any(|&b| {
            b.is_ascii_uppercase() || matches!(b, b'\0' | b'\t' | b'\n' | b'\x0C' | b'\r' | b' ' | b'/' | b'>')
        })
        && !RESERVED.contains(&name)
}

/// DOM §4.2.14, "valid shadow host name".
pub fn is_valid_shadow_host(e: &ElementData) -> bool {
    if e.namespace != Namespace::Html {
        return false;
    }
    matches!(
        e.name.as_str(),
        "article"
            | "aside"
            | "blockquote"
            | "body"
            | "div"
            | "footer"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "header"
            | "main"
            | "nav"
            | "p"
            | "section"
            | "span"
    ) || is_valid_custom_element_name(&e.name)
}

impl Node {
    fn new(data: NodeData) -> Self {
        Node {
            parent: None,
            children: Vec::new(),
            data,
            template_contents: None,
            shadow_root: None,
            index: 0,
            child_base: 0,
            shadow_init: None,
            shadow_reference_target: None,
        }
    }
}

/// A `CSS.registerProperty()` registration, as given (already checked).
#[derive(Debug, Clone, PartialEq)]
pub struct RegisteredProperty {
    pub name: String,
    pub syntax: String,
    pub inherits: bool,
    pub initial_value: Option<String>,
}

/// The script and rendering threads keep independent snapshots. Share untouched
/// blocks between them: a class change should not clone every string, children
/// list and attribute in the document (including its detached subtrees).
/// IDs are stable because this arena only appends.
#[derive(Debug, Clone, Default)]
pub struct NodeArena {
    blocks: Vec<Arc<Vec<Node>>>,
    len: usize,
}

impl NodeArena {
    // Limit both the number of Arc increments per snapshot and the amount
    // copied on first write. Consecutive nodes usually belong to one subtree.
    const BLOCK: usize = 32;

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn get(&self, id: NodeId) -> Option<&Node> {
        self.blocks.get(id / Self::BLOCK)?.get(id % Self::BLOCK)
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &Node> {
        self.blocks.iter().flat_map(|block| block.iter())
    }

    pub(crate) fn reserve(&mut self, additional: usize) {
        self.blocks.reserve(additional.div_ceil(Self::BLOCK));
    }

    fn push(&mut self, node: Node) {
        if self.len.is_multiple_of(Self::BLOCK) {
            self.blocks.push(Arc::new(Vec::with_capacity(Self::BLOCK)));
        }
        Arc::make_mut(self.blocks.last_mut().unwrap()).push(node);
        self.len += 1;
    }
}

impl std::ops::Index<NodeId> for NodeArena {
    type Output = Node;

    #[inline]
    fn index(&self, id: NodeId) -> &Node {
        &self.blocks[id / Self::BLOCK][id % Self::BLOCK]
    }
}

impl std::ops::IndexMut<NodeId> for NodeArena {
    #[inline]
    fn index_mut(&mut self, id: NodeId) -> &mut Node {
        &mut Arc::make_mut(&mut self.blocks[id / Self::BLOCK])[id % Self::BLOCK]
    }
}

#[derive(Debug, Clone)]
pub struct Document {
    pub nodes: NodeArena,
    /// Set when the page has no (or an old) doctype. Affects layout later.
    pub quirks_mode: bool,
    /// "Limited-quirks mode" (some transitional doctypes). Never set together
    /// with `quirks_mode`.
    pub limited_quirks_mode: bool,
    /// Whether the document was parsed with scripting enabled, which decides
    /// how `<noscript>` is parsed and serialized.
    pub scripting: bool,
    /// The document's character encoding (`document.characterSet`): UTF-8
    /// unless [`crate::parse_bytes`] decoded it from something else.
    pub encoding: crate::encoding::Encoding,
    /// The document was parsed as XML ([`crate::parse_xml`]): an XML
    /// document to the DOM, not an HTML one (case, serialization, `tagName`).
    pub xml: bool,
    /// The text nodes the XML parser made from CDATA sections (the tree
    /// has no node kind for them; the DOM reports them as `CDATASection`).
    pub cdata_sections: std::collections::HashSet<NodeId>,
    /// `<style>` and `<link>` elements whose sheets scripts disabled
    /// (`sheet.disabled`): the style system leaves them out.
    pub disabled_sheets: std::collections::HashSet<NodeId>,
    /// Custom properties registered with `CSS.registerProperty()` (CSS
    /// Properties and Values API 1 §4), in the order they were registered.
    pub registered_properties: Vec<RegisteredProperty>,
    /// The namespace of each [`Namespace::Other`] element the XML parser
    /// made (none: not in the map).
    pub namespaces: std::collections::HashMap<NodeId, String>,
    /// The namespace prefix of each prefixed element the XML parser made.
    pub prefixes: std::collections::HashMap<NodeId, String>,
    /// The MIME type the document was served as, for an XML one
    /// (`document.contentType`); `None` for HTML.
    pub content_type: Option<String>,
    /// Names given to `customElements.define()` so far. An autonomous custom
    /// element whose name is in here is "defined" (HTML section 4.13.4,
    /// custom element state "custom"), which is what the `:defined`
    /// pseudo-class (Selectors 4 section 14.4, HTML section 4.16.3) tests.
    /// Pages commonly hide elements until their definition loads with
    /// `x-y:not(:defined) { opacity: 0 }`, so without this they stay hidden.
    pub defined_custom_elements: std::collections::HashSet<String>,
    /// The elements with a `popover` attribute that are showing (HTML
    /// 6.12, "popover visibility state"): what `:popover-open` tests.
    pub open_popovers: std::collections::HashSet<NodeId>,
    /// The `<dialog>` elements shown with `showModal()` (HTML 4.11.4,
    /// "is modal"): what `:modal` tests.
    pub modal_dialogs: std::collections::HashSet<NodeId>,
    /// Live dirty values for `<input>` elements set via `.value` (HTML 4.10.5.3)
    /// so mutating `.value` does not overwrite the `value` content attribute.
    pub input_values: std::collections::HashMap<NodeId, String>,
    /// Live dirty checkedness for checkbox/radio `<input>` elements (HTML 4.10.5.3)
    /// so mutating `.checked` or clicking does not overwrite the `checked` attribute.
    pub input_checked: std::collections::HashMap<NodeId, bool>,
    /// Form controls currently carrying a non-empty `setCustomValidity()` message,
    /// so CSS `:invalid` / `:valid` reflect custom errors.
    pub custom_invalid: std::collections::HashSet<NodeId>,
    /// Currently hovered element (for CSS `:hover`).
    pub hovered_node: Option<NodeId>,
    /// Currently active/pressed element (for CSS `:active`).
    pub active_node: Option<NodeId>,
    /// Currently focused element (for CSS `:focus`, `:focus-visible`, `:focus-within`).
    pub focused_node: Option<NodeId>,
    /// Whether the currently focused element should match `:focus-visible`.
    pub focus_visible: bool,
    /// Currently fullscreen element (for CSS `:fullscreen`).
    pub fullscreen_node: Option<NodeId>,
    /// Document nodes with an active view transition, and its types (for CSS
    /// `:active-view-transition` and `:active-view-transition-type()`).
    pub active_view_transitions: std::collections::HashMap<NodeId, Vec<String>>,
    /// Checkbox `<input>` elements with `.indeterminate = true` (for CSS `:indeterminate`).
    pub indeterminate_nodes: std::collections::HashSet<NodeId>,
    /// Form controls the user has interacted with (for CSS `:user-valid` / `:user-invalid`).
    pub user_interacted: std::collections::HashSet<NodeId>,
    /// `<select>` elements currently showing their picker (for CSS `:open`).
    pub open_selects: std::collections::HashSet<NodeId>,
    /// Live media element state bitmask: bit 0 = playing, bit 1 = muted overridden,
    /// bit 2 = muted value, bit 3 = seeking (for `:playing`, `:paused`, `:muted`, `:seeking`).
    pub media_states: std::collections::HashMap<NodeId, u8>,
    /// Custom element states from `ElementInternals.states` (for CSS `:state(...)`).
    pub custom_states: std::collections::HashMap<NodeId, std::collections::HashSet<String>>,
}

impl Default for Document {
    fn default() -> Self {
        Self::new()
    }
}

/// Elements that have no end tag when serialized: the void elements plus a
/// few obsolete ones (spec section 13.3, "serializes as void").
fn serializes_as_void(e: &ElementData) -> bool {
    e.namespace == Namespace::Html
        && matches!(
            e.name.as_str(),
            "area"
                | "base"
                | "br"
                | "col"
                | "embed"
                | "hr"
                | "img"
                | "input"
                | "link"
                | "meta"
                | "source"
                | "track"
                | "wbr"
                | "basefont"
                | "bgsound"
                | "frame"
                | "keygen"
                | "param"
        )
}

/// The spec's ASCII whitespace: tab, LF, FF, CR and space.
pub fn is_ascii_whitespace(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\x0C' | '\r' | ' ')
}

/// "Strip and collapse ASCII whitespace" (Infra): runs of ASCII whitespace
/// become one space, and leading and trailing whitespace is removed.
pub fn strip_and_collapse_ascii_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for word in s.split(is_ascii_whitespace).filter(|w| !w.is_empty()) {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

/// "Escaping a string" from the fragment serialization algorithm.
fn escape_into(out: &mut String, s: &str, attribute_mode: bool) {
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '\u{A0}' => out.push_str("&nbsp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if attribute_mode => out.push_str("&quot;"),
            c => out.push(c),
        }
    }
}

impl Document {
    pub const ROOT: NodeId = 0;

    pub fn new() -> Self {
        let mut nodes = NodeArena::default();
        nodes.push(Node::new(NodeData::Document));
        Document {
            nodes,
            quirks_mode: false,
            limited_quirks_mode: false,
            scripting: false,
            encoding: crate::encoding::Encoding::Utf8,
            xml: false,
            cdata_sections: std::collections::HashSet::new(),
            disabled_sheets: std::collections::HashSet::new(),
            registered_properties: Vec::new(),
            namespaces: std::collections::HashMap::new(),
            prefixes: std::collections::HashMap::new(),
            content_type: None,
            defined_custom_elements: std::collections::HashSet::new(),
            open_popovers: std::collections::HashSet::new(),
            modal_dialogs: std::collections::HashSet::new(),
            input_values: std::collections::HashMap::new(),
            input_checked: std::collections::HashMap::new(),
            custom_invalid: std::collections::HashSet::new(),
            hovered_node: None,
            active_node: None,
            focused_node: None,
            focus_visible: false,
            fullscreen_node: None,
            active_view_transitions: std::collections::HashMap::new(),
            indeterminate_nodes: std::collections::HashSet::new(),
            user_interacted: std::collections::HashSet::new(),
            open_selects: std::collections::HashSet::new(),
            media_states: std::collections::HashMap::new(),
            custom_states: std::collections::HashMap::new(),
        }
    }

    /// Whether `ancestor` is `node` itself or an ancestor of `node` (walking
    /// through parent pointers, including shadow hosts).
    pub fn is_ancestor_or_self(&self, ancestor: NodeId, node: NodeId) -> bool {
        let mut cur = Some(node);
        while let Some(id) = cur {
            if id == ancestor {
                return true;
            }
            cur = self.parent(id);
        }
        false
    }

    /// Live value of an `<input>` element: its dirty `.value` if set, else its `value` attribute.
    pub fn input_value(&self, id: NodeId) -> Option<&str> {
        if let Some(v) = self.input_values.get(&id) {
            return Some(v.as_str());
        }
        self.attribute(id, "value")
    }

    /// Live checkedness of an `<input>` element: its dirty checkedness if set, else `checked` attribute presence.
    pub fn is_checked(&self, id: NodeId) -> bool {
        if let Some(&c) = self.input_checked.get(&id) {
            return c;
        }
        self.attribute(id, "checked").is_some()
    }

    /// Whether the form control currently has a non-empty custom validity message.
    pub fn has_custom_validity(&self, id: NodeId) -> bool {
        self.custom_invalid.contains(&id)
    }

    /// Record that `customElements.define(name, ...)` ran, so that elements
    /// with that local name match `:defined` from now on.
    pub fn define_custom_element(&mut self, name: &str) {
        self.defined_custom_elements.insert(name.to_string());
    }

    /// The `:defined` pseudo-class (HTML section 4.16.3): whether the
    /// element's custom element state is "uncustomized" or "custom".
    /// Built-in HTML elements, elements in other namespaces and names that
    /// are not valid custom element names are uncustomized; an element with
    /// a valid custom element name is "undefined" until its name has been
    /// defined. (Customized built-ins, `is="..."`, are not supported, so
    /// those elements count as uncustomized.)
    pub fn is_defined_element(&self, e: &ElementData) -> bool {
        e.namespace != Namespace::Html || !is_valid_custom_element_name(&e.name) || self.defined_custom_elements.contains(&e.name)
    }

    pub fn node(&self, id: NodeId) -> &Node {
        &self.nodes[id]
    }

    pub fn children(&self, id: NodeId) -> &[NodeId] {
        &self.nodes[id].children
    }

    pub fn parent(&self, id: NodeId) -> Option<NodeId> {
        self.nodes[id].parent
    }

    /// The position of `id` among its parent's children, in O(1). None for
    /// a node without a parent, and for a shadow root (whose `parent` is its
    /// host although it is not one of the host's children).
    pub fn index_in_parent(&self, id: NodeId) -> Option<usize> {
        let node = &self.nodes[id];
        let parent = &self.nodes[node.parent?];
        let position = node.index.wrapping_sub(parent.child_base);
        let siblings = &parent.children;
        if siblings.get(position) == Some(&id) {
            return Some(position);
        }
        // Someone edited `children` directly; look it up the slow way.
        siblings.iter().rposition(|&c| c == id)
    }

    pub fn first_child(&self, id: NodeId) -> Option<NodeId> {
        self.nodes[id].children.first().copied()
    }

    pub fn last_child(&self, id: NodeId) -> Option<NodeId> {
        self.nodes[id].children.last().copied()
    }

    /// The next sibling, in O(1).
    pub fn next_sibling(&self, id: NodeId) -> Option<NodeId> {
        let index = self.index_in_parent(id)?;
        self.nodes[self.nodes[id].parent?].children.get(index + 1).copied()
    }

    /// The previous sibling, in O(1).
    pub fn previous_sibling(&self, id: NodeId) -> Option<NodeId> {
        let index = self.index_in_parent(id)?.checked_sub(1)?;
        self.nodes[self.nodes[id].parent?].children.get(index).copied()
    }

    /// The nearest following sibling that is an element.
    pub fn next_element_sibling(&self, id: NodeId) -> Option<NodeId> {
        let index = self.index_in_parent(id)?;
        let siblings = &self.nodes[self.nodes[id].parent?].children;
        siblings[index + 1..].iter().copied().find(|&s| self.element(s).is_some())
    }

    /// The nearest preceding sibling that is an element.
    pub fn previous_element_sibling(&self, id: NodeId) -> Option<NodeId> {
        let index = self.index_in_parent(id)?;
        let siblings = &self.nodes[self.nodes[id].parent?].children;
        siblings[..index].iter().rev().copied().find(|&s| self.element(s).is_some())
    }

    /// The children of `id` that are elements.
    pub fn element_children(&self, id: NodeId) -> impl DoubleEndedIterator<Item = NodeId> + '_ {
        self.nodes[id].children.iter().copied().filter(|&c| self.element(c).is_some())
    }

    /// The parent, its parent, and so on up to the root (not including `id`).
    pub fn ancestors(&self, id: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        std::iter::successors(self.nodes[id].parent, |&n| self.nodes[n].parent)
    }

    pub fn element(&self, id: NodeId) -> Option<&ElementData> {
        match &self.nodes[id].data {
            NodeData::Element(e) => Some(e),
            _ => None,
        }
    }

    pub fn element_mut(&mut self, id: NodeId) -> Option<&mut ElementData> {
        match &mut self.nodes[id].data {
            NodeData::Element(e) => Some(e),
            _ => None,
        }
    }

    /// The contents of a `<template>` element: a fragment node whose children
    /// are what was written between the tags. None for everything else.
    pub fn template_contents(&self, id: NodeId) -> Option<NodeId> {
        self.nodes[id].template_contents
    }

    // ----- Creating nodes ----------------------------------------------------------------

    pub(crate) fn create(&mut self, data: NodeData) -> NodeId {
        let is_template = matches!(&data, NodeData::Element(e) if e.is_html("template"));
        self.nodes.push(Node::new(data));
        let id = self.nodes.len() - 1;
        if is_template {
            self.nodes.push(Node::new(NodeData::DocumentFragment));
            self.nodes[id].template_contents = Some(id + 1);
        }
        id
    }

    /// A new, detached HTML element. The name is used as given: pass it in
    /// lower case.
    pub fn create_element(&mut self, name: &str) -> NodeId {
        self.create_element_ns(name, Namespace::Html)
    }

    /// A new, detached element in the given namespace.
    pub fn create_element_ns(&mut self, name: &str, namespace: Namespace) -> NodeId {
        self.create(NodeData::Element(ElementData::new(name, namespace)))
    }

    /// A new, detached text node.
    pub fn create_text(&mut self, text: &str) -> NodeId {
        self.create(NodeData::Text(text.to_string()))
    }

    /// A new, detached comment node.
    pub fn create_comment(&mut self, text: &str) -> NodeId {
        self.create(NodeData::Comment(text.to_string()))
    }

    /// A new, detached doctype (`<!DOCTYPE name "public" "system">`).
    pub fn create_doctype(&mut self, name: &str, public_id: &str, system_id: &str) -> NodeId {
        self.create(NodeData::Doctype { name: name.to_string(), public_id: public_id.to_string(), system_id: system_id.to_string() })
    }

    /// A new, detached processing instruction (`<?target data?>`).
    pub fn create_processing_instruction(&mut self, target: &str, data: &str) -> NodeId {
        self.create(NodeData::ProcessingInstruction { target: target.to_string(), data: data.to_string() })
    }

    /// A new, empty document fragment.
    pub fn create_fragment(&mut self) -> NodeId {
        self.create(NodeData::DocumentFragment)
    }

    /// A new, empty detached document node (for `DOMParser`, `new Document()`, etc.).
    pub fn create_document(&mut self) -> NodeId {
        self.create(NodeData::Document)
    }

    // ----- Mutating the tree -------------------------------------------------------------

    fn set_slot(&mut self, parent: NodeId, position: usize) {
        let child = self.nodes[parent].children[position];
        self.nodes[child].index = position.wrapping_add(self.nodes[parent].child_base);
    }

    /// Remove the child at `position` from `parent`'s list, renumbering the
    /// shorter side.
    fn remove_at(&mut self, parent: NodeId, position: usize) {
        self.nodes[parent].children.remove(position);
        let len = self.nodes[parent].children.len();
        if position < len - position {
            // Everything after shifts down for free; the front keeps its place.
            self.nodes[parent].child_base = self.nodes[parent].child_base.wrapping_add(1);
            (0..position).for_each(|i| self.set_slot(parent, i));
        } else {
            (position..len).for_each(|i| self.set_slot(parent, i));
        }
    }

    /// Insert `child` at `position` in `parent`'s list, renumbering the
    /// shorter side.
    fn insert_at(&mut self, parent: NodeId, position: usize, child: NodeId) {
        self.nodes[parent].children.insert(position, child);
        let len = self.nodes[parent].children.len();
        if position < len - 1 - position {
            self.nodes[parent].child_base = self.nodes[parent].child_base.wrapping_sub(1);
            (0..=position).for_each(|i| self.set_slot(parent, i));
        } else {
            (position..len).for_each(|i| self.set_slot(parent, i));
        }
    }

    pub(crate) fn detach(&mut self, child: NodeId) {
        if let Some(parent) = self.nodes[child].parent
            && let Some(index) = self.index_in_parent(child)
        {
            self.remove_at(parent, index);
        }
        self.nodes[child].parent = None;
    }

    pub(crate) fn append(&mut self, parent: NodeId, child: NodeId) {
        self.detach(child);
        self.nodes[child].parent = Some(parent);
        let position = self.nodes[parent].children.len();
        self.nodes[parent].children.push(child);
        self.set_slot(parent, position);
    }

    pub(crate) fn insert_before_node(&mut self, parent: NodeId, child: NodeId, before: NodeId) {
        self.detach(child);
        let index = match self.index_in_parent(before) {
            Some(i) if self.nodes[before].parent == Some(parent) => i,
            _ => return self.append(parent, child),
        };
        self.nodes[child].parent = Some(parent);
        self.insert_at(parent, index, child);
    }

    /// Insert text, merging with an adjacent text node like the spec requires.
    pub(crate) fn insert_text(&mut self, parent: NodeId, before: Option<NodeId>, text: &str) {
        let previous = match before {
            Some(b) if self.nodes[b].parent == Some(parent) => {
                self.index_in_parent(b).and_then(|i| i.checked_sub(1)).map(|i| self.nodes[parent].children[i])
            }
            _ => self.nodes[parent].children.last().copied(),
        };
        if let Some(prev) = previous
            && let NodeData::Text(existing) = &mut self.nodes[prev].data
        {
            existing.push_str(text);
            return;
        }
        let node = self.create(NodeData::Text(text.to_string()));
        match before {
            Some(b) => self.insert_before_node(parent, node, b),
            None => self.append(parent, node),
        }
    }

    /// Like [`Document::insert_text`], taking ownership of `text` to avoid
    /// copying when creating a new text node.
    pub(crate) fn insert_text_owned(&mut self, parent: NodeId, before: Option<NodeId>, text: String) {
        let previous = match before {
            Some(b) if self.nodes[b].parent == Some(parent) => {
                self.index_in_parent(b).and_then(|i| i.checked_sub(1)).map(|i| self.nodes[parent].children[i])
            }
            _ => self.nodes[parent].children.last().copied(),
        };
        if let Some(prev) = previous
            && let NodeData::Text(existing) = &mut self.nodes[prev].data
        {
            existing.push_str(&text);
            return;
        }
        let node = self.create(NodeData::Text(text));
        match before {
            Some(b) => self.insert_before_node(parent, node, b),
            None => self.append(parent, node),
        }
    }

    /// Whether `ancestor` is `node` or one of its ancestors, also looking out
    /// of template contents into the template that owns them.
    pub(crate) fn is_inclusive_ancestor(&self, ancestor: NodeId, node: NodeId) -> bool {
        if ancestor == node {
            return true;
        }
        // A leaf node without template contents cannot be an ancestor of any other node.
        let anc = &self.nodes[ancestor];
        if anc.children.is_empty() && anc.template_contents.is_none() && anc.shadow_root.is_none() {
            return false;
        }
        let mut current = self.nodes[node].parent.or_else(|| self.template_host(node));
        while let Some(id) = current {
            if id == ancestor {
                return true;
            }
            current = self.nodes[id].parent.or_else(|| self.template_host(id));
        }
        false
    }

    /// Whether `id` is inside a `<template>`'s contents (which belong to
    /// the template's inert document, not this one).
    pub fn in_template_contents(&self, id: NodeId) -> bool {
        let mut root = id;
        while let Some(p) = self.nodes[root].parent {
            root = p;
        }
        self.template_host(root).is_some()
    }

    /// The template element whose contents fragment is `fragment`.
    fn template_host(&self, fragment: NodeId) -> Option<NodeId> {
        // `create` always allocates the contents right after the element.
        if !matches!(self.nodes[fragment].data, NodeData::DocumentFragment) || fragment == 0 {
            return None;
        }
        (self.nodes[fragment - 1].template_contents == Some(fragment)).then_some(fragment - 1)
    }

    /// Whether `parent` may get `child` as a child at all.
    fn can_insert(&self, parent: NodeId, child: NodeId) -> bool {
        let parent_ok =
            matches!(self.nodes[parent].data, NodeData::Document | NodeData::DocumentFragment | NodeData::Element(_));
        let child_ok = !matches!(self.nodes[child].data, NodeData::Document);
        parent_ok && child_ok && !self.is_inclusive_ancestor(child, parent)
    }

    /// Make `child` the last child of `parent`, removing it from where it was.
    /// A document fragment is replaced by its children. Returns false (and
    /// does nothing) when that would not be a tree: `child` contains `parent`,
    /// or `parent` cannot have children.
    pub fn append_child(&mut self, parent: NodeId, child: NodeId) -> bool {
        self.insert_before(parent, child, None)
    }

    /// Insert `child` into `parent` just before `reference` (at the end when
    /// that is None or not a child of `parent`). See [`Document::append_child`].
    pub fn insert_before(&mut self, parent: NodeId, child: NodeId, reference: Option<NodeId>) -> bool {
        if !self.can_insert(parent, child) {
            return false;
        }
        let reference = reference.filter(|&r| self.nodes[r].parent == Some(parent) && r != child);
        if matches!(self.nodes[child].data, NodeData::DocumentFragment) {
            let moving = std::mem::take(&mut self.nodes[child].children);
            if moving.is_empty() {
                return true;
            }
            match reference {
                None => {
                    let base_len = self.nodes[parent].children.len();
                    let child_base = self.nodes[parent].child_base;
                    self.nodes[parent].children.reserve(moving.len());
                    for (offset, node) in moving.into_iter().enumerate() {
                        self.nodes[node].parent = Some(parent);
                        self.nodes[node].index = (base_len + offset).wrapping_add(child_base);
                        self.nodes[parent].children.push(node);
                    }
                }
                Some(r) => {
                    for node in moving {
                        self.nodes[node].parent = None; // already taken out of the fragment
                        self.insert_before_node(parent, node, r);
                    }
                }
            }
        } else {
            match reference {
                Some(r) => self.insert_before_node(parent, child, r),
                None => self.append(parent, child),
            }
        }
        true
    }

    /// Detach `child` from its parent. The node and its subtree stay usable.
    pub fn remove_child(&mut self, child: NodeId) {
        self.detach(child);
    }

    /// `parent.replaceChild(new, old)`: put `new` (or, for a fragment, its
    /// children) where `old` is, and detach `old`. Returns false and does
    /// nothing when `old` is not a child of `parent` or the insertion would
    /// not make a tree.
    pub fn replace_child(&mut self, parent: NodeId, new: NodeId, old: NodeId) -> bool {
        if self.nodes[old].parent != Some(parent) || self.index_in_parent(old).is_none() {
            return false;
        }
        if new == old {
            return true;
        }
        if !self.can_insert(parent, new) {
            return false;
        }
        // The spec's reference child: `old`'s next sibling, skipping `new`
        // itself (moving `new` must not lose the position).
        let index = self.index_in_parent(old).unwrap_or(0);
        let reference = self.nodes[parent].children[index + 1..].iter().copied().find(|&r| r != new);
        self.detach(old);
        self.insert_before(parent, new, reference)
    }

    /// The value of an attribute of an element.
    pub fn attribute(&self, id: NodeId, name: &str) -> Option<&str> {
        self.element(id)?.attr(name)
    }

    /// Set an attribute, replacing an existing one of that name. Does nothing
    /// on nodes that are not elements.
    pub fn set_attribute(&mut self, id: NodeId, name: &str, value: &str) {
        let Some(e) = self.element_mut(id) else {
            return;
        };
        match e.attrs.iter_mut().find(|a| a.name == name) {
            Some(a) => {
                a.value.clear();
                a.value.push_str(value);
            }
            None => e.attrs.push(Attribute { name: name.to_string(), value: value.to_string(), ns: None }),
        }
    }

    /// The attribute with this namespace and local name (DOM "get an
    /// attribute by namespace and local name").
    pub fn attribute_ns(&self, id: NodeId, ns: Option<&str>, local: &str) -> Option<&Attribute> {
        self.element(id)?.attrs.iter().find(|a| a.ns.as_deref() == ns && attr_local_name(a) == local)
    }

    /// Set an attribute by namespace: an existing one with the same
    /// namespace and local name keeps its prefix and gets the new value;
    /// otherwise a new one is appended.
    pub fn set_attribute_ns(&mut self, id: NodeId, ns: Option<&str>, qualified: &str, value: &str) {
        let Some(e) = self.element_mut(id) else {
            return;
        };
        let local = if ns.is_some() { qualified.split_once(':').map_or(qualified, |(_, l)| l) } else { qualified };
        match e.attrs.iter_mut().find(|a| a.ns.as_deref() == ns && attr_local_name(a) == local) {
            Some(a) => a.value = value.to_string(),
            None => e.attrs.push(Attribute { name: qualified.to_string(), value: value.to_string(), ns: ns.map(str::to_string) }),
        }
    }

    /// Replace an attribute by namespace and local name in place, updating both
    /// qualified name (prefix) and value (DOM "replace an attribute").
    pub fn replace_attribute_ns(&mut self, id: NodeId, ns: Option<&str>, qualified: &str, value: &str) {
        let Some(e) = self.element_mut(id) else {
            return;
        };
        let local = if ns.is_some() { qualified.split_once(':').map_or(qualified, |(_, l)| l) } else { qualified };
        match e.attrs.iter_mut().find(|a| a.ns.as_deref() == ns && attr_local_name(a) == local) {
            Some(a) => {
                a.name = qualified.to_string();
                a.value = value.to_string();
            }
            None => e.attrs.push(Attribute { name: qualified.to_string(), value: value.to_string(), ns: ns.map(str::to_string) }),
        }
    }

    /// Remove the attribute with this namespace and local name; returns its
    /// qualified name and value.
    pub fn remove_attribute_ns(&mut self, id: NodeId, ns: Option<&str>, local: &str) -> Option<Attribute> {
        let e = self.element_mut(id)?;
        let i = e.attrs.iter().position(|a| a.ns.as_deref() == ns && attr_local_name(a) == local)?;
        Some(e.attrs.remove(i))
    }

    /// Remove an attribute; returns whether it was there.
    pub fn remove_attribute(&mut self, id: NodeId, name: &str) -> bool {
        let Some(e) = self.element_mut(id) else {
            return false;
        };
        // Only the first attribute of that name (DOM "remove an attribute by name").
        match e.attrs.iter().position(|a| a.name == name) {
            Some(i) => {
                e.attrs.remove(i);
                true
            }
            None => false,
        }
    }

    /// `textContent = text`: for text, comment and processing instruction
    /// nodes replace their data; for anything else replace all children by
    /// one text node (or none, if `text` is empty).
    pub fn set_text_content(&mut self, id: NodeId, text: &str) {
        match &mut self.nodes[id].data {
            NodeData::Text(t) | NodeData::Comment(t) => {
                t.clear();
                t.push_str(text);
            }
            NodeData::ProcessingInstruction { data, .. } => {
                data.clear();
                data.push_str(text);
            }
            NodeData::Doctype { .. } => {}
            _ => {
                self.remove_children(id);
                if !text.is_empty() {
                    let node = self.create_text(text);
                    self.append(id, node);
                }
            }
        }
    }

    /// Detach all children of `id`.
    pub fn remove_children(&mut self, id: NodeId) {
        for child in std::mem::take(&mut self.nodes[id].children) {
            self.nodes[child].parent = None;
        }
    }

    /// Deep-copy the children of `source_parent` in another document into
    /// this one, inserting them into `parent` before `reference` (or at the
    /// end). Returns the ids of the new top-level nodes. This is how the
    /// result of [`crate::parse_fragment`] gets into a document.
    pub fn adopt_children(
        &mut self,
        parent: NodeId,
        reference: Option<NodeId>,
        source: &Document,
        source_parent: NodeId,
    ) -> Vec<NodeId> {
        let reference = reference.filter(|&r| self.nodes[r].parent == Some(parent));
        let mut top = Vec::new();
        // (node in source, parent in self); None for the top level.
        let mut work: Vec<(NodeId, Option<NodeId>)> =
            source.children(source_parent).iter().rev().map(|&c| (c, None)).collect();
        while let Some((src, dst_parent)) = work.pop() {
            let data = match &source.nodes[src].data {
                NodeData::Document => continue,
                data => data.clone(),
            };
            let copy = self.create(data);
            match dst_parent {
                Some(p) => self.append(p, copy),
                None => top.push(copy),
            }
            work.extend(source.children(src).iter().rev().map(|&c| (c, Some(copy))));
            if let (Some(from), Some(to)) = (source.nodes[src].template_contents, self.nodes[copy].template_contents) {
                work.extend(source.children(from).iter().rev().map(|&c| (c, Some(to))));
            }
        }
        for &node in &top {
            match reference {
                Some(r) => self.insert_before_node(parent, node, r),
                None => self.append(parent, node),
            }
        }
        top
    }

    /// `cloneNode()`: a detached copy of the node, with its descendants (and
    /// template contents) when `deep` is set.
    pub fn clone_node(&mut self, id: NodeId, deep: bool) -> NodeId {
        self.clone_filtered(id, deep, &|_| false)
    }

    /// [`Document::clone_node`], leaving out descendants for which `exclude`
    /// says so.
    pub(crate) fn clone_filtered(&mut self, id: NodeId, deep: bool, exclude: &dyn Fn(&NodeData) -> bool) -> NodeId {
        let root = self.create(self.nodes[id].data.clone());
        if let Some(ns) = self.namespaces.get(&id).cloned() {
            self.namespaces.insert(root, ns);
        }
        if let Some(prefix) = self.prefixes.get(&id).cloned() {
            self.prefixes.insert(root, prefix);
        }
        // (source, copy) pairs whose children are still to be copied.
        let mut work = Vec::new();
        // DOM "clone a node", step 7: a clonable shadow root is cloned with
        // its host, with all its contents, even by a shallow clone.
        let clone_shadow = |doc: &mut Self, src: NodeId, dst: NodeId, work: &mut Vec<(NodeId, NodeId)>| {
            let Some(shadow) = doc.nodes[src].shadow_root else { return };
            let Some(init) = doc.nodes[shadow].shadow_init.filter(|i| i.clonable) else { return };
            let ref_target = doc.nodes[shadow].shadow_reference_target.clone();
            // Mode and every flag, `declarative` included, are copied.
            let copy = doc.attach_shadow_with(dst, init);
            doc.nodes[copy].shadow_reference_target = ref_target;
            work.push((shadow, copy));
        };
        clone_shadow(self, id, root, &mut work);
        if deep {
            work.push((id, root));
        }
        while let Some((src, dst)) = work.pop() {
            for i in 0..self.nodes[src].children.len() {
                let child = self.nodes[src].children[i];
                if exclude(&self.nodes[child].data) {
                    continue;
                }
                let copy = self.create(self.nodes[child].data.clone());
                if let Some(ns) = self.namespaces.get(&child).cloned() {
                    self.namespaces.insert(copy, ns);
                }
                if let Some(prefix) = self.prefixes.get(&child).cloned() {
                    self.prefixes.insert(copy, prefix);
                }
                self.append(dst, copy);
                clone_shadow(self, child, copy, &mut work);
                work.push((child, copy));
            }
            if let (Some(from), Some(to)) = (self.nodes[src].template_contents, self.nodes[dst].template_contents) {
                work.push((from, to));
            }
        }
        root
    }

    /// What a fragment parser needs to know about `id` to parse markup "as
    /// if inside" it. None if `id` is not an element.
    pub fn fragment_context(&self, id: NodeId) -> Option<crate::FragmentContext<'_>> {
        let element = self.element(id)?;
        let mut in_form = false;
        let mut current = Some(id);
        while let Some(n) = current {
            if self.is_shadow_root(n) {
                break;
            }
            in_form |= self.element(n).is_some_and(|e| e.is_html("form"));
            current = self.nodes[n].parent;
        }
        Some(crate::FragmentContext {
            element,
            quirks_mode: self.quirks_mode,
            limited_quirks_mode: self.limited_quirks_mode,
            in_form,
        })
    }

    /// Move the children of `source_parent` from an owned temporary [`Document`]
    /// into `parent` (appended at the end) without cloning node data, strings,
    /// or attribute vectors. Used by [`Document::set_inner_html`].
    fn move_children_from(&mut self, parent: NodeId, mut source: Document, source_parent: NodeId) {
        let root_children = std::mem::take(&mut source.nodes[source_parent].children);
        if root_children.is_empty() {
            return;
        }
        // Reserve capacity in the target arena upfront to avoid repeated reallocs.
        self.nodes.reserve(source.nodes.len());
        self.nodes[parent].children.reserve(root_children.len());
        let mut work: Vec<(NodeId, NodeId)> = Vec::with_capacity(root_children.len().max(64));
        for &c in root_children.iter().rev() {
            work.push((c, parent));
        }
        while let Some((src, dst_parent)) = work.pop() {
            let data = std::mem::replace(&mut source.nodes[src].data, NodeData::Document);
            if matches!(data, NodeData::Document) {
                continue;
            }
            let copy = self.create(data);
            // Append directly: `copy` is freshly created so it has no parent.
            let pos = self.nodes[dst_parent].children.len();
            let slot = pos.wrapping_add(self.nodes[dst_parent].child_base);
            self.nodes[dst_parent].children.push(copy);
            self.nodes[copy].parent = Some(dst_parent);
            self.nodes[copy].index = slot;

            let mut src_children = std::mem::take(&mut source.nodes[src].children);
            if !src_children.is_empty() {
                for &c in src_children.iter().rev() {
                    work.push((c, copy));
                }
                src_children.clear();
                self.nodes[copy].children = src_children;
            }
            if let (Some(from), Some(to)) = (source.nodes[src].template_contents, self.nodes[copy].template_contents) {
                let mut tpl_children = std::mem::take(&mut source.nodes[from].children);
                if !tpl_children.is_empty() {
                    for &c in tpl_children.iter().rev() {
                        work.push((c, to));
                    }
                    tpl_children.clear();
                    self.nodes[to].children = tpl_children;
                }
            }
            if let Some(src_sr) = source.nodes[src].shadow_root {
                let init = source.nodes[src_sr].shadow_init.unwrap_or_default();
                let ref_target = std::mem::take(&mut source.nodes[src_sr].shadow_reference_target);
                let dst_sr = self.attach_shadow_with(copy, init);
                self.nodes[dst_sr].shadow_reference_target = ref_target;
                let mut sr_children = std::mem::take(&mut source.nodes[src_sr].children);
                if !sr_children.is_empty() {
                    for &c in sr_children.iter().rev() {
                        work.push((c, dst_sr));
                    }
                    sr_children.clear();
                    self.nodes[dst_sr].children = sr_children;
                }
            }
        }
    }

    /// `element.innerHTML = html`: parse `html` with the element as context
    /// (the HTML fragment parsing algorithm) and replace its children with the
    /// result. For a `<template>` the template contents are replaced. Does
    /// nothing on nodes that are not elements.
    pub fn set_inner_html(&mut self, id: NodeId, html: &str) {
        self.set_html_inner(id, html, false);
    }

    /// `element.setHTMLUnsafe(html)` / `shadowRoot.setHTMLUnsafe(html)`: like
    /// [`Document::set_inner_html`], but allows declarative shadow roots.
    pub fn set_html_unsafe(&mut self, id: NodeId, html: &str) {
        self.set_html_inner(id, html, true);
    }

    fn set_html_inner(&mut self, id: NodeId, html: &str, allow_declarative_shadow_roots: bool) {
        // A shadow root parses in the context of its host.
        let context_node = if self.is_shadow_root(id) { self.nodes[id].parent.unwrap_or(id) } else { id };
        let Some(context) = self.fragment_context(context_node) else {
            return;
        };
        let options = crate::ParseOptions {
            scripting: self.scripting && !self.in_template_contents(id),
            ..Default::default()
        };
        let mut fragment = crate::parse_fragment_with(html, &context, &options);
        if allow_declarative_shadow_roots {
            fragment.attach_declarative_shadow_roots();
        }
        let target = self.nodes[id].template_contents.unwrap_or(id);
        self.remove_children(target);
        self.move_children_from(target, fragment, Self::ROOT);
    }

    /// `element.insertAdjacentHTML(pos, html)`: parse `html` in the context of
    /// the insertion parent and insert directly at `pos` (`0` = beforebegin,
    /// `1` = afterbegin, `2` = beforeend, `3` = afterend). Returns `None` when
    /// the context needs fallback (e.g. `<html>` or non-element parent), or
    /// `Some((parent, inserted_top_level_nodes))`.
    pub fn insert_adjacent_html(&mut self, id: NodeId, pos: u8, html: &str) -> Option<(NodeId, Vec<NodeId>)> {
        let (parent, reference) = match pos {
            0 => (self.nodes[id].parent?, Some(id)),
            1 => (id, self.nodes[id].children.first().copied()),
            2 => (id, None),
            3 => {
                let p = self.nodes[id].parent?;
                let next = self.index_in_parent(id).and_then(|i| self.nodes[p].children.get(i + 1).copied());
                (p, next)
            }
            _ => return None,
        };
        if self.element(parent).is_none_or(|e| e.is_html("html") || e.is_html("template")) {
            return None;
        }
        let context = self.fragment_context(parent)?;
        let options = crate::ParseOptions {
            scripting: self.scripting && !self.in_template_contents(parent),
            ..Default::default()
        };
        let fragment = crate::parse_fragment_with(html, &context, &options);
        if fragment.nodes[Self::ROOT].children.is_empty() {
            return Some((parent, Vec::new()));
        }
        if let Some(ref_node) = reference {
            let tmp_frag = self.create(NodeData::DocumentFragment);
            self.move_children_from(tmp_frag, fragment, Self::ROOT);
            let inserted = self.nodes[tmp_frag].children.clone();
            if !inserted.is_empty() {
                self.insert_before(parent, tmp_frag, Some(ref_node));
            }
            Some((parent, inserted))
        } else {
            let old_len = self.nodes[parent].children.len();
            self.move_children_from(parent, fragment, Self::ROOT);
            let inserted = self.nodes[parent].children[old_len..].to_vec();
            Some((parent, inserted))
        }
    }

    // ----- Reading the tree --------------------------------------------------------------

    /// All nodes below `id` in tree order, not including `id` itself.
    /// Template contents are not part of the tree.
    pub fn descendants(&self, id: NodeId) -> Descendants<'_> {
        Descendants { doc: self, stack: self.nodes[id].children.iter().rev().copied().collect() }
    }

    /// Like [`Document::descendants`], but entering shadow trees too: a
    /// host's shadow root and its contents come before its own children.
    pub fn composed_descendants(&self, id: NodeId) -> ComposedDescendants<'_> {
        let mut stack: Vec<NodeId> = self.nodes[id].children.iter().rev().copied().collect();
        // The node's own shadow tree comes first, as for its descendants.
        if let Some(root) = self.nodes[id].shadow_root {
            stack.push(root);
        }
        ComposedDescendants { doc: self, stack }
    }

    /// The shadow root attached to an element.
    pub fn shadow_root(&self, id: NodeId) -> Option<NodeId> {
        self.nodes.get(id)?.shadow_root
    }

    /// Whether `id` is a shadow root (the fragment of some host).
    pub fn is_shadow_root(&self, id: NodeId) -> bool {
        self.nodes[id].parent.is_some_and(|host| self.nodes[host].shadow_root == Some(id))
    }

    /// The flat-tree parent element/node of `id` (Shadow DOM §3.5):
    /// light-DOM children of a shadow host map to their assigned `<slot>`, and
    /// direct children of a shadow root jump over the fragment to the host.
    pub fn flat_parent(&self, id: NodeId) -> Option<NodeId> {
        let p = self.parent(id)?;
        if self.is_shadow_root(p) {
            return self.parent(p);
        }
        if !self.is_shadow_root(id) {
            if let Some(sr) = self.shadow_root(p) {
                let want = self.element(id).and_then(|e| e.attr("slot")).unwrap_or("");
                for n in self.descendants(sr) {
                    if let Some(s) = self.element(n).filter(|s| s.is_html("slot")) {
                        if s.attr("name").unwrap_or("") == want {
                            return Some(n);
                        }
                    }
                }
            }
        }
        Some(p)
    }

    /// Give `host` an (empty) open shadow root, or return the one it has.
    pub fn attach_shadow(&mut self, host: NodeId) -> NodeId {
        self.attach_shadow_with(host, ShadowRootInit::default())
    }

    /// `attachShadow(init)`: give `host` an empty shadow root with these
    /// settings, or return the one it has (whose settings stay as they are).
    pub fn attach_shadow_with(&mut self, host: NodeId, init: ShadowRootInit) -> NodeId {
        if let Some(root) = self.nodes[host].shadow_root {
            return root;
        }
        let root = self.create(NodeData::DocumentFragment);
        self.nodes[root].parent = Some(host);
        self.nodes[root].shadow_init = Some(init);
        self.nodes[host].shadow_root = Some(root);
        root
    }

    /// The settings of a shadow root (None for anything else).
    pub fn shadow_root_init(&self, root: NodeId) -> Option<ShadowRootInit> {
        if !self.is_shadow_root(root) {
            return None;
        }
        Some(self.nodes[root].shadow_init.unwrap_or_default())
    }

    /// Update the recorded settings of an existing shadow root.
    pub fn set_shadow_root_init(&mut self, root: NodeId, init: ShadowRootInit) {
        if self.is_shadow_root(root) {
            self.nodes[root].shadow_init = Some(init);
        }
    }

    /// The `referenceTarget` string of a shadow root, if set.
    pub fn shadow_root_reference_target(&self, root: NodeId) -> Option<&str> {
        if !self.is_shadow_root(root) {
            return None;
        }
        self.nodes[root].shadow_reference_target.as_deref()
    }

    /// Update the `referenceTarget` string of an existing shadow root.
    pub fn set_shadow_root_reference_target(&mut self, root: NodeId, value: Option<String>) {
        if self.is_shadow_root(root) {
            self.nodes[root].shadow_reference_target = value;
        }
    }

    /// Declarative shadow DOM: each `<template shadowrootmode>` becomes the
    /// shadow root of its parent (unless that parent is not a valid shadow host
    /// or already has one), and leaves the tree. The mode and the
    /// `shadowrootdelegatesfocus`, `shadowrootclonable`,
    /// `shadowrootserializable`, `shadowrootslotassignment`,
    /// `shadowrootreferencetarget` and `shadowrootcustomelementregistry` flags
    /// are recorded.
    pub fn attach_declarative_shadow_roots(&mut self) {
        for id in 0..self.nodes.len() {
            let Some(e) = self.element(id).filter(|e| e.is_html("template")) else { continue };
            let mode = match e.attr("shadowrootmode") {
                Some(m) if m.eq_ignore_ascii_case("open") => ShadowRootMode::Open,
                Some(m) if m.eq_ignore_ascii_case("closed") => ShadowRootMode::Closed,
                _ => continue,
            };
            let slot_assignment = match e.attr("shadowrootslotassignment") {
                Some(v) if v.eq_ignore_ascii_case("manual") => SlotAssignmentMode::Manual,
                _ => SlotAssignmentMode::Named,
            };
            let reference_target = e.attr("shadowrootreferencetarget").map(str::to_owned);
            let init = ShadowRootInit {
                mode,
                delegates_focus: e.attr("shadowrootdelegatesfocus").is_some(),
                clonable: e.attr("shadowrootclonable").is_some(),
                serializable: e.attr("shadowrootserializable").is_some(),
                declarative: true,
                slot_assignment,
                custom_element_registry_null: e.attr("shadowrootcustomelementregistry").is_some(),
            };
            let (Some(host), Some(contents)) = (self.nodes[id].parent, self.nodes[id].template_contents) else { continue };
            let Some(host_el) = self.element(host) else { continue };
            if !is_valid_shadow_host(host_el) || self.nodes[host].shadow_root.is_some() {
                continue;
            }
            self.detach(id);
            self.nodes[id].template_contents = None;
            self.nodes[contents].parent = Some(host);
            self.nodes[contents].shadow_init = Some(init);
            self.nodes[contents].shadow_reference_target = reference_target;
            self.nodes[host].shadow_root = Some(contents);
        }
    }

    /// The encoding the document's `<meta>` elements declare: what the
    /// parser's `meta` rules would "change the encoding" to. The first HTML
    /// `<meta>` in tree order with a `charset` naming a known encoding, or
    /// with `http-equiv=content-type` and a `content` charset, decides;
    /// UTF-16 counts as UTF-8 and x-user-defined as windows-1252.
    pub fn meta_declared_encoding(&self) -> Option<crate::encoding::Encoding> {
        use crate::encoding::{Encoding, charset_from_content};
        self.descendants(Self::ROOT).filter_map(|id| self.element(id).filter(|e| e.is_html("meta"))).find_map(|e| {
            let declared = match e.attr("charset").and_then(Encoding::for_label) {
                Some(enc) => enc,
                None if e.attr("http-equiv").is_some_and(|v| v.eq_ignore_ascii_case("content-type")) => {
                    charset_from_content(e.attr("content")?.as_bytes())?
                }
                None => return None,
            };
            Some(match declared {
                Encoding::Utf16Be | Encoding::Utf16Le => Encoding::Utf8,
                Encoding::XUserDefined => Encoding::Windows1252,
                e => e,
            })
        })
    }

    /// The first element with this HTML tag name, in tree order.
    /// The document's root element.
    pub fn document_element(&self) -> Option<NodeId> {
        self.children(Self::ROOT).iter().copied().find(|&c| self.element(c).is_some())
    }

    /// Temporarily swaps `Document::ROOT`'s children with another detached
    /// `NodeData::Document` root's children (e.g. an inline `<iframe>` document),
    /// updating direct children's `parent` links. Call a second time with the
    /// same `other_root` to restore.
    pub fn swap_root(&mut self, other_root: NodeId) {
        if other_root == Self::ROOT || other_root >= self.nodes.len() {
            return;
        }
        let main_children = std::mem::take(&mut self.nodes[Self::ROOT].children);
        let other_children = std::mem::take(&mut self.nodes[other_root].children);
        for &c in &other_children {
            self.nodes[c].parent = Some(Self::ROOT);
        }
        for &c in &main_children {
            self.nodes[c].parent = Some(other_root);
        }
        self.nodes[Self::ROOT].children = other_children;
        self.nodes[other_root].children = main_children;
    }

    pub fn find_element(&self, name: &str) -> Option<NodeId> {
        self.descendants(Self::ROOT).find(|&id| self.element(id).is_some_and(|e| e.is_html(name)))
    }

    /// The DOM `textContent` getter: for a text, comment or processing
    /// instruction node its data; for an element or fragment the
    /// concatenated data of all its descendant text nodes, in tree order
    /// (template contents are not descendants). A doctype gives "". The
    /// document itself, for which the DOM says null, also gives the text of
    /// all its descendants, which is what callers here want.
    pub fn text_content(&self, id: NodeId) -> String {
        match &self.nodes[id].data {
            NodeData::Text(t) | NodeData::Comment(t) => return t.clone(),
            NodeData::ProcessingInstruction { data, .. } => return data.clone(),
            NodeData::Doctype { .. } => return String::new(),
            _ => {}
        }
        // Two passes: size the buffer first, so a large document is copied
        // once instead of being regrown.
        let texts = || {
            self.descendants(id).filter_map(|n| match &self.nodes[n].data {
                NodeData::Text(t) => Some(t.as_str()),
                _ => None,
            })
        };
        let mut out = String::with_capacity(texts().map(str::len).sum());
        texts().for_each(|t| out.push_str(t));
        out
    }

    /// The DOM's "child text content": the data of the node's text children
    /// only, in order. This (not [`Document::text_content`]) is what the
    /// spec uses for the source of `<script>` and `<style>` and for
    /// `<title>`.
    pub fn child_text_content(&self, id: NodeId) -> String {
        let mut out = String::new();
        for &c in &self.nodes[id].children {
            if let NodeData::Text(t) = &self.nodes[c].data {
                out.push_str(t);
            }
        }
        out
    }

    /// `document.title`: the child text content of the first HTML `<title>`
    /// in tree order, with ASCII whitespace stripped and collapsed (other
    /// white space, such as U+00A0, is kept). None when there is no title or
    /// it is blank.
    pub fn title(&self) -> Option<String> {
        let title = self.find_element("title")?;
        let text = strip_and_collapse_ascii_whitespace(&self.child_text_content(title));
        (!text.is_empty()).then_some(text)
    }

    /// DOM `normalize()`: in the subtree of `id`, remove empty text nodes
    /// and merge each run of adjacent text nodes into the first of them.
    pub fn normalize(&mut self, id: NodeId) {
        let mut parents: Vec<NodeId> = vec![id];
        parents.extend(self.descendants(id).filter(|&n| !self.nodes[n].children.is_empty()));
        for parent in parents {
            let mut i = 0;
            while i < self.nodes[parent].children.len() {
                let child = self.nodes[parent].children[i];
                if !matches!(self.nodes[child].data, NodeData::Text(_)) {
                    i += 1;
                    continue;
                }
                // Pull the data of the following text siblings into `child`.
                let mut merged = String::new();
                while let Some(&next) = self.nodes[parent].children.get(i + 1) {
                    let NodeData::Text(t) = &self.nodes[next].data else { break };
                    merged.push_str(t);
                    self.detach(next);
                }
                if let NodeData::Text(t) = &mut self.nodes[child].data {
                    t.push_str(&merged);
                    if t.is_empty() {
                        self.detach(child);
                        continue;
                    }
                }
                i += 1;
            }
        }
    }

    // ----- Serializing -------------------------------------------------------------------

    /// The markup of the node's children: the HTML fragment serialization
    /// algorithm, spec section 13.3. For a `<template>`, of its contents.
    pub fn inner_html(&self, id: NodeId) -> String {
        self.get_html(id, &SerializeOptions::default())
    }

    /// `getHTML(options)`: [`Document::inner_html`], also serializing shadow
    /// roots (of `id` and of every element inside it) as declarative
    /// `<template shadowrootmode>` elements when the options ask for them.
    pub fn get_html(&self, id: NodeId, options: &SerializeOptions) -> String {
        let mut out = String::new();
        if self.element(id).is_some_and(serializes_as_void) {
            return out;
        }
        // For a template, its contents (which are never a shadow host).
        let container = self.nodes[id].template_contents.unwrap_or(id);
        self.serialize_nodes(&[], None, Some(container), options, &mut out);
        out
    }

    /// The markup of the node itself and everything in it.
    pub fn outer_html(&self, id: NodeId) -> String {
        let mut out = String::new();
        let options = SerializeOptions::default();
        match &self.nodes[id].data {
            NodeData::Document | NodeData::DocumentFragment => {
                self.serialize_nodes(&[], None, Some(id), &options, &mut out)
            }
            _ => self.serialize_nodes(&[id], self.nodes[id].parent, None, &options, &mut out),
        }
        out
    }

    /// The shadow root of `host` that serialization with `options` includes.
    fn serialized_shadow_root(&self, host: NodeId, options: &SerializeOptions) -> Option<NodeId> {
        let root = self.nodes[host].shadow_root?;
        let serializable = self.nodes[root].shadow_init.is_some_and(|i| i.serializable);
        ((serializable && options.serializable_shadow_roots) || options.shadow_roots.contains(&root)).then_some(root)
    }

    /// Serialize `nodes`, children of `parent`, in order; or, with
    /// `children_of`, the children of that node (and its shadow root, if the
    /// options say so). Iterative, so that a pathologically deep tree cannot
    /// overflow the call stack.
    fn serialize_nodes(
        &self,
        nodes: &[NodeId],
        parent: Option<NodeId>,
        children_of: Option<NodeId>,
        options: &SerializeOptions,
        out: &mut String,
    ) {
        enum Step {
            Open(NodeId, Option<NodeId>),
            Close(NodeId),
            CloseShadow,
        }
        let mut work: Vec<Step> = nodes.iter().rev().map(|&n| Step::Open(n, parent)).collect();
        // Queue the children of `container` (an element, its template
        // contents, a fragment or the document). When `container` is a
        // shadow host whose shadow root is included, that comes first, as a
        // declarative `<template>`: its start tag is written right away.
        let push_contents = |work: &mut Vec<Step>, out: &mut String, container: NodeId| {
            work.extend(self.nodes[container].children.iter().rev().map(|&c| Step::Open(c, Some(container))));
            if let Some(root) = self.serialized_shadow_root(container, options) {
                let init = self.nodes[root].shadow_init.unwrap_or_default();
                out.push_str("<template shadowrootmode=\"");
                out.push_str(match init.mode {
                    ShadowRootMode::Open => "open",
                    ShadowRootMode::Closed => "closed",
                });
                out.push('"');
                if init.delegates_focus {
                    out.push_str(" shadowrootdelegatesfocus=\"\"");
                }
                if init.serializable {
                    out.push_str(" shadowrootserializable=\"\"");
                }
                if init.slot_assignment == SlotAssignmentMode::Manual {
                    out.push_str(" shadowrootslotassignment=\"manual\"");
                }
                if init.clonable {
                    out.push_str(" shadowrootclonable=\"\"");
                }
                if let Some(ref rt) = self.nodes[root].shadow_reference_target {
                    out.push_str(" shadowrootreferencetarget=\"");
                    escape_into(out, rt, true);
                    out.push('"');
                }
                if init.custom_element_registry_null {
                    out.push_str(" shadowrootcustomelementregistry=\"\"");
                }
                out.push('>');
                work.push(Step::CloseShadow);
                work.extend(self.nodes[root].children.iter().rev().map(|&c| Step::Open(c, Some(root))));
            }
        };
        if let Some(container) = children_of {
            push_contents(&mut work, out, container);
        }
        while let Some(step) = work.pop() {
            let (id, parent) = match step {
                Step::Close(id) => {
                    if let Some(e) = self.element(id) {
                        out.push_str("</");
                        out.push_str(&e.name);
                        out.push('>');
                    }
                    continue;
                }
                Step::CloseShadow => {
                    out.push_str("</template>");
                    continue;
                }
                Step::Open(id, parent) => (id, parent),
            };
            match &self.nodes[id].data {
                NodeData::Element(e) => {
                    out.push('<');
                    out.push_str(&e.name);
                    for a in &e.attrs {
                        // Attributes are stored by qualified name, which is
                        // also their serialized name (`xlink:href`,
                        // `xml:lang`, `xmlns:xlink`, ...).
                        out.push(' ');
                        out.push_str(&a.name);
                        out.push_str("=\"");
                        escape_into(out, &a.value, true);
                        out.push('"');
                    }
                    out.push('>');
                    if serializes_as_void(e) {
                        continue;
                    }
                    work.push(Step::Close(id));
                    let container = self.nodes[id].template_contents.unwrap_or(id);
                    push_contents(&mut work, out, container);
                }
                NodeData::Text(t) => {
                    // `parent` is the template contents fragment for text in
                    // a template, so that is never literal.
                    let literal = parent.and_then(|p| self.element(p)).is_some_and(|p| {
                        p.namespace == Namespace::Html
                            && (matches!(
                                p.name.as_str(),
                                "style" | "script" | "xmp" | "iframe" | "noembed" | "noframes" | "plaintext"
                            ) || (p.name == "noscript" && self.scripting && !self.in_template_contents(id)))
                    });
                    if literal {
                        out.push_str(t);
                    } else {
                        escape_into(out, t, false);
                    }
                }
                NodeData::Comment(c) => {
                    out.push_str("<!--");
                    out.push_str(c);
                    out.push_str("-->");
                }
                NodeData::ProcessingInstruction { target, data } => {
                    out.push_str("<?");
                    out.push_str(target);
                    out.push(' ');
                    out.push_str(data);
                    out.push_str("?>");
                }
                NodeData::Doctype { name, .. } => {
                    out.push_str("<!DOCTYPE ");
                    out.push_str(name);
                    out.push('>');
                }
                NodeData::Document | NodeData::DocumentFragment => {
                    push_contents(&mut work, out, id);
                }
            }
        }
    }

    /// The tree in the html5lib-tests format, for testing.
    pub fn dump(&self) -> String {
        self.dump_children(Self::ROOT)
    }

    /// The subtree below `id` in the html5lib-tests format (see the README of
    /// the tree construction tests): one `| `-prefixed line per node, two
    /// spaces of indent per level, attributes sorted, template contents under
    /// a `content` line.
    pub fn dump_children(&self, id: NodeId) -> String {
        let mut out = String::new();
        // (node, depth, whether this is the "content" line of a template).
        let mut work: Vec<(NodeId, usize, bool)> =
            self.nodes[id].children.iter().rev().map(|&c| (c, 0, false)).collect();
        while let Some((id, depth, is_contents)) = work.pop() {
            let indent = "  ".repeat(depth);
            if is_contents {
                out.push_str(&format!("| {indent}content\n"));
                work.extend(self.nodes[id].children.iter().rev().map(|&c| (c, depth + 1, false)));
                continue;
            }
            match &self.nodes[id].data {
                NodeData::Document | NodeData::DocumentFragment => {}
                NodeData::Doctype { name, public_id, system_id } => {
                    if public_id.is_empty() && system_id.is_empty() {
                        out.push_str(&format!("| {indent}<!DOCTYPE {name}>\n"));
                    } else {
                        out.push_str(&format!("| {indent}<!DOCTYPE {name} \"{public_id}\" \"{system_id}\">\n"));
                    }
                }
                NodeData::Text(t) => out.push_str(&format!("| {indent}\"{t}\"\n")),
                NodeData::Comment(c) => out.push_str(&format!("| {indent}<!-- {c} -->\n")),
                NodeData::ProcessingInstruction { target, data } => {
                    out.push_str(&format!("| {indent}<?{target} {data}?>\n"));
                }
                NodeData::Element(e) => {
                    let prefix = match e.namespace {
                        Namespace::Html => "",
                        Namespace::Svg => "svg ",
                        Namespace::MathMl => "math ",
                        Namespace::Other => "other ",
                    };
                    out.push_str(&format!("| {indent}<{prefix}{}>\n", e.name));
                    let mut attrs: Vec<(String, &str)> = e
                        .attrs
                        .iter()
                        .map(|a| {
                            let name = match foreign_attribute(&a.name) {
                                Some(("", local)) if e.namespace != Namespace::Html => {
                                    format!("xmlns {local}")
                                }
                                Some((prefix, local)) if e.namespace != Namespace::Html => {
                                    format!("{prefix} {local}")
                                }
                                _ => a.name.clone(),
                            };
                            (name, a.value.as_str())
                        })
                        .collect();
                    attrs.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
                    for (name, value) in attrs {
                        out.push_str(&format!("| {indent}  {name}=\"{value}\"\n"));
                    }
                }
            }
            // Children are pushed first so the template contents come out
            // before them.
            work.extend(self.nodes[id].children.iter().rev().map(|&c| (c, depth + 1, false)));
            if let Some(contents) = self.nodes[id].template_contents {
                work.push((contents, depth + 1, true));
            }
        }
        out
    }
}

pub struct Descendants<'a> {
    doc: &'a Document,
    stack: Vec<NodeId>,
}

pub struct ComposedDescendants<'a> {
    doc: &'a Document,
    stack: Vec<NodeId>,
}

impl Iterator for ComposedDescendants<'_> {
    type Item = NodeId;
    fn next(&mut self) -> Option<NodeId> {
        let id = self.stack.pop()?;
        let node = &self.doc.nodes[id];
        self.stack.extend(node.children.iter().rev());
        if let Some(root) = node.shadow_root {
            self.stack.push(root);
        }
        Some(id)
    }
}

impl Iterator for Descendants<'_> {
    type Item = NodeId;
    fn next(&mut self) -> Option<NodeId> {
        let id = self.stack.pop()?;
        self.stack.extend(self.doc.nodes[id].children.iter().rev());
        Some(id)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn custom_element_names() {
        for ok in ["x-y", "w-icon", "my-el.v2", "a-é"] {
            assert!(is_valid_custom_element_name(ok), "{ok}");
        }
        for bad in ["div", "-x", "1-x", "X-y", "x-Y", "font-face", "annotation-xml", "x y-z", ""] {
            assert!(!is_valid_custom_element_name(bad), "{bad}");
        }
    }

    use super::*;
    use crate::parse;

    #[test]
    fn snapshots_share_untouched_blocks_and_isolate_mutations() {
        let mut doc = Document::new();
        let body = doc.create_element("body");
        doc.append_child(Document::ROOT, body);
        for _ in 0..(NodeArena::BLOCK * 2) {
            let item = doc.create_element("div");
            doc.append_child(body, item);
        }
        let mut snapshot = doc.clone();
        let last = doc.nodes.len() - 1;
        assert!(Arc::ptr_eq(&doc.nodes.blocks[2], &snapshot.nodes.blocks[2]));
        doc.set_attribute(last, "class", "over");
        doc.remove_child(last);
        let fresh = doc.create_text("new");
        doc.append_child(body, fresh);
        snapshot.set_attribute(body, "id", "old");
        assert_eq!(snapshot.element(last).unwrap().attr("class"), None);
        assert_eq!(snapshot.parent(last), Some(body));
        assert_eq!(snapshot.children(body).last(), Some(&last));
        assert!(snapshot.nodes.get(fresh).is_none());
        assert_eq!(doc.element(body).unwrap().attr("id"), None);
        assert_eq!(doc.nodes.iter().count(), doc.nodes.len());
        assert_eq!(doc.parent(last), None);
        assert!(Arc::ptr_eq(&doc.nodes.blocks[1], &snapshot.nodes.blocks[1]));
        assert!(!Arc::ptr_eq(&doc.nodes.blocks[2], &snapshot.nodes.blocks[2]));
    }

    #[test]
    fn mutation_helpers() {
        let mut doc = parse("<body><p id=a>one</p></body>");
        let body = doc.find_element("body").unwrap();
        let p = doc.find_element("p").unwrap();
        let div = doc.create_element("div");
        let text = doc.create_text("two");
        let comment = doc.create_comment("c");
        assert!(doc.append_child(div, text));
        assert!(doc.insert_before(body, div, Some(p)));
        assert!(doc.append_child(body, comment));
        doc.set_attribute(div, "class", "x");
        doc.set_attribute(div, "class", "a\"b");
        assert_eq!(doc.attribute(div, "class"), Some("a\"b"));
        assert_eq!(doc.inner_html(body), "<div class=\"a&quot;b\">two</div><p id=\"a\">one</p><!--c-->");
        assert!(doc.remove_attribute(div, "class"));
        assert!(!doc.remove_attribute(div, "class"));
        doc.remove_child(p);
        assert_eq!(doc.parent(p), None);
        doc.set_text_content(div, "a<b");
        assert_eq!(doc.outer_html(div), "<div>a&lt;b</div>");
        assert_eq!(doc.inner_html(body), "<div>a&lt;b</div><!--c-->");
        // No cycles.
        assert!(!doc.append_child(div, body));
        assert!(!doc.append_child(div, div));
        assert!(!doc.append_child(text, comment));
        // Fragments dissolve into their children.
        let frag = doc.create_fragment();
        let (a, b) = (doc.create_element("a"), doc.create_element("b"));
        doc.append_child(frag, a);
        doc.append_child(frag, b);
        assert!(doc.insert_before(body, frag, Some(div)));
        assert_eq!(doc.inner_html(body), "<a></a><b></b><div>a&lt;b</div><!--c-->");
        assert!(doc.children(frag).is_empty());
    }

    #[test]
    fn serialization() {
        let src = "<!DOCTYPE html><html><head><style>a>b{}</style></head><body>\
                   <p title=\"&quot;&amp;\">a&lt;b&amp;c&nbsp;d<br><img src=\"x\"><!--c--></p>\
                   <svg viewBox=\"0 0 1 1\" xlink:href=\"#a\"><foreignObject></foreignObject></svg>\
                   <template><td>x</td></template><script>1<2&&3</script></body></html>";
        let doc = parse(src);
        assert_eq!(doc.outer_html(Document::ROOT), src);
        let template = doc.find_element("template").unwrap();
        assert_eq!(doc.inner_html(template), "<td>x</td>");
        assert_eq!(doc.outer_html(template), "<template><td>x</td></template>");
        assert_eq!(doc.inner_html(doc.find_element("br").unwrap()), "");
    }

    #[test]
    fn inner_html_setter() {
        let mut doc = parse("<table><tbody><tr id=r></tr></tbody></table><template id=t></template><div></div>");
        let tr = doc.find_element("tr").unwrap();
        doc.set_inner_html(tr, "<td>1<td>2");
        assert_eq!(doc.outer_html(tr), "<tr id=\"r\"><td>1</td><td>2</td></tr>");
        let template = doc.find_element("template").unwrap();
        doc.set_inner_html(template, "<tr><td>x");
        assert!(doc.children(template).is_empty());
        assert_eq!(doc.inner_html(template), "<tr><td>x</td></tr>");
        let div = doc.find_element("div").unwrap();
        doc.set_inner_html(div, "a<template><b>c</b></template>");
        let inner = doc.children(div)[1];
        assert_eq!(doc.inner_html(inner), "<b>c</b>");
        assert_eq!(doc.inner_html(div), "a<template><b>c</b></template>");
        // The template guard also sees through template contents.
        let contents = doc.template_contents(inner).unwrap();
        assert!(!doc.append_child(contents, div));
    }
}

#[cfg(test)]
mod sibling_tests {
    use super::*;
    use crate::parse;

    /// Every child's cached index matches its real position.
    pub(crate) fn check_indices(doc: &Document) {
        for (id, node) in doc.nodes.iter().enumerate() {
            for (i, &c) in node.children.iter().enumerate() {
                assert_eq!(doc.nodes[c].parent, Some(id));
                assert_eq!(doc.nodes[c].index.wrapping_sub(node.child_base), i, "stale index for node {c}");
            }
        }
    }

    #[test]
    fn sibling_navigation() {
        let mut doc = parse("<body><p>a</p>text<!--c--><span>b</span><i></i>");
        check_indices(&doc);
        let body = doc.find_element("body").unwrap();
        let p = doc.first_child(body).unwrap();
        assert_eq!(doc.previous_sibling(p), None);
        let text = doc.next_sibling(p).unwrap();
        assert!(matches!(doc.node(text).data, NodeData::Text(_)));
        let span = doc.find_element("span").unwrap();
        assert_eq!(doc.next_element_sibling(p), Some(span));
        assert_eq!(doc.previous_element_sibling(span), Some(p));
        let i = doc.last_child(body).unwrap();
        assert_eq!(doc.next_sibling(i), None);
        assert_eq!(doc.element_children(body).count(), 3);
        assert_eq!(doc.index_in_parent(span), Some(3));
        assert_eq!(doc.ancestors(span).count(), 3); // body, html, document

        // Mutations keep the indices right.
        doc.remove_child(text);
        check_indices(&doc);
        assert_eq!(doc.next_sibling(p), doc.children(body).get(1).copied());
        let x = doc.create_element("x");
        doc.insert_before(body, x, Some(p));
        check_indices(&doc);
        assert_eq!(doc.index_in_parent(span), Some(3));
        let frag = doc.create_fragment();
        let (a, b) = (doc.create_element("a"), doc.create_element("b"));
        doc.append_child(frag, a);
        doc.append_child(frag, b);
        doc.insert_before(body, frag, Some(span));
        check_indices(&doc);
        assert_eq!(doc.inner_html(body), "<x></x><p>a</p><!--c--><a></a><b></b><span>b</span><i></i>");

        // A shadow root is not a child of its host.
        let root = doc.attach_shadow(span);
        assert_eq!(doc.index_in_parent(root), None);
        assert_eq!(doc.next_sibling(root), None);

        // Direct edits of `children` do not produce wrong answers.
        doc.nodes[body].children.swap(0, 1);
        assert_eq!(doc.index_in_parent(x), Some(1));
        assert_eq!(doc.next_sibling(x), Some(doc.children(body)[2]));
    }

    #[test]
    fn replace_child() {
        let mut doc = parse("<body><a></a><b></b><c></c>");
        let body = doc.find_element("body").unwrap();
        let [a, b, c] = [doc.children(body)[0], doc.children(body)[1], doc.children(body)[2]];
        let d = doc.create_element("d");
        assert!(doc.replace_child(body, d, b));
        assert_eq!(doc.inner_html(body), "<a></a><d></d><c></c>");
        assert_eq!(doc.parent(b), None);
        // Replace with the following sibling: it moves into place.
        assert!(doc.replace_child(body, c, a));
        assert_eq!(doc.inner_html(body), "<c></c><d></d>");
        // Replace with the preceding sibling.
        assert!(doc.replace_child(body, c, d));
        assert_eq!(doc.inner_html(body), "<c></c>");
        // Not a child / would make a cycle.
        assert!(!doc.replace_child(body, d, a));
        let html = doc.find_element("html").unwrap();
        assert!(!doc.replace_child(body, html, c));
        // A fragment is replaced by its children.
        let frag = doc.create_fragment();
        let (x, y) = (doc.create_element("x"), doc.create_element("y"));
        doc.append_child(frag, x);
        doc.append_child(frag, y);
        let z = doc.create_element("z");
        doc.append_child(body, z);
        assert!(doc.replace_child(body, frag, c));
        assert_eq!(doc.inner_html(body), "<x></x><y></y><z></z>");
        check_indices(&doc);
    }

    #[test]
    fn indices_survive_mixed_edits() {
        let mut doc = Document::new();
        let root = doc.create_element("div");
        let mut expected = Vec::new();
        // A tiny deterministic generator: prepend, append, insert in the
        // middle and remove anywhere, checking every index after each step.
        let mut seed = 12345u32;
        for step in 0..400 {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let r = (seed >> 8) as usize;
            if expected.is_empty() || r % 5 < 3 {
                let node = doc.create_element("x");
                let at = if expected.is_empty() { 0 } else { r % (expected.len() + 1) };
                let reference = expected.get(at).copied();
                doc.insert_before(root, node, reference);
                expected.insert(at, node);
            } else {
                let at = r % expected.len();
                doc.remove_child(expected.remove(at));
            }
            assert_eq!(doc.children(root), &expected[..], "step {step}");
            for (i, &c) in expected.iter().enumerate() {
                assert_eq!(doc.index_in_parent(c), Some(i));
                assert_eq!(doc.nodes[c].index.wrapping_sub(doc.nodes[root].child_base), i, "step {step}");
            }
        }
    }

    #[test]
    fn text_content_variants() {
        let mut doc = parse("<title>\t A \u{a0} B\n</title><body><p>x<b>y</b><!--c-->z</p><template>t</template>");
        assert_eq!(doc.title().as_deref(), Some("A \u{a0} B"));
        let p = doc.find_element("p").unwrap();
        assert_eq!(doc.text_content(p), "xyz");
        assert_eq!(doc.child_text_content(p), "xz");
        let comment = doc.children(p)[2];
        assert_eq!(doc.text_content(comment), "c");
        let x = doc.children(p)[0];
        assert_eq!(doc.text_content(x), "x");
        // Template contents are not descendants.
        let body = doc.find_element("body").unwrap();
        assert_eq!(doc.text_content(body), "xyz");
        let doctype_doc = parse("<!doctype html>");
        assert_eq!(doctype_doc.text_content(doctype_doc.children(Document::ROOT)[0]), "");
        // A title with only whitespace or child elements' text is no title.
        assert_eq!(parse("<title> \n</title>").title(), None);
        let mut d2 = parse("<title>a</title>");
        let t = d2.find_element("title").unwrap();
        let b = d2.create_element("b");
        let bt = d2.create_text("hidden");
        d2.append_child(b, bt);
        d2.append_child(t, b);
        assert_eq!(d2.title().as_deref(), Some("a"));
        // normalize(): merge runs, drop empties, recurse.
        let (t1, t2, t3) = (doc.create_text("1"), doc.create_text(""), doc.create_text("2"));
        let b_el = doc.find_element("b").unwrap();
        doc.append_child(b_el, t1);
        doc.append_child(b_el, t2);
        doc.append_child(b_el, t3);
        let e = doc.create_text("");
        doc.append_child(p, e);
        doc.normalize(body);
        assert_eq!(doc.children(b_el).len(), 1);
        assert_eq!(doc.text_content(b_el), "y12");
        assert_eq!(doc.children(p).len(), 4);
        check_indices(&doc);
    }

    #[test]
    fn get_html_with_shadow_roots() {
        let src = "<div id=h><template shadowrootmode=open shadowrootserializable shadowrootclonable>\
                   <b>s</b><span><template shadowrootmode=closed>inner</template>x</span></template><i>light</i></div>\
                   <p><template shadowrootmode=open>not serializable</template></p>";
        let mut doc = parse(src);
        let div = doc.find_element("div").unwrap();
        let root = doc.shadow_root(div).unwrap();
        let init = doc.shadow_root_init(root).unwrap();
        assert_eq!(init.mode, ShadowRootMode::Open);
        assert!(init.serializable && init.clonable && init.declarative && !init.delegates_focus);
        let span = doc.find_element("span");
        assert_eq!(span, None); // inside the shadow tree, not the light tree
        // innerHTML never includes shadow roots.
        assert_eq!(doc.inner_html(div), "<i>light</i>");
        let opts = SerializeOptions { serializable_shadow_roots: true, shadow_roots: &[] };
        assert_eq!(
            doc.get_html(div, &opts),
            "<template shadowrootmode=\"open\" shadowrootserializable=\"\" shadowrootclonable=\"\">\
             <b>s</b><span>x</span></template><i>light</i>"
        );
        // The inner closed root is listed explicitly; the <p>'s root is not
        // serializable and not listed.
        let inner_span = doc.composed_descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.is_html("span"))).unwrap();
        let inner_root = doc.shadow_root(inner_span).unwrap();
        assert_eq!(doc.shadow_root_init(inner_root).unwrap().mode, ShadowRootMode::Closed);
        let opts = SerializeOptions { serializable_shadow_roots: true, shadow_roots: &[inner_root] };
        let body = doc.find_element("body").unwrap();
        let html = doc.get_html(body, &opts);
        assert!(html.contains("<span><template shadowrootmode=\"closed\">inner</template>x</span>"), "{html}");
        assert!(html.ends_with("<p></p>"), "{html}");
        // The output round-trips through the parser.
        let again = parse(&format!("<body>{html}"));
        let body2 = again.find_element("body").unwrap();
        let opts2 = SerializeOptions { serializable_shadow_roots: true, shadow_roots: &[] };
        assert!(again.get_html(body2, &opts2).starts_with(
            "<div id=\"h\"><template shadowrootmode=\"open\" shadowrootserializable=\"\" shadowrootclonable=\"\"><b>s</b>"
        ));
        // Script-attached roots are open, not serializable.
        let p = doc.find_element("p").unwrap();
        assert_eq!(doc.shadow_root_init(doc.shadow_root(p).unwrap()), Some(ShadowRootInit { declarative: true, ..Default::default() }));
        let b = doc.create_element("b");
        let r = doc.attach_shadow_with(b, ShadowRootInit { delegates_focus: true, ..Default::default() });
        let t = doc.create_text("q");
        doc.append_child(r, t);
        assert_eq!(doc.get_html(b, &SerializeOptions { serializable_shadow_roots: false, shadow_roots: &[r] }),
            "<template shadowrootmode=\"open\" shadowrootdelegatesfocus=\"\">q</template>");
        assert_eq!(doc.shadow_root_init(b), None);

        // Cloning: a clonable shadow root comes along, even when shallow.
        let shallow = doc.clone_node(div, false);
        let copy_root = doc.shadow_root(shallow).unwrap();
        assert_ne!(copy_root, root);
        assert!(doc.children(shallow).is_empty());
        assert_eq!(doc.inner_html(copy_root), "<b>s</b><span>x</span>");
        // ...but the closed, non-clonable root inside it does not.
        let copied_span = doc.children(copy_root)[1];
        assert_eq!(doc.shadow_root(copied_span), None);
        let deep = doc.clone_node(body, true);
        let deep_div = doc.children(deep)[0];
        assert!(doc.shadow_root(deep_div).is_some());
        let deep_p = doc.children(deep)[1];
        assert_eq!(doc.shadow_root(deep_p), None);
    }

    #[test]
    fn serialization_edge_cases() {
        let mut doc = parse("<body>");
        let body = doc.find_element("body").unwrap();
        // Attribute values escape &, nbsp, quotes, < and >; text escapes
        // &, nbsp, < and > but not quotes.
        let div = doc.create_element("div");
        doc.set_attribute(div, "title", "a&b\u{a0}\"<'>");
        let t = doc.create_text("\"'<&>\u{a0}");
        doc.append_child(div, t);
        doc.append_child(body, div);
        assert_eq!(doc.outer_html(div), "<div title=\"a&amp;b&nbsp;&quot;&lt;'&gt;\">\"'&lt;&amp;&gt;&nbsp;</div>");
        // Children of a void element (made by script) are not serialized.
        let br = doc.create_element("br");
        let x = doc.create_text("x");
        doc.append_child(br, x);
        assert_eq!(doc.outer_html(br), "<br>");
        assert_eq!(doc.inner_html(br), "");
        // Raw text parents are only HTML ones.
        let svg_style = doc.create_element_ns("style", Namespace::Svg);
        let s = doc.create_text("a<b");
        doc.append_child(svg_style, s);
        assert_eq!(doc.outer_html(svg_style), "<style>a&lt;b</style>");
        let xmp = doc.create_element("xmp");
        let s2 = doc.create_text("a<b&");
        doc.append_child(xmp, s2);
        assert_eq!(doc.outer_html(xmp), "<xmp>a<b&</xmp>");
        // noscript is raw only with scripting on.
        let scripted = crate::parse_with("<body><noscript><b>&</b></noscript>", &crate::ParseOptions { scripting: true, ..Default::default() });
        let ns = scripted.find_element("noscript").unwrap();
        assert_eq!(scripted.inner_html(ns), "<b>&</b>");
        let unscripted = parse("<body><noscript>a&amp;</noscript>");
        let ns = unscripted.find_element("noscript").unwrap();
        assert_eq!(unscripted.inner_html(ns), "a&amp;");
        // Text inside template contents is never raw, even in a <script>'s
        // template ... and a template's own markup is its contents'.
        let tdoc = parse("<script><template></template></script><template><style>a&b</style>&amp;</template>");
        let template = tdoc.descendants(Document::ROOT).filter(|&n| tdoc.element(n).is_some_and(|e| e.is_html("template"))).last().unwrap();
        assert_eq!(tdoc.inner_html(template), "<style>a&b</style>&amp;");
        // Foreign attributes keep their prefixes; SVG names keep their case.
        let sdoc = parse("<svg xmlns:xlink=x><foreignobject xlink:href=#a xml:lang=en></foreignobject></svg>");
        let svg = sdoc.descendants(Document::ROOT).find(|&n| sdoc.element(n).is_some_and(|e| e.name == "svg")).unwrap();
        assert_eq!(sdoc.outer_html(svg), "<svg xmlns:xlink=\"x\"><foreignObject xlink:href=\"#a\" xml:lang=\"en\"></foreignObject></svg>");
        // Doctype: name only.
        let ddoc = parse("<!DOCTYPE html PUBLIC \"-//W3C//DTD HTML 4.01//EN\" \"x\"><p>");
        assert!(ddoc.outer_html(Document::ROOT).starts_with("<!DOCTYPE html><html>"));
    }

    #[test]
    fn indices_after_parsing_tricky_trees() {
        // Foster parenting, adoption agency, template, declarative shadow DOM.
        for src in [
            "<table><tr>a<td>b</td>c</tr>d</table>",
            "<p><b><i>x</b>y</i>z<p>w",
            "<a><p>1<a>2</a></p></a>",
            "<div><template shadowrootmode=open><b>s</b></template><i>light</i></div>",
            "<select><option>a<option>b</select><table><td>x</table>",
        ] {
            let doc = parse(src);
            check_indices(&doc);
        }
    }

    #[test]
    fn noscript_in_template_escapes_when_serialized() {
        let doc = crate::parse_with(
            "<template><noscript><div></div></noscript></template>",
            &crate::ParseOptions { scripting: true, ..Default::default() },
        );
        let template = doc.find_element("template").unwrap();
        let contents = doc.template_contents(template).unwrap();
        let noscript = doc.children(contents)[0];
        // Parsed as raw text because outer document has scripting enabled...
        assert_eq!(doc.text_content(noscript), "<div></div>");
        // ...but serialized with escaping because template contents are inert (scripting disabled).
        assert_eq!(doc.inner_html(noscript), "&lt;div&gt;&lt;/div&gt;");
    }

    #[test]
    fn fragment_context_does_not_cross_shadow_root() {
        let mut doc = parse("<form><div id=host></div></form>");
        let host = doc.find_element("div").unwrap();
        let root = doc.attach_shadow(host);
        let inner = doc.create_element("span");
        doc.append_child(root, inner);
        assert!(!doc.fragment_context(inner).unwrap().in_form);
        assert!(doc.fragment_context(host).unwrap().in_form);
    }

    #[test]
    fn declarative_shadow_reference_target_and_serialization() {
        let mut doc = parse(
            "<div id=h><template shadowrootmode=open shadowrootdelegatesfocus shadowrootserializable \
             shadowrootclonable shadowrootreferencetarget=\"a&b<c>&quot;d\" shadowrootcustomelementregistry>\
             <span id=target></span></template></div>",
        );
        let host = doc.find_element("div").unwrap();
        let sr = doc.shadow_root(host).unwrap();
        assert_eq!(doc.shadow_root_reference_target(sr), Some("a&b<c>\"d"));
        let cloned = doc.clone_node(host, false);
        let cloned_sr = doc.shadow_root(cloned).unwrap();
        assert_eq!(doc.shadow_root_reference_target(cloned_sr), Some("a&b<c>\"d"));
        let serialized = doc.get_html(host, &SerializeOptions { serializable_shadow_roots: true, shadow_roots: &[] });
        assert_eq!(
            serialized,
            "<template shadowrootmode=\"open\" shadowrootdelegatesfocus=\"\" shadowrootserializable=\"\" \
             shadowrootclonable=\"\" shadowrootreferencetarget=\"a&amp;b&lt;c&gt;&quot;d\" \
             shadowrootcustomelementregistry=\"\"><span id=\"target\"></span></template>"
        );
        doc.set_shadow_root_reference_target(sr, None);
        assert_eq!(doc.shadow_root_reference_target(sr), None);
    }
}
