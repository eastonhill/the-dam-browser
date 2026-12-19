//! Box tree construction: turns styled DOM nodes into block boxes holding
//! either more blocks or a run of inline content (CSS 2.1 section 9.2).
//!
//! Floats and absolutely positioned boxes stay in the tree where they occur:
//! as children of a block container, or as items of an inline run when they
//! appear in the middle of text. Layout takes them out of flow.

use slop_html::{Document, Namespace, NodeData, NodeId};
use slop_style::{Align, Color, ComputedStyle, Display, Float, Length, LineHeight, ListStyle, PseudoStyle, Size, StyleMap, TextAlign};
use std::collections::HashMap;
use std::rc::Rc;

/// Deeper DOM nesting than this is ignored, to keep recursion bounded.
const MAX_DEPTH: usize = 200;

#[derive(Debug)]
pub enum Kind {
    Block,
    /// A flex container; its children are the flex items.
    Flex,
    /// A grid container; its children are the grid items.
    Grid,
    /// A table: its rows (in display order) are the content. `ncols` is the
    /// number of grid columns, `columns` the widths `<col>` elements give.
    Table {
        captions: Vec<BlockBox>,
        columns: Vec<Size>,
        ncols: usize,
        /// Each column's column group and column styles, for their
        /// backgrounds (CSS 2.1 17.5.1).
        column_styles: Vec<[Option<Rc<ComputedStyle>>; 2]>,
        /// DOM node of each column's `<colgroup>` and `<col>` element, if any.
        column_nodes: Vec<[Option<NodeId>; 2]>,
        /// DOM node of each row's row group (`<thead>`/`<tbody>`/`<tfoot>`), if any.
        group_nodes: Vec<Option<NodeId>>,
        /// Empty row groups (`<thead>`/`<tbody>`/`<tfoot>` with 0 rows): `(node, row_index)`.
        empty_groups: Vec<(NodeId, usize)>,
    },
    /// A table row, and the style of the row group it is in (for its background).
    Row { group: Option<Rc<ComputedStyle>> },
    /// A table cell: the slot it starts in (`col`, set once the table's grid
    /// is known) and how many columns and rows it covers.
    Cell { colspan: usize, rowspan: usize, col: usize },
    /// A paired CSS Ruby base + annotation column (CSS Ruby Layout 1 §2.3).
    RubyPair(Box<crate::ruby::RubyPair>),
}

#[derive(Debug)]
pub enum Content {
    Blocks(Vec<BlockBox>),
    Inline(Vec<Item>),
}

#[derive(Debug)]
pub struct ForeignObjectBox {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub block: BlockBox,
}

#[derive(Debug)]
pub struct BlockBox {
    pub node: Option<NodeId>,
    pub style: Rc<ComputedStyle>,
    pub kind: Kind,
    pub content: Content,
    pub marker: Option<(String, Rc<ComputedStyle>)>,
}

impl BlockBox {
    pub fn is_float(&self) -> bool {
        self.style.float != Float::None && !self.style.is_out_of_flow()
    }

    /// Takes part in normal flow (neither floated nor absolutely positioned).
    pub fn in_flow(&self) -> bool {
        self.style.float == Float::None && !self.style.is_out_of_flow()
    }
}

/// The row group a table row came from (for collapsed borders).
#[derive(Clone, Debug)]
pub(crate) struct Group {
    pub id: usize,
    pub node: Option<NodeId>,
    pub style: Rc<ComputedStyle>,
}

/// What a replaced element draws.
#[derive(Debug, Clone, PartialEq)]
pub enum ReplacedKind {
    /// A decoded image: painted from the image table by node.
    Image,
    /// A form control with optional text inside.
    Control {
        /// Text shown inside (the value, a placeholder or a button's label).
        label: Option<String>,
        /// The label is a placeholder: drawn faintly.
        hint: bool,
        /// A checkbox or radio button, and whether it is checked.
        check: Option<bool>,
        /// The control has the keyboard: draw a focus ring and caret.
        focused: bool,
        /// Multi-line text (a textarea).
        multiline: bool,
        /// The `::placeholder` colour and opacity, when the page styles it.
        placeholder: Option<(Color, f32)>,
        /// A drop-down `<select>`: an arrow at the right edge.
        arrow: bool,
    },
    /// Something we cannot show (video, iframe, undecodable image): a grey box.
    Placeholder,
    /// An inline `<svg>` element, drawn from the DOM.
    Svg,
    /// `<progress>`, `<meter>` or a range input: how full (0 to 1), and
    /// whether it is a slider (a thumb on a thin track).
    Gauge { fraction: f32, slider: bool },
    /// `<input type=color>`: a swatch of its colour (0xRRGGBB).
    Swatch(u32),
    /// A `<select>` drawn as a list box (`multiple`, or `size` above 1): its rows.
    ListBox(Vec<ListRow>),
    /// An iframe with nothing drawn in it: space, no paint.
    Frame,
    /// A picture drawn by URL: an image in generated content.
    Picture(Rc<str>),
}

/// One row of a list box.
#[derive(Debug, Clone, PartialEq)]
pub struct ListRow {
    pub text: String,
    pub selected: bool,
    /// An `<optgroup>` label (drawn bold, its options indented).
    pub group: bool,
    pub disabled: bool,
}

/// How a date or time input shows its value (en-US, like the rest of the
/// browser), or the empty field's format hint.
fn date_time_label(kind: &str, value: &str) -> (String, bool) {
    let date = |v: &str| -> Option<String> {
        let mut p = v.splitn(3, '-');
        let (y, m, d) = (p.next()?, p.next()?, p.next()?);
        (y.len() >= 4 && m.len() == 2 && d.len() == 2 && [y, m, d].iter().all(|x| x.bytes().all(|b| b.is_ascii_digit()))).then(|| format!("{m}/{d}/{y}"))
    };
    let time = |v: &str| -> Option<String> {
        let (h, rest) = v.split_once(':')?;
        let m = rest.get(..2)?;
        let h: u32 = h.parse().ok().filter(|h| *h < 24)?;
        m.bytes().all(|b| b.is_ascii_digit()).then(|| format!("{:02}:{m} {}", if h % 12 == 0 { 12 } else { h % 12 }, if h < 12 { "AM" } else { "PM" }))
    };
    let shown = match kind {
        "date" => date(value),
        "time" => time(value),
        "datetime-local" => value.split_once(['T', ' ']).and_then(|(d, t)| Some(format!("{}, {}", date(d)?, time(t)?))),
        "month" => value.split_once('-').and_then(|(y, m)| {
            const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
            Some(format!("{} {y}", MONTHS.get(m.parse::<usize>().ok()?.checked_sub(1)?)?))
        }),
        "week" => value.split_once("-W").map(|(y, w)| format!("Week {w}, {y}")),
        _ => None,
    };
    match shown {
        Some(s) => (s, false),
        None => (
            match kind {
                "date" => "mm/dd/yyyy",
                "time" => "--:-- --",
                "datetime-local" => "mm/dd/yyyy, --:-- --",
                "month" => "--------- ----",
                _ => "Week --, ----",
            }
            .to_string(),
            true,
        ),
    }
}

/// The `Open` id bit of an inline element's part after a block that split
/// it: drawn without its start edge.
pub(crate) const CONTINUED: u32 = 1 << 30;

/// A replaced element: laid out as one unbreakable box.
#[derive(Debug, Clone)]
pub struct Replaced {
    pub node: NodeId,
    pub style: Rc<ComputedStyle>,
    pub link: Option<NodeId>,
    pub kind: ReplacedKind,
    /// From `width`/`height` attributes.
    pub attr: (Option<f32>, Option<f32>),
    /// The natural size of the decoded image.
    pub intrinsic: Option<(f32, f32)>,
    /// Natural aspect ratio (`w / h`) when the image has no natural width or
    /// height (e.g. an SVG with `viewBox` and no explicit `width`/`height`
    /// attributes: CSS Images 3 §5.3, CSS 2.1 §10.3.2).
    pub ratio_only: Option<f32>,
    /// Used when nothing else gives a size.
    pub default: (f32, f32),
    /// False when a wrapper block carries the margins instead.
    pub margins: bool,
    /// A form control stretched across its flex line (`align-self:
    /// stretch`, `height: auto`): it fills its wrapper's definite height.
    pub stretch: bool,
    /// A flex item in a row with an automatic width: it is as wide as its
    /// wrapper, which the flex layout sizes.
    pub fill: bool,
    /// The same in a column, for the height.
    pub fill_v: bool,
    /// Form control whose `min-content` size compresses percentage widths to
    /// zero (CSS Sizing 3 §5.1 / Flexbox §4.5: text/range inputs, not buttons).
    pub compressible: bool,
}

#[derive(Debug)]
pub enum Item {
    Text { text: String, style: Rc<ComputedStyle>, link: Option<NodeId>, background: Option<Color> },
    Replaced(Replaced),
    /// An inline-block, inline-flex or inline-grid box.
    Box(Box<BlockBox>),
    Float(Box<BlockBox>),
    /// An absolutely positioned box whose static position is in this line.
    Abs(Box<BlockBox>),
    /// Horizontal space from an inline element's margin, border and padding.
    Gap(f32),
    /// An inline element starts or ends here; its box is drawn behind the
    /// line's content, per line. The bool is true for `<a href>` links.
    Open(u32, Rc<ComputedStyle>, bool),
    Close(u32),
    /// A bidi control character (U+2066 RLI, U+202C PDF, ...) standing for
    /// an inline element's `unicode-bidi` and `direction`.
    Bidi(char),
    /// A forced line break (`<br>`), carrying its `clear` property.
    Break(slop_style::Clear),
    /// First in a block's inline content: the block's `::first-line` style
    /// (CSS Pseudo 4 §2.3), applied to the first line as it is drawn.
    FirstLine(Rc<ComputedStyle>),
}

/// The bidi control characters an inline element with this style starts and
/// ends with (CSS Writing Modes 3, section 2.4.2).
fn bidi_controls(cs: &ComputedStyle) -> (&'static [char], &'static [char]) {
    use slop_style::UnicodeBidi as U;
    let rtl = cs.direction.is_rtl();
    match cs.unicode_bidi {
        U::Normal => (&[], &[]),
        U::Embed => (if rtl { &['\u{202B}'] } else { &['\u{202A}'] }, &['\u{202C}']),
        U::Isolate => (if rtl { &['\u{2067}'] } else { &['\u{2066}'] }, &['\u{2069}']),
        U::BidiOverride => (if rtl { &['\u{202E}'] } else { &['\u{202D}'] }, &['\u{202C}']),
        U::IsolateOverride => (if rtl { &['\u{2067}', '\u{202E}'] } else { &['\u{2066}', '\u{202D}'] }, &['\u{202C}', '\u{2069}']),
        U::Plaintext => (&['\u{2068}'], &['\u{2069}']),
    }
}

impl Item {
    fn is_collapsible_whitespace(&self) -> bool {
        match self {
            Item::Text { text, style, .. } => style.white_space.collapses_spaces() && text.chars().all(|c| c.is_ascii_whitespace()),
            Item::Gap(_) | Item::Open(..) | Item::Close(_) | Item::Bidi(_) | Item::FirstLine(_) => true,
            _ => false,
        }
    }
}

struct Collector {
    parent: Rc<ComputedStyle>,
    /// The style of anonymous blocks wrapping inline runs, made from
    /// `parent` the first time one is needed: most boxes never need one.
    anonymous_style: Option<Rc<ComputedStyle>>,
    blocks: Vec<BlockBox>,
    inline: Vec<Item>,
}

impl Collector {
    fn new(parent: &Rc<ComputedStyle>) -> Self {
        Collector { parent: parent.clone(), anonymous_style: None, blocks: Vec::new(), inline: Vec::new() }
    }

    fn inline_is_blank(&self) -> bool {
        self.inline.iter().all(Item::is_collapsible_whitespace)
    }

    fn flush_inline(&mut self, builder: &Builder<'_>) {
        if self.inline_is_blank() {
            // An inline element sibling (e.g. `<span> </span>`) beside block
            // children still generates an empty anonymous block box per
            // CSS 2.1 §9.2.1.1 (important for `text-box-trim` propagation).
            let has_inline_el = !matches!(
                self.parent.display,
                Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid
            ) && self.inline.iter().any(|i| matches!(i, Item::Open(id, ..) if *id & CONTINUED == 0))
                && self.inline.iter().any(|i| matches!(i, Item::Close(_)));
            self.inline.clear();
            if has_inline_el {
                let style = self.anonymous_style_cached(builder);
                self.blocks.push(BlockBox {
                    node: None,
                    style,
                    kind: Kind::Block,
                    content: Content::Inline(Vec::new()),
                    marker: None,
                });
            }
            return;
        }
        let items = std::mem::take(&mut self.inline);
        let style = self.anonymous_style_cached(builder);
        self.blocks.push(BlockBox {
            node: None,
            style,
            kind: Kind::Block,
            content: Content::Inline(items),
            marker: None,
        });
    }

    fn anonymous_style_cached(&mut self, builder: &Builder<'_>) -> Rc<ComputedStyle> {
        let parent = &self.parent;
        self.anonymous_style.get_or_insert_with(|| builder.anonymous_block(parent)).clone()
    }

    fn push_block(&mut self, b: BlockBox, builder: &Builder<'_>) {
        self.flush_inline(builder);
        self.blocks.push(b);
    }

    /// Add a box where its display, float and position say it belongs.
    fn place(&mut self, b: BlockBox, builder: &Builder<'_>) {
        let mid_line = !self.inline_is_blank();
        if b.style.is_out_of_flow() {
            let in_pos_inline = if mid_line {
                true
            } else {
                let mut depth = 0usize;
                let mut pos_stack: Vec<bool> = Vec::new();
                for item in &self.inline {
                    match item {
                        Item::Open(_, st, _) => {
                            let is_pos = st.is_positioned() || st.will_change_abspos_cb;
                            if is_pos { depth += 1; }
                            pos_stack.push(is_pos);
                        }
                        Item::Close(_) => {
                            if pos_stack.pop() == Some(true) { depth = depth.saturating_sub(1); }
                        }
                        _ => {}
                    }
                }
                depth > 0
            };
            if in_pos_inline { self.inline.push(Item::Abs(Box::new(b))) } else { self.push_block(b, builder) }
        } else if b.style.float != Float::None {
            if mid_line { self.inline.push(Item::Float(Box::new(b))) } else { self.push_block(b, builder) }
        } else if b.style.display.is_inline_level() {
            self.inline.push(Item::Box(Box::new(b)));
        } else {
            // A block inside decorated inline elements splits them (CSS 2.1
            // 9.2.1.1): they close before it and open again after it.
            let mut open: Vec<(u32, Rc<ComputedStyle>, bool)> = Vec::new();
            for item in &self.inline {
                match item {
                    Item::Open(id, style, is_link) => open.push((*id, style.clone(), *is_link)),
                    Item::Close(id) => {
                        if let Some(at) = open.iter().rposition(|o| o.0 == *id) {
                            open.remove(at);
                        }
                    }
                    _ => {}
                }
            }
            // The part before the block is left open (no end edge); the
            // part after it continues the element (no start edge).
            self.push_block(b, builder);
            for (id, style, is_link) in open {
                self.inline.push(Item::Open(id | CONTINUED, style, is_link));
            }
        }
    }

    fn finish(mut self, builder: &Builder<'_>) -> Content {
        if self.blocks.is_empty() {
            if self.inline_is_blank() {
                return Content::Blocks(Vec::new());
            }
            return Content::Inline(self.inline);
        }
        self.flush_inline(builder);
        Content::Blocks(self.blocks)
    }
}

pub struct Builder<'a> {
    pub doc: &'a Document,
    pub styles: &'a StyleMap,
    /// Natural sizes of the images that have been decoded, by `<img>` node.
    pub images: &'a HashMap<NodeId, (f32, f32)>,
    /// Natural sizes of pictures drawn by URL (backgrounds, and images in
    /// generated content).
    pub pictures: &'a HashMap<String, crate::IntrinsicSize>,
    /// The text field that has the keyboard.
    pub focus: Option<NodeId>,
    /// Cached `parent.anonymous_block()` keyed by `Rc::as_ptr(parent)` (kept alive by `styles`).
    anon_cache: std::cell::RefCell<slop_style::values::FastMap<usize, Rc<ComputedStyle>>>,
    /// Cached blockified `ComputedStyle` for flex/grid items keyed by `Rc::as_ptr(cs)`.
    blockified_cache: std::cell::RefCell<slop_style::values::FastMap<usize, Rc<ComputedStyle>>>,
    /// What is drawn over a `<video>`'s picture: the box of the first
    /// element of its (user agent) shadow tree, the text track cues
    /// (HTML 4.8.11.12; WebVTT 7), by video node.
    overlays: std::cell::RefCell<HashMap<NodeId, BlockBox>>,
    /// HTML `<foreignObject>` subtrees inside `<svg>` elements, keyed by the
    /// enclosing root `<svg>` node (SVG 2 §14.4).
    foreign_objects: std::cell::RefCell<HashMap<NodeId, Vec<ForeignObjectBox>>>,
}

impl<'a> Builder<'a> {
    pub fn new(
        doc: &'a Document,
        styles: &'a StyleMap,
        images: &'a HashMap<NodeId, (f32, f32)>,
        pictures: &'a HashMap<String, crate::IntrinsicSize>,
        focus: Option<NodeId>,
    ) -> Self {
        Builder {
            doc,
            styles,
            images,
            pictures,
            focus,
            anon_cache: std::cell::RefCell::new(slop_style::values::FastMap::default()),
            blockified_cache: std::cell::RefCell::new(slop_style::values::FastMap::default()),
            overlays: std::cell::RefCell::new(HashMap::new()),
            foreign_objects: std::cell::RefCell::new(HashMap::new()),
        }
    }

    /// The overlays built for videos (see `overlays`), taken out.
    pub fn take_overlays(&self) -> HashMap<NodeId, BlockBox> {
        std::mem::take(&mut *self.overlays.borrow_mut())
    }

    /// The `<foreignObject>` boxes built for inline `<svg>` elements, taken out.
    pub fn take_foreign_objects(&self) -> HashMap<NodeId, Vec<ForeignObjectBox>> {
        std::mem::take(&mut *self.foreign_objects.borrow_mut())
    }

    /// Collect visible `<foreignObject>` descendants of an `<svg>` root and
    /// build their HTML block boxes so they participate in layout, geometry,
    /// hit-testing and painting (SVG 2 §14.4).
    fn collect_svg_foreign_objects(&self, svg_node: NodeId, link: Option<NodeId>) {
        fn parse_svg_len(val: &str) -> Option<f32> {
            let s = val.trim();
            let s = s.strip_suffix("px").unwrap_or(s);
            s.parse::<f32>().ok().filter(|v| v.is_finite())
        }
        let mut out = Vec::new();
        let mut stack: Vec<NodeId> = self.doc.children(svg_node).iter().rev().copied().collect();
        while let Some(n) = stack.pop() {
            let Some(e) = self.doc.element(n) else { continue };
            if e.namespace != Namespace::Svg {
                continue;
            }
            if matches!(
                e.name.as_str(),
                "defs" | "symbol" | "clipPath" | "mask" | "pattern" | "marker" | "style" | "title" | "desc" | "metadata" | "script" | "filter" | "switch"
            ) {
                continue;
            }
            let Some(style) = self.style(n).cloned() else { continue };
            if style.display == Display::None {
                continue;
            }
            if e.name == "foreignObject" {
                let x = e.attr("x").and_then(parse_svg_len).unwrap_or(0.0);
                let y = e.attr("y").and_then(parse_svg_len).unwrap_or(0.0);
                let w = match &style.width {
                    Size::Len(l) if l.resolve(0.0) > 0.0 => l.resolve(0.0),
                    _ => e.attr("width").and_then(parse_svg_len).unwrap_or(0.0),
                };
                let h = match &style.height {
                    Size::Len(l) if l.resolve(0.0) > 0.0 => l.resolve(0.0),
                    _ => e.attr("height").and_then(parse_svg_len).unwrap_or(0.0),
                };
                if w > 0.0 && h > 0.0 {
                    let block = self.build_block(n, self.blockified(&style), 1, link);
                    out.push(ForeignObjectBox { x, y, width: w, height: h, block });
                }
                continue;
            }
            for &c in self.doc.children(n).iter().rev() {
                stack.push(c);
            }
        }
        if !out.is_empty() {
            self.foreign_objects.borrow_mut().insert(svg_node, out);
        }
    }

    /// A video's text track overlay: the first rendered element of its
    /// shadow tree (`texttrack.js` puts the cue boxes there, after the
    /// `<style>`s of the WebVTT files), laid out over the picture.
    fn video_overlay(&self, node: NodeId) {
        let Some(root) = self.doc.shadow_root(node) else { return };
        let shown = |c: NodeId| self.doc.element(c).is_some() && self.style(c).is_some_and(|s| s.display != Display::None);
        let Some(&first) = self.doc.children(root).iter().find(|&&c| shown(c)) else { return };
        let Some(style) = self.style(first).cloned() else { return };
        let b = self.build_block(first, self.blockified(&style), 1, None);
        self.overlays.borrow_mut().insert(node, b);
    }

    #[inline]
    fn anonymous_block(&self, parent: &Rc<ComputedStyle>) -> Rc<ComputedStyle> {
        let key = Rc::as_ptr(parent) as usize;
        let mut cache = self.anon_cache.borrow_mut();
        if let Some(s) = cache.get(&key) {
            return s.clone();
        }
        let s = Rc::new(parent.anonymous_block());
        cache.insert(key, s.clone());
        s
    }

    #[inline]
    fn blockified(&self, cs: &Rc<ComputedStyle>) -> Rc<ComputedStyle> {
        let display = match cs.display {
            Display::Inline | Display::InlineBlock => Display::Block,
            Display::InlineFlex => Display::Flex,
            Display::InlineGrid => Display::Grid,
            Display::InlineTable => Display::Table,
            Display::InlineListItem => Display::ListItem,
            Display::InlineFlowRootListItem => Display::FlowRootListItem,
            Display::Ruby => Display::BlockRuby,
            other => other,
        };
        let reset_va = cs.vertical_align != slop_style::VerticalAlign::Baseline || cs.baseline_raise != 0.0;
        if display == cs.display && !reset_va {
            return cs.clone();
        }
        let key = Rc::as_ptr(cs) as usize;
        let mut cache = self.blockified_cache.borrow_mut();
        if let Some(s) = cache.get(&key) {
            return s.clone();
        }
        let mut b = (**cs).clone();
        b.display = display;
        if reset_va {
            b.vertical_align = slop_style::VerticalAlign::Baseline;
            b.baseline_raise = 0.0;
        }
        let s = Rc::new(b);
        cache.insert(key, s.clone());
        s
    }
    /// A node's children as rendered (the "flat tree"): a shadow host shows
    /// its shadow tree, and a `<slot>` in one shows the host's children
    /// assigned to it, or its own as a fallback.
    fn kids(&self, node: NodeId) -> std::borrow::Cow<'_, [NodeId]> {
        use std::borrow::Cow;
        if let Some(root) = self.doc.shadow_root(node) {
            return Cow::Borrowed(self.doc.children(root));
        }
        if let Some(e) = self.doc.element(node).filter(|e| e.is_html("slot")) {
            let mut at = self.doc.parent(node);
            while let Some(n) = at {
                if self.doc.is_shadow_root(n) {
                    let host = self.doc.parent(n).unwrap_or(Document::ROOT);
                    let name = e.attr("name").unwrap_or("");
                    let assigned: Vec<NodeId> = self
                        .doc
                        .children(host)
                        .iter()
                        .copied()
                        .filter(|&c| match self.doc.element(c) {
                            Some(child) => child.attr("slot").unwrap_or("") == name,
                            None => name.is_empty() && matches!(self.doc.nodes[c].data, NodeData::Text(_)),
                        })
                        .collect();
                    if !assigned.is_empty() {
                        return Cow::Owned(assigned);
                    }
                    break;
                }
                at = self.doc.parent(n);
            }
        }
        Cow::Borrowed(self.doc.children(node))
    }

    fn style(&self, n: NodeId) -> Option<&Rc<ComputedStyle>> {
        self.styles.get(n)?.as_ref()
    }

    /// A row group, row or cell (or caption): a part of a table.
    fn is_table_part(&self, n: NodeId) -> bool {
        self.doc.element(n).is_some_and(|e| e.namespace == Namespace::Html || e.namespace == Namespace::Other)
            && self.style(n).is_some_and(|s| matches!(s.display, Display::TableRowGroup | Display::TableRow | Display::TableCell | Display::TableCaption))
    }

    fn is_ruby_part(&self, n: NodeId) -> bool {
        self.doc.element(n).is_some_and(|e| matches!(e.namespace, Namespace::Html | Namespace::MathMl))
            && self.style(n).is_some_and(|s| crate::ruby::is_ruby_internal(s.display) && !s.is_out_of_flow() && s.float == Float::None)
    }

    fn build_ruby_leaf(&self, node: NodeId, cs: &Rc<ComputedStyle>, depth: usize, link: Option<NodeId>) -> BlockBox {
        let mut bs = (**cs).clone();
        bs.display = Display::Block;
        self.build_block(node, Rc::new(bs), depth, link)
    }

    fn build_ruby_pairs_of(&self, nodes: &[NodeId], ruby_style: &Rc<ComputedStyle>, depth: usize, link: Option<NodeId>) -> Vec<BlockBox> {
        let mut raw = Vec::new();
        self.collect_ruby_raw(nodes, ruby_style, depth, link, &mut raw);
        crate::ruby::build_ruby_pairs(raw, ruby_style)
    }

    fn collect_ruby_raw(
        &self,
        nodes: &[NodeId],
        ruby_style: &Rc<ComputedStyle>,
        depth: usize,
        link: Option<NodeId>,
        out: &mut Vec<crate::ruby::RawRubyChild>,
    ) {
        if depth > MAX_DEPTH {
            return;
        }
        let collapses = ruby_style.white_space.collapses_spaces();
        let mut pending: Vec<NodeId> = Vec::new();
        let flush_base = |pending: &mut Vec<NodeId>, out: &mut Vec<crate::ruby::RawRubyChild>| {
            if pending.is_empty() {
                return;
            }
            // Trim leading/trailing inter-ruby blank text nodes (CSS Ruby §2.2).
            let mut slice = pending.as_slice();
            if collapses {
                while slice.first().is_some_and(|&n| self.is_blank_text(n)) {
                    slice = &slice[1..];
                }
                while slice.last().is_some_and(|&n| self.is_blank_text(n)) {
                    slice = &slice[..slice.len() - 1];
                }
            }
            if !slice.is_empty() {
                let b = self.anonymous(slice, ruby_style, depth + 1, link, Kind::Block);
                out.push(crate::ruby::RawRubyChild::Base(b));
            }
            pending.clear();
        };

        for &child in nodes {
            match &self.doc.node(child).data {
                NodeData::Text(_) => {
                    if collapses && self.is_blank_text(child) && pending.is_empty() {
                        continue;
                    }
                    pending.push(child);
                }
                NodeData::Element(_) => {
                    let Some(cs) = self.style(child).cloned() else { continue };
                    if cs.display == Display::None || cs.visually_hidden() {
                        continue;
                    }
                    match cs.display {
                        Display::Contents => {
                            flush_base(&mut pending, out);
                            self.collect_ruby_raw(&self.kids(child), &cs, depth + 1, link, out);
                        }
                        Display::RubyBase => {
                            flush_base(&mut pending, out);
                            out.push(crate::ruby::RawRubyChild::Base(self.build_ruby_leaf(child, &cs, depth + 1, link)));
                        }
                        Display::RubyText => {
                            flush_base(&mut pending, out);
                            out.push(crate::ruby::RawRubyChild::Text(self.build_ruby_leaf(child, &cs, depth + 1, link)));
                        }
                        Display::RubyBaseContainer => {
                            flush_base(&mut pending, out);
                            let bases = self.collect_ruby_container_items(&self.kids(child), &cs, Display::RubyBase, depth + 1, link);
                            out.push(crate::ruby::RawRubyChild::BaseContainer(bases));
                        }
                        Display::RubyTextContainer => {
                            flush_base(&mut pending, out);
                            let kids = self.kids(child);
                            let has_rt = kids.iter().any(|&k| self.style(k).is_some_and(|s| s.display == Display::RubyText));
                            if has_rt {
                                let annotations = self.collect_ruby_container_items(&kids, &cs, Display::RubyText, depth + 1, link);
                                out.push(crate::ruby::RawRubyChild::TextContainer { style: cs, annotations, spanning: false });
                            } else {
                                let ann = self.build_ruby_leaf(child, &cs, depth + 1, link);
                                out.push(crate::ruby::RawRubyChild::TextContainer { style: cs, annotations: vec![ann], spanning: true });
                            }
                        }
                        _ => pending.push(child),
                    }
                }
                _ => {}
            }
        }
        flush_base(&mut pending, out);
    }

    fn collect_ruby_container_items(
        &self,
        nodes: &[NodeId],
        container_style: &Rc<ComputedStyle>,
        target_display: Display,
        depth: usize,
        link: Option<NodeId>,
    ) -> Vec<BlockBox> {
        let mut items = Vec::new();
        if depth > MAX_DEPTH {
            return items;
        }
        let collapses = container_style.white_space.collapses_spaces();
        let mut pending: Vec<NodeId> = Vec::new();
        let flush = |pending: &mut Vec<NodeId>, items: &mut Vec<BlockBox>| {
            if pending.is_empty() {
                return;
            }
            let mut slice = pending.as_slice();
            if collapses {
                while slice.first().is_some_and(|&n| self.is_blank_text(n)) {
                    slice = &slice[1..];
                }
                while slice.last().is_some_and(|&n| self.is_blank_text(n)) {
                    slice = &slice[..slice.len() - 1];
                }
            }
            if !slice.is_empty() {
                items.push(self.anonymous(slice, container_style, depth + 1, link, Kind::Block));
            }
            pending.clear();
        };

        for &child in nodes {
            match &self.doc.node(child).data {
                NodeData::Text(_) => {
                    if collapses && self.is_blank_text(child) && pending.is_empty() {
                        continue;
                    }
                    pending.push(child);
                }
                NodeData::Element(_) => {
                    let Some(cs) = self.style(child).cloned() else { continue };
                    if cs.display == Display::None || cs.visually_hidden() {
                        continue;
                    }
                    if cs.display == target_display {
                        flush(&mut pending, &mut items);
                        items.push(self.build_ruby_leaf(child, &cs, depth + 1, link));
                    } else if cs.display == Display::Contents {
                        flush(&mut pending, &mut items);
                        items.extend(self.collect_ruby_container_items(&self.kids(child), &cs, target_display, depth + 1, link));
                    } else {
                        pending.push(child);
                    }
                }
                _ => {}
            }
        }
        flush(&mut pending, &mut items);
        items
    }

    fn is_blank_text(&self, n: NodeId) -> bool {
        matches!(&self.doc.node(n).data, NodeData::Text(t) if t.trim().is_empty())
    }

    fn is_link(&self, n: NodeId) -> bool {
        self.doc.element(n).is_some_and(|e| e.is_html("a") && e.attr("href").is_some())
    }

    /// `viewport`: the size an SVG document's root takes when it gives none
    /// (`width` and `height` are 100 % of the viewport there).
    pub fn build_root(&self, viewport: (f32, f32)) -> Option<BlockBox> {
        let root = self.doc.children(Document::ROOT).iter().copied().find(|&n| self.doc.element(n).is_some())?;
        let style = self.style(root)?.clone();
        if style.display == Display::None {
            return None;
        }
        // An SVG document: its root <svg> drawn as the picture it is, in a
        // block of its own (the element itself is not a box the block
        // layout knows).
        if self.doc.element(root).is_some_and(|e| e.namespace == Namespace::Svg && e.name == "svg") {
            let mut item = self.replaced(root, &style, None);
            if let Some(Item::Replaced(r)) = &mut item {
                r.default = viewport;
            } else {
                self.collect_svg_foreign_objects(root, None);
                let attr = self.attr_size(root);
                item = Some(Item::Replaced(Replaced { node: root, style: style.clone(), link: None, kind: ReplacedKind::Svg, attr, intrinsic: None, ratio_only: None, default: viewport, margins: true, stretch: false, fill: false, fill_v: false, compressible: false }));
            }
            let content = item.map_or_else(Vec::new, |item| vec![item]);
            let mut block = (*style).clone();
            block.display = Display::Block;
            return Some(BlockBox { node: None, style: Rc::new(block), kind: Kind::Block, content: Content::Inline(content), marker: None });
        }
        Some(self.build_block(root, style, 0, None))
    }

    /// The box for an element that is not `display: inline`.
    fn build_block(&self, node: NodeId, style: Rc<ComputedStyle>, depth: usize, link: Option<NodeId>) -> BlockBox {
        let link = if self.is_link(node) { Some(node) } else { link };
        if style.display == Display::Table {
            return self.build_table(node, style, depth, link);
        }
        if style.display.is_flex() || style.display.is_grid() {
            let items = self.flex_items(node, &style, depth, link, true);
            let kind = if style.display.is_flex() { Kind::Flex } else { Kind::Grid };
            return BlockBox { node: Some(node), style, kind, content: Content::Blocks(items), marker: None };
        }
        let mut c = Collector::new(&style);
        let marker_text = if style.display.is_list_item() { self.marker(node, &style) } else { None };
        let mut marker = marker_text.map(|m| {
            let ms = if let Some(pm) = self.styles.marker.get(&node) {
                pm.style.clone()
            } else if let Some(ms_style) = self.styles.marker_style.get(&node) {
                ms_style.clone()
            } else {
                style.clone()
            };
            (m, ms)
        });
        // `list-style-position: inside`: the marker starts the first line
        // inside a bidi isolate (`::marker { unicode-bidi: isolate; }`) with
        // preserved trailing spaces (CSS Lists 3 / CSS Counter Styles 3).
        if style.list_inside {
            if let Some((m, ms_rc)) = marker.take() {
                let ms = if self.styles.marker.contains_key(&node) {
                    ms_rc
                } else {
                    let mut ms = (*ms_rc).clone();
                    if ms.white_space == slop_style::WhiteSpace::Normal {
                        ms.white_space = slop_style::WhiteSpace::Pre;
                    }
                    Rc::new(ms)
                };
                let isolate = if style.direction.is_rtl() { '\u{2067}' } else { '\u{2066}' };
                c.inline.push(Item::Bidi(isolate));
                c.inline.push(Item::Text { text: m, style: ms, link, background: None });
                c.inline.push(Item::Bidi('\u{2069}'));
            }
        }
        if style.display == Display::BlockRuby {
            let pairs = self.build_ruby_pairs_of(&self.kids(node), &style, depth + 1, link);
            let items: Vec<Item> = pairs.into_iter().map(|p| Item::Box(Box::new(p))).collect();
            return BlockBox { node: Some(node), style, kind: Kind::Block, content: Content::Inline(items), marker };
        }
        self.collect_element(node, &style, &mut c, link, None, depth);
        let kind = if style.display == Display::TableCell {
            let (colspan, rowspan) = match self.doc.element(node) {
                Some(e) if !e.attrs.is_empty() => {
                    let cs = e.attr("colspan").and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(1).clamp(1, 1000);
                    let rs = e.attr("rowspan").and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(1).min(65534);
                    (cs, rs)
                }
                _ => (1, 1),
            };
            // rowspan=0 means "to the end of the table" (kept as 0 until the grid is built).
            Kind::Cell { colspan, rowspan, col: 0 }
        } else {
            Kind::Block
        };
        let mut block = BlockBox { node: Some(node), style, kind, content: c.finish(self), marker };
        if !self.styles.first_letter.is_empty()
            && let Some(letter) = self.styles.first_letter.get(&node)
        {
            first_letter(&mut block.content, letter, &|n| self.styles.first_letter.contains_key(&n));
        }
        if !self.styles.first_line.is_empty()
            && let Some(line) = self.styles.first_line.get(&node)
        {
            first_line(&mut block.content, line, &|n| self.styles.first_line.contains_key(&n));
        }
        block
    }

    /// An anonymous block wrapping some sibling nodes.
    fn anonymous(&self, nodes: &[NodeId], parent: &Rc<ComputedStyle>, depth: usize, link: Option<NodeId>, kind: Kind) -> BlockBox {
        let mut c = Collector::new(parent);
        self.collect(nodes, parent, &mut c, link, None, depth);
        let style = c.anonymous_style_cached(self);
        BlockBox { node: None, style, kind, content: c.finish(self), marker: None }
    }

    fn anonymous_styled(
        &self,
        items: &[(NodeId, Rc<ComputedStyle>)],
        default_parent: &Rc<ComputedStyle>,
        depth: usize,
        link: Option<NodeId>,
        kind: Kind,
    ) -> BlockBox {
        let mut c = Collector::new(default_parent);
        for (node, pstyle) in items {
            self.collect(&[*node], pstyle, &mut c, link, None, depth);
        }
        let style = c.anonymous_style_cached(self);
        BlockBox { node: None, style, kind, content: c.finish(self), marker: None }
    }

    fn flatten_table_children(
        &self,
        children: &[NodeId],
        parent_style: &Rc<ComputedStyle>,
        depth: usize,
        out: &mut Vec<(NodeId, Rc<ComputedStyle>)>,
    ) {
        if depth > MAX_DEPTH {
            return;
        }
        for &child in children {
            if matches!(self.doc.node(child).data, NodeData::Element(_)) {
                if let Some(cs) = self.style(child).cloned() {
                    if cs.display == Display::Contents {
                        self.flatten_table_children(&self.kids(child), &cs, depth + 1, out);
                        continue;
                    }
                }
            }
            out.push((child, parent_style.clone()));
        }
    }

    /// An image in a pseudo-element's `content`, once its picture is in:
    /// a replaced element in the line, of the picture's natural size.
    fn content_picture(&self, ps: &PseudoStyle, link: Option<NodeId>) -> Option<Item> {
        let url = ps.image.as_deref()?;
        let size = *self.pictures.get(url)?;
        let default = match (size.width, size.height, size.ratio) {
            (Some(w), Some(h), _) => (w, h),
            (Some(w), None, Some(r)) => (w, w / r),
            (None, Some(h), Some(r)) => (h * r, h),
            (Some(w), None, None) => (w, 150.0),
            (None, Some(h), None) => (300.0, h),
            (None, None, Some(r)) => if 300.0 / 150.0 > r { (150.0 * r, 150.0) } else { (300.0, 300.0 / r) },
            (None, None, None) => (300.0, 150.0),
        };
        // The picture is the replaced content: the pseudo-element's own
        // box properties stay with the pseudo-element.
        let mut style = (*ps.style).clone();
        style.margin = [Size::Len(Length::ZERO), Size::Len(Length::ZERO), Size::Len(Length::ZERO), Size::Len(Length::ZERO)];
        style.padding = [Length::ZERO, Length::ZERO, Length::ZERO, Length::ZERO];
        style.border_width = [0.0; 4];
        style.background_color = Color::TRANSPARENT;
        style.width = Size::Auto;
        style.height = Size::Auto;
        style.display = Display::Inline;
        Some(Item::Replaced(Replaced {
            node: Document::ROOT,
            style: Rc::new(style),
            link,
            kind: ReplacedKind::Picture(Rc::from(url)),
            attr: (None, None),
            intrinsic: size.width.zip(size.height),
            ratio_only: (size.width.is_none() && size.height.is_none()).then_some(size.ratio).flatten(),
            default,
            margins: true,
            stretch: false,
            fill: false,
            fill_v: false,
            compressible: false,
        }))
    }

    /// The box generated by a `::before`/`::after` that is not `display: inline`.
    fn pseudo_box(&self, ps: &PseudoStyle, link: Option<NodeId>) -> BlockBox {
        let mut items = Vec::new();
        if let Some(item) = self.content_picture(ps, link) {
            items.push(item);
        }
        if !ps.content.is_empty() {
            items.push(Item::Text { text: ps.content.clone(), style: ps.style.clone(), link, background: None });
        }
        let content = if items.is_empty() { Content::Blocks(Vec::new()) } else { Content::Inline(items) };
        let kind = if ps.style.display.is_flex() {
            Kind::Flex
        } else if ps.style.display.is_grid() {
            Kind::Grid
        } else {
            Kind::Block
        };
        // Flex and grid containers hold blocks, never bare inline content.
        let content = match (&kind, content) {
            (Kind::Flex | Kind::Grid, Content::Inline(items)) => Content::Blocks(vec![BlockBox {
                node: None,
                style: Rc::new(ps.style.anonymous_block()),
                kind: Kind::Block,
                content: Content::Inline(items),
                marker: None,
            }]),
            (_, c) => c,
        };
        BlockBox { node: None, style: ps.style.clone(), kind, content, marker: None }
    }

    fn pseudo(&self, ps: Option<&PseudoStyle>, c: &mut Collector, link: Option<NodeId>, background: Option<Color>) {
        let Some(ps) = ps else { return };
        if ps.style.display == Display::None {
            return;
        }
        if ps.style.display == Display::Contents {
            if let Some(item) = self.content_picture(ps, link) {
                c.inline.push(item);
            }
            if !ps.content.is_empty() {
                c.inline.push(Item::Text { text: ps.content.clone(), style: ps.style.clone(), link, background });
            }
            return;
        }
        if ps.style.display == Display::Inline {
            let s = &ps.style;
            let side = |i: usize| (s.margin[i].resolve(0.0).unwrap_or(0.0) + s.border_width[i] + s.padding[i].resolve(0.0)).max(0.0);
            let bg = if s.background_color.is_visible() && s.mask.is_empty() { Some(s.background_color) } else { background };
            if side(3) > 0.0 {
                c.inline.push(Item::Gap(side(3)));
            }
            if let Some(item) = self.content_picture(ps, link) {
                c.inline.push(item);
            }
            if !ps.content.is_empty() {
                c.inline.push(Item::Text { text: ps.content.clone(), style: s.clone(), link, background: bg });
            }
            if side(1) > 0.0 {
                c.inline.push(Item::Gap(side(1)));
            }
        } else if !ps.style.visually_hidden() {
            c.place(self.pseudo_box(ps, link), self);
        }
    }

    /// Build the `::scroll-marker-group` box (and its descendant `::scroll-marker`
    /// pseudo-elements) for a scroll container `sc` (CSS Overflow 5 §2).
    fn build_scroll_marker_group(&self, sc: NodeId, link: Option<NodeId>) -> Option<BlockBox> {
        let smg_style = self.styles.scroll_marker_group.get(&sc)?.clone();
        if smg_style.display == Display::None || smg_style.visually_hidden() {
            return None;
        }
        // Collect descendant `::scroll-marker` pseudos in tree order, stopping at
        // nested scroll containers that own their own `scroll-marker-group`.
        let mut markers: Vec<&PseudoStyle> = Vec::new();
        let mut stack: Vec<NodeId> = self.kids(sc).iter().copied().rev().collect();
        while let Some(desc) = stack.pop() {
            let Some(ds) = self.style(desc) else { continue };
            if ds.display == Display::None {
                continue;
            }
            if let Some(ps) = self.styles.scroll_marker.get(&desc) {
                markers.push(ps);
            }
            if !(ds.scroll_marker_group.is_some() && ds.overflow_scroll_container) {
                for &c in self.kids(desc).iter().rev() {
                    stack.push(c);
                }
            }
        }
        if smg_style.display.is_flex() || smg_style.display.is_grid() {
            let mut items: Vec<BlockBox> = Vec::with_capacity(markers.len());
            for ps in markers {
                if !ps.style.visually_hidden() {
                    let blockified = PseudoStyle {
                        style: self.blockified(&ps.style),
                        content: ps.content.clone(),
                        image: ps.image.clone(),
                    };
                    items.push(self.pseudo_box(&blockified, link));
                }
            }
            let kind = if smg_style.display.is_flex() { Kind::Flex } else { Kind::Grid };
            Some(BlockBox {
                node: None,
                style: smg_style,
                kind,
                content: Content::Blocks(items),
                marker: None,
            })
        } else {
            let smg_bg = if smg_style.background_color.is_visible() && smg_style.mask.is_empty() {
                Some(smg_style.background_color)
            } else {
                None
            };
            let mut gc = Collector::new(&smg_style);
            for ps in markers {
                self.pseudo(Some(ps), &mut gc, link, smg_bg);
            }
            Some(BlockBox {
                node: None,
                style: smg_style,
                kind: Kind::Block,
                content: gc.finish(self),
                marker: None,
            })
        }
    }

    /// The contents of an element: `::before`, its children, `::after`.
    fn collect_element(&self, node: NodeId, style: &Rc<ComputedStyle>, c: &mut Collector, link: Option<NodeId>, background: Option<Color>, depth: usize) {
        if !self.styles.before.is_empty() {
            self.pseudo(self.styles.before.get(&node), c, link, background);
        }
        let kids = self.kids(node);
        // HTML §15.5.8: `<details>` lays out its first `<summary>` child first
        // (or a default disclosure label), followed by its `::details-content`
        // slot wrapping all remaining children (hidden via `content-visibility:
        // hidden` when closed unless overridden by author CSS).
        if self.doc.element(node).is_some_and(|e| e.is_html("details")) {
            let is_open = self.doc.element(node).is_some_and(|e| e.attr("open").is_some());
            let first_summary = kids.iter().copied().find(|&k| self.doc.element(k).is_some_and(|e| e.is_html("summary")));
            if let Some(summary) = first_summary {
                self.collect(&[summary], style, c, link, background, depth);
            } else {
                let mut sum_style = style.anonymous_block();
                sum_style.display = Display::ListItem;
                sum_style.list_style = if is_open { ListStyle::disclosure_open() } else { ListStyle::disclosure_closed() };
                sum_style.list_inside = true;
                let sum_rc = Rc::new(sum_style);
                let marker = Some((if is_open { "\u{25BE} ".into() } else { "\u{25B8} ".into() }, sum_rc.clone()));
                c.place(BlockBox {
                    node: None,
                    style: sum_rc.clone(),
                    kind: Kind::Block,
                    content: Content::Inline(vec![Item::Text { text: "Details".into(), style: sum_rc, link, background }]),
                    marker,
                }, self);
            }
            let rest: Vec<NodeId> = kids.iter().copied().filter(|&k| Some(k) != first_summary).collect();
            let dc_style = self.styles.details_content.get(&node).cloned();
            let hidden_by_dc = dc_style.as_ref().map_or(!is_open, |ds| ds.content_hidden || ds.display == Display::None);
            if !hidden_by_dc {
                let ds = dc_style.unwrap_or_else(|| Rc::new(style.anonymous_block()));
                if ds.display == Display::Contents {
                    self.pseudo(self.styles.details_content_before.get(&node), c, link, background);
                    self.collect(&rest, &ds, c, link, background, depth);
                    self.pseudo(self.styles.details_content_after.get(&node), c, link, background);
                } else {
                    let dc_bg = if ds.background_color.is_visible() && ds.mask.is_empty() { Some(ds.background_color) } else { background };
                    let mut dc_c = Collector::new(&ds);
                    self.pseudo(self.styles.details_content_before.get(&node), &mut dc_c, link, dc_bg);
                    self.collect(&rest, &ds, &mut dc_c, link, dc_bg, depth + 1);
                    self.pseudo(self.styles.details_content_after.get(&node), &mut dc_c, link, dc_bg);
                    let dc_kind = match ds.display {
                        Display::Flex | Display::InlineFlex => Kind::Flex,
                        Display::Grid | Display::InlineGrid => Kind::Grid,
                        _ => Kind::Block,
                    };
                    let mut dc_block = BlockBox {
                        node: None,
                        style: ds,
                        kind: dc_kind,
                        content: dc_c.finish(self),
                        marker: None,
                    };
                    if let Some(letter) = self.styles.details_content_first_letter.get(&node) {
                        first_letter(&mut dc_block.content, letter, &|n| self.styles.first_letter.contains_key(&n));
                    }
                    if let Some(line) = self.styles.details_content_first_line.get(&node) {
                        first_line(&mut dc_block.content, line, &|n| self.styles.first_line.contains_key(&n));
                    }
                    c.place(dc_block, self);
                }
            }
        } else {
            self.collect(&kids, style, c, link, background, depth);
        }
        if !self.styles.after.is_empty() {
            self.pseudo(self.styles.after.get(&node), c, link, background);
        }
    }

    /// Walk `nodes`, adding inline items and block boxes.
    fn collect(&self, nodes: &[NodeId], style: &Rc<ComputedStyle>, c: &mut Collector, link: Option<NodeId>, background: Option<Color>, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        let mut skip_to = 0;
        for (index, &child) in nodes.iter().enumerate() {
            if index < skip_to {
                continue;
            }
            // Table parts outside a table: the run of them (with the white
            // space between) goes in an anonymous table (CSS 2.1 17.2.1).
            if self.is_table_part(child) {
                let mut end = index + 1;
                while end < nodes.len() && (self.is_table_part(nodes[end]) || self.is_blank_text(nodes[end])) {
                    end += 1;
                }
                while end > index + 1 && self.is_blank_text(nodes[end - 1]) {
                    end -= 1;
                }
                skip_to = end;
                let mut ts = style.anonymous_block();
                ts.display = Display::Table;
                let table = self.build_table_of(None, &nodes[index..end], Rc::new(ts), depth + 1, link);
                // In an inline element the anonymous table is an inline-table.
                if style.display == Display::Inline {
                    c.inline.push(Item::Box(Box::new(table)));
                } else {
                    c.place(table, self);
                }
                continue;
            }
            // Orphan ruby internal parts outside a ruby container: wrap consecutive
            // ruby parts into an anonymous inline ruby container (CSS Ruby §2.2).
            if self.is_ruby_part(child) {
                let mut end = index + 1;
                while end < nodes.len() && (self.is_ruby_part(nodes[end]) || self.is_blank_text(nodes[end])) {
                    end += 1;
                }
                while end > index + 1 && self.is_blank_text(nodes[end - 1]) {
                    end -= 1;
                }
                skip_to = end;
                let pairs = self.build_ruby_pairs_of(&nodes[index..end], style, depth + 1, link);
                for pair in pairs {
                    c.inline.push(Item::Box(Box::new(pair)));
                }
                continue;
            }
            match &self.doc.node(child).data {
                NodeData::Text(t) => {
                    if !self.styles.highlights.is_empty()
                        && let Some(segs) = self.styles.highlights.get(&child).filter(|s| !s.is_empty())
                    {
                        push_highlighted_text(c, t, style, link, background, segs);
                    } else {
                        push_text(c, t, style, link, background);
                    }
                }
                NodeData::Element(e) => {
                    let Some(cs) = self.style(child).cloned() else { continue };
                    if cs.display == Display::None || cs.visually_hidden() {
                        continue;
                    }
                    let name = e.name.as_str();
                    if e.namespace == Namespace::Html && name == "br" {
                        c.inline.push(Item::Break(cs.clear));
                        continue;
                    }
                    if let Some(item) = self.replaced(child, &cs, link) {
                        self.place_replaced(c, item, &cs);
                        continue;
                    }
                    if !matches!(e.namespace, Namespace::Html | Namespace::MathMl) {
                        continue; // unsized SVG: nothing to show
                    }
                    match cs.display {
                        Display::None => {}
                        Display::Contents => self.collect_element(child, &cs, c, link, background, depth + 1),
                        Display::Inline if cs.writing_mode != style.writing_mode => {
                            // CSS Writing Modes 3 §3.1: an inline box whose writing mode
                            // differs from its containing block computes to `inline-block`.
                            let mut ib = (*cs).clone();
                            ib.display = Display::InlineBlock;
                            c.place(self.build_block(child, Rc::new(ib), depth + 1, link), self);
                        }
                        Display::Inline | Display::InlineListItem => {
                            let is_link = self.is_link(child);
                            let link = if is_link { Some(child) } else { link };
                            // Every inline element is kept as a box: for its
                            // background and borders, as the containing block
                            // of absolutely positioned boxes in it, and for its
                            // geometry (`getBoundingClientRect`).
                            let decorated = true;
                            // Sides in the line's direction: in vertical text,
                            // the inline start and end are physical top and bottom.
                            let mode = cs.writing_mode;
                            let margin = |i: usize| cs.margin[crate::orient::side(mode, i)].resolve(0.0).unwrap_or(0.0);
                            let inner = |i: usize| {
                                let i = crate::orient::side(mode, i);
                                (cs.border_width[i] + cs.padding[i].resolve(0.0)).max(0.0)
                            };
                            let (bidi_open, bidi_close) = bidi_controls(&cs);
                            c.inline.extend(bidi_open.iter().map(|&b| Item::Bidi(b)));
                            if decorated {
                                // The box (with its padding and borders) sits inside the margins.
                                let id = child as u32;
                                if margin(3) != 0.0 {
                                    c.inline.push(Item::Gap(margin(3)));
                                }
                                c.inline.push(Item::Open(id, cs.clone(), is_link));
                                if inner(3) > 0.0 {
                                    c.inline.push(Item::Gap(inner(3)));
                                }
                                if cs.display == Display::InlineListItem {
                                    if let Some(m) = self.marker(child, &cs) {
                                        let ms = if let Some(pm) = self.styles.marker.get(&child) {
                                            pm.style.clone()
                                        } else if let Some(ms_style) = self.styles.marker_style.get(&child) {
                                            let mut ms = (**ms_style).clone();
                                            if ms.white_space == slop_style::WhiteSpace::Normal {
                                                ms.white_space = slop_style::WhiteSpace::Pre;
                                            }
                                            Rc::new(ms)
                                        } else {
                                            let mut ms = (*cs).clone();
                                            ms.white_space = slop_style::WhiteSpace::Pre;
                                            Rc::new(ms)
                                        };
                                        let isolate = if cs.direction.is_rtl() { '\u{2067}' } else { '\u{2066}' };
                                        c.inline.push(Item::Bidi(isolate));
                                        c.inline.push(Item::Text { text: m, style: ms, link, background: None });
                                        c.inline.push(Item::Bidi('\u{2069}'));
                                    }
                                }
                                self.collect_element(child, &cs, c, link, background, depth + 1);
                                if inner(1) > 0.0 {
                                    c.inline.push(Item::Gap(inner(1)));
                                }
                                c.inline.push(Item::Close(id));
                                if margin(1) != 0.0 {
                                    c.inline.push(Item::Gap(margin(1)));
                                }
                            } else {
                                let (left, right) = (margin(3) + inner(3), margin(1) + inner(1));
                                if left != 0.0 {
                                    c.inline.push(Item::Gap(left));
                                }
                                self.collect_element(child, &cs, c, link, background, depth + 1);
                                if right != 0.0 {
                                    c.inline.push(Item::Gap(right));
                                }
                            }
                            c.inline.extend(bidi_close.iter().map(|&b| Item::Bidi(b)));
                        }
                        Display::Ruby => {
                            let is_link = self.is_link(child);
                            let link = if is_link { Some(child) } else { link };
                            let mode = cs.writing_mode;
                            let margin = |i: usize| cs.margin[crate::orient::side(mode, i)].resolve(0.0).unwrap_or(0.0);
                            let inner = |i: usize| {
                                let i = crate::orient::side(mode, i);
                                (cs.border_width[i] + cs.padding[i].resolve(0.0)).max(0.0)
                            };
                            let (bidi_open, bidi_close) = bidi_controls(&cs);
                            c.inline.extend(bidi_open.iter().map(|&b| Item::Bidi(b)));
                            let id = child as u32;
                            if margin(3) != 0.0 {
                                c.inline.push(Item::Gap(margin(3)));
                            }
                            c.inline.push(Item::Open(id, cs.clone(), is_link));
                            if inner(3) > 0.0 {
                                c.inline.push(Item::Gap(inner(3)));
                            }
                            let pairs = self.build_ruby_pairs_of(&self.kids(child), &cs, depth + 1, link);
                            for pair in pairs {
                                c.inline.push(Item::Box(Box::new(pair)));
                            }
                            if inner(1) > 0.0 {
                                c.inline.push(Item::Gap(inner(1)));
                            }
                            c.inline.push(Item::Close(id));
                            if margin(1) != 0.0 {
                                c.inline.push(Item::Gap(margin(1)));
                            }
                            c.inline.extend(bidi_close.iter().map(|&b| Item::Bidi(b)));
                        }
                        _ => {
                            let smg = cs.scroll_marker_group;
                            let smg_box = if smg.is_some() { self.build_scroll_marker_group(child, link) } else { None };
                            if smg.is_before() {
                                if let Some(gb) = smg_box {
                                    c.place(gb, self);
                                }
                                c.place(self.build_block(child, cs, depth + 1, link), self);
                            } else {
                                c.place(self.build_block(child, cs, depth + 1, link), self);
                                if let Some(gb) = smg_box {
                                    c.place(gb, self);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Put a replaced element in the line, or in a wrapper block when it is
    /// block-level, floated or absolutely positioned.
    fn place_replaced(&self, c: &mut Collector, item: Item, cs: &Rc<ComputedStyle>) {
        let block_level = !cs.display.is_inline_level() || cs.float != Float::None || cs.is_out_of_flow();
        let inline_transformed = !block_level && (cs.has_transform() || cs.preserve_3d || cs.backface_hidden);
        if !block_level && !inline_transformed {
            c.inline.push(item);
            return;
        }
        // The wrapper takes the margins, float, position and transform; the element
        // itself keeps its border, padding and size.
        let mut ws = (**cs).clone();
        ws.display = if block_level { Display::Block } else { Display::InlineBlock };
        ws.padding = [Length::ZERO, Length::ZERO, Length::ZERO, Length::ZERO];
        ws.border_width = [0.0; 4];
        // Its paint is the element's: the wrapper, as wide as the line,
        // would put background images and shadows outside the box.
        ws.background_color = Color::TRANSPARENT;
        ws.background = Default::default();
        ws.box_shadow = Default::default();
        ws.outline = None;
        ws.width = Size::Auto;
        ws.height = Size::Auto;
        ws.min_width = Length::ZERO;
        ws.max_width = Size::Auto;
        ws.min_height = Length::ZERO;
        ws.max_height = Size::Auto;
        ws.width_fit = false;
        ws.width_intrinsic = 0;
        ws.height_intrinsic = 0;
        ws.height_stretch = false;
        ws.height_fit = false;
        ws.width_fit_limit = None;
        ws.height_fit_limit = None;
        ws.contain_size = 0;
        ws.contain_layout = false;
        ws.contain_paint = false;
        ws.contain_intrinsic = [None, None];
        ws.overflow_hidden = false;
        if cs.margin[1].is_auto() && cs.margin[3].is_auto() {
            ws.text_align = TextAlign::Center;
        } else if cs.margin[3].is_auto() {
            ws.text_align = TextAlign::Right;
        } else if cs.margin[1].is_auto() {
            ws.text_align = TextAlign::Left;
        } else if !matches!(ws.text_align, TextAlign::WebkitCenter) {
            // Over-constrained: the box sits on the start side.
            ws.text_align = TextAlign::Start;
        }
        let item = match item {
            Item::Replaced(mut r) => {
                r.margins = false;
                // The element is the only thing on its line: no strut.
                ws.font_size = 0.0;
                ws.line_height = LineHeight::Px(0.0);
                // A percentage height resolves against the containing block,
                // which the wrapper knows: it takes the height and the
                // element fills it.
                if matches!(&cs.height, Size::Len(l) if l.has_percentage()) {
                    ws.height = cs.height.clone();
                    let mut rs = (*r.style).clone();
                    rs.height = Size::Len(Length::percent(100.0));
                    r.style = Rc::new(rs);
                }
                Item::Replaced(r)
            }
            other => other,
        };
        let wrapped = BlockBox { node: None, style: Rc::new(ws), kind: Kind::Block, content: Content::Inline(vec![item]), marker: None };
        if block_level {
            c.place(wrapped, self);
        } else {
            c.inline.push(Item::Box(Box::new(wrapped)));
        }
    }

    /// The children of a flex or grid container, each a block-level item.
    /// Absolutely positioned children are kept in the list; layout skips them.
    fn flex_items(&self, node: NodeId, style: &Rc<ComputedStyle>, depth: usize, link: Option<NodeId>, pseudos: bool) -> Vec<BlockBox> {
        let mut items = Vec::new();
        let mut pending: Vec<(NodeId, Rc<ComputedStyle>)> = Vec::new();
        self.collect_flex_items(node, style, style, depth, link, pseudos, &mut pending, &mut items);
        self.flush_flex_pending(&mut pending, style, depth, link, &mut items);
        items
    }

    fn flush_flex_pending(
        &self,
        pending: &mut Vec<(NodeId, Rc<ComputedStyle>)>,
        container_style: &Rc<ComputedStyle>,
        depth: usize,
        link: Option<NodeId>,
        items: &mut Vec<BlockBox>,
    ) {
        if pending.is_empty() {
            return;
        }
        let anon_style = Rc::new(container_style.anonymous_block());
        let mut c = Collector::new(&anon_style);
        for (n, s) in pending.drain(..) {
            self.collect(&[n], &s, &mut c, link, None, depth + 1);
        }
        let b = BlockBox { node: None, style: anon_style, kind: Kind::Block, content: c.finish(self), marker: None };
        if !matches!(&b.content, Content::Blocks(v) if v.is_empty()) {
            items.push(b);
        }
    }

    fn collect_flex_items(
        &self,
        node: NodeId,
        style: &Rc<ComputedStyle>,
        container_style: &Rc<ComputedStyle>,
        depth: usize,
        link: Option<NodeId>,
        pseudos: bool,
        pending: &mut Vec<(NodeId, Rc<ComputedStyle>)>,
        items: &mut Vec<BlockBox>,
    ) {
        if depth > MAX_DEPTH {
            return;
        }
        let pseudo_item = |ps: Option<&PseudoStyle>, pending: &mut Vec<(NodeId, Rc<ComputedStyle>)>, items: &mut Vec<BlockBox>| {
            if let Some(ps) = ps.filter(|_| pseudos) {
                if ps.style.display == Display::None || ps.style.visually_hidden() {
                    return;
                }
                self.flush_flex_pending(pending, container_style, depth, link, items);
                let ps = PseudoStyle { style: self.blockified(&ps.style), content: ps.content.clone(), image: ps.image.clone() };
                items.push(self.pseudo_box(&ps, link));
            }
        };
        if !self.styles.before.is_empty() {
            pseudo_item(self.styles.before.get(&node), pending, items);
        }
        for &child in self.kids(node).iter() {
            match &self.doc.node(child).data {
                NodeData::Text(t) => {
                    // CSS Flexbox §4 / CSS Text §4.1.1: only ASCII whitespace
                    // runs are ignored between flex items (`&nbsp;` is content).
                    if !t.trim_matches(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0c')).is_empty() {
                        pending.push((child, style.clone()));
                    } else if !pending.is_empty() {
                        // Preserve inter-word whitespace inside an already-open anonymous flex item.
                        pending.push((child, style.clone()));
                    }
                }
                NodeData::Element(e) => {
                    let Some(cs) = self.style(child).cloned() else { continue };
                    if cs.display == Display::None || cs.visually_hidden() {
                        continue;
                    }
                    if cs.display == Display::Contents {
                        self.collect_flex_items(child, &cs, container_style, depth + 1, link, true, pending, items);
                        continue;
                    }
                    self.flush_flex_pending(pending, container_style, depth, link, items);
                    if e.namespace == Namespace::Html && e.name == "br" {
                        continue;
                    }
                    if let Some(mut item) = self.replaced(child, &cs, link) {
                        // A text field, button or select in a row is stretched to
                        // the line's height like any other item (GitHub's search
                        // fields: an input inside a 32px-high inline-flex wrapper).
                        let stretched = !container_style.flex_column && cs.align_self.unwrap_or(container_style.align_items) == Align::Stretch && cs.height.is_auto() && !cs.margin[0].is_auto() && !cs.margin[2].is_auto();
                        let col_stretched = container_style.flex_column && cs.align_self.unwrap_or(container_style.align_items) == Align::Stretch && cs.width.is_auto() && !cs.margin[1].is_auto() && !cs.margin[3].is_auto();
                        if let Item::Replaced(r) = &mut item {
                            let stretchable = matches!(r.kind, ReplacedKind::Control { .. } | ReplacedKind::Gauge { .. } | ReplacedKind::ListBox(_) | ReplacedKind::Image | ReplacedKind::Svg);
                            r.stretch = stretched && stretchable;
                            r.fill = container_style.display.is_flex() && (!container_style.flex_column || (col_stretched && stretchable));
                            r.fill_v = container_style.display.is_flex() && container_style.flex_column;
                            // In a grid, `normal` puts an item with a natural
                            // ratio at the start; only `stretch` stretches it,
                            // the other side following the ratio (CSS Grid 1
                            // §6.2, csswg-drafts#5713).
                            if container_style.display.is_grid() && matches!(r.kind, ReplacedKind::Image | ReplacedKind::Svg) {
                                let explicit = |own: Option<Align>, own_normal: bool, parent: Align, parent_normal: bool| match own {
                                    Some(a) => a == Align::Stretch && !own_normal,
                                    None => parent == Align::Stretch && !parent_normal,
                                };
                                r.stretch = explicit(cs.align_self, cs.align_self_normal, container_style.align_items, container_style.align_items_normal) && cs.height.is_auto() && !cs.margin[0].is_auto() && !cs.margin[2].is_auto();
                                r.fill = explicit(cs.justify_self, cs.justify_self_normal, container_style.justify_items, container_style.justify_items_normal) && cs.width.is_auto() && !cs.margin[1].is_auto() && !cs.margin[3].is_auto();
                            }
                        }
                        // Wrap it like a block-level replaced element.
                        let mut c = Collector::new(container_style);
                        let mut bs = (*cs).clone();
                        bs.display = Display::Block;
                        self.place_replaced(&mut c, item, &Rc::new(bs));
                        items.extend(c.blocks);
                    } else if !matches!(e.namespace, Namespace::Html | Namespace::MathMl) {
                        continue;
                    } else {
                        let smg = cs.scroll_marker_group;
                        let smg_box = if smg.is_some() { self.build_scroll_marker_group(child, link) } else { None };
                        if smg.is_before() {
                            if let Some(gb) = smg_box {
                                items.push(gb);
                            }
                            items.push(self.build_block(child, self.blockified(&cs), depth + 1, link));
                        } else {
                            items.push(self.build_block(child, self.blockified(&cs), depth + 1, link));
                            if let Some(gb) = smg_box {
                                items.push(gb);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if !self.styles.after.is_empty() {
            pseudo_item(self.styles.after.get(&node), pending, items);
        }
    }

    fn attr_size(&self, node: NodeId) -> (Option<f32>, Option<f32>) {
        let Some(e) = self.doc.element(node) else { return (None, None) };
        let attr = |n: &str| e.attr(n).filter(|v| !v.contains('%')).and_then(|v| v.trim().trim_end_matches("px").parse::<f32>().ok()).filter(|v| *v >= 0.0);
        (attr("width"), attr("height"))
    }

    /// Images and form controls become atomic inline boxes.
    fn replaced(&self, node: NodeId, style: &Rc<ComputedStyle>, link: Option<NodeId>) -> Option<Item> {
        let e = self.doc.element(node)?;
        if e.namespace == Namespace::Html
            && !matches!(
                e.name.as_str(),
                "img" | "input" | "progress" | "meter" | "select" | "textarea" | "video" | "canvas" | "iframe" | "embed" | "object"
            )
        {
            return None;
        }
        let attr = self.attr_size(node);
        let css_sized = |s: &Size| matches!(s, Size::Len(_));
        let make = |kind: ReplacedKind, default: (f32, f32), intrinsic: Option<(f32, f32)>| {
            Some(Item::Replaced(Replaced { node, style: style.clone(), link, kind, attr, intrinsic, ratio_only: None, default, margins: true, stretch: false, fill: false, fill_v: false, compressible: false }))
        };
        if e.namespace != Namespace::Html {
            // SVG/MathML roots: keep their space, draw nothing (no vector graphics yet).
            let is_root = self.doc.parent(node).and_then(|p| self.doc.element(p)).is_none_or(|p| p.namespace == Namespace::Html);
            if !is_root || e.namespace != Namespace::Svg || e.name != "svg" {
                return None;
            }
            // Without explicit width/height attributes, an `<svg viewBox>` has
            // only an intrinsic aspect ratio and no natural size (SVG 2 §4.2,
            // CSS Images 3 §5.3).
            self.collect_svg_foreign_objects(node, link);
            let natural = slop_svg::natural_size(self.doc, node);
            if slop_svg::has_explicit_size(self.doc, node) {
                return make(ReplacedKind::Svg, natural.unwrap_or((300.0, 150.0)), natural);
            }
            let ratio_only = natural.filter(|(w, h)| *w > 0.0 && *h > 0.0).map(|(w, h)| w / h);
            return Some(Item::Replaced(Replaced { node, style: style.clone(), link, kind: ReplacedKind::Svg, attr, intrinsic: None, ratio_only, default: (300.0, 150.0), margins: true, stretch: false, fill: false, fill_v: false, compressible: false }));
        }
        let fs = style.font_size;
        match e.name.as_str() {
            "img" => {
                if let Some(&size) = self.images.get(&node) {
                    if size.0 == 0.0 && size.1 == 0.0 {
                        // Ratio-less SVG (no viewBox, width, or height): 300x150 default, no aspect ratio.
                        return make(ReplacedKind::Image, (300.0, 150.0), None);
                    }
                    if size.0 < 0.0 && size.1 < 0.0 {
                        // Ratio-only SVG (viewBox without explicit width/height):
                        // fills containing block width at its natural aspect ratio.
                        let (dw, dh) = (size.0.abs(), size.1.abs());
                        return Some(Item::Replaced(Replaced {
                            node,
                            style: style.clone(),
                            link,
                            kind: ReplacedKind::Image,
                            attr,
                            intrinsic: None,
                            ratio_only: Some(dw / dh),
                            default: (dw, dh),
                            margins: true,
                            stretch: false,
                            fill: false,
                            fill_v: false,
                            compressible: false,
                        }));
                    }
                    let density = e.attr("srcset").map(srcset_density).unwrap_or(1.0);
                    let scaled = (size.0 / density, size.1 / density);
                    return make(ReplacedKind::Image, scaled, Some(scaled));
                }
                if attr.0.is_some() && attr.1.is_some() || css_sized(&style.width) && css_sized(&style.height) {
                    return make(ReplacedKind::Placeholder, (0.0, 0.0), None);
                }
                let alt = e.attr("alt").map(str::trim).filter(|a| !a.is_empty())?;
                Some(Item::Text { text: alt.to_string(), style: style.clone(), link, background: None })
            }
            "input" => {
                let kind = e.attr("type").unwrap_or("text").to_ascii_lowercase();
                let focused = self.focus == Some(node);
                let placeholder = self.styles.placeholder.get(&node).map(|s| (s.color, s.paint_opacity));
                let control = |label: Option<String>, hint: bool, check: Option<bool>| ReplacedKind::Control { label, hint, check, focused, multiline: false, placeholder, arrow: false };
                match kind.as_str() {
                    "hidden" => None,
                    "checkbox" | "radio" => {
                        // Check boxes keep their size whatever padding text fields get.
                        let mut st = (**style).clone();
                        st.padding = [Length::ZERO, Length::ZERO, Length::ZERO, Length::ZERO];
                        let kind = control(None, false, Some(self.doc.is_checked(node)));
                        Some(Item::Replaced(Replaced { node, style: Rc::new(st), link, kind, attr, intrinsic: None, ratio_only: None, default: (13.0, 13.0), margins: true, stretch: false, fill: false, fill_v: false, compressible: false }))
                    }
                    "submit" | "button" | "reset" => {
                        let label = e.attr("value").map(str::to_string).unwrap_or_else(|| if kind == "reset" { "Reset".into() } else { "Submit".into() });
                        let width = label.chars().count() as f32 * fs * 0.55 + 12.0;
                        make(control(Some(label), false, None), (width, fs * 1.2), None)
                    }
                    "image" => make(ReplacedKind::Placeholder, (attr.0.unwrap_or(24.0), attr.1.unwrap_or(24.0)), None),
                    "range" => {
                        let num = |name: &str, default: f32| e.attr(name).and_then(|v| v.trim().parse::<f32>().ok()).unwrap_or(default);
                        let (min, max) = (num("min", 0.0), num("max", 100.0));
                        // The control's current value (a script's or the user's), as text fields show theirs.
                        let value = self.doc.input_value(node).and_then(|v| v.trim().parse::<f32>().ok()).unwrap_or((min + max) / 2.0);
                        let fraction = if max > min { ((value - min) / (max - min)).clamp(0.0, 1.0) } else { 0.0 };
                        let mut item = make(ReplacedKind::Gauge { fraction, slider: true }, (129.0, 16.0), None);
                        if let Some(Item::Replaced(r)) = &mut item {
                            r.compressible = true;
                        }
                        item
                    }
                    "color" => {
                        let value = e.attr("value").map(str::trim).filter(|v| v.len() == 7 && v.starts_with('#'));
                        let color = value.and_then(|v| u32::from_str_radix(&v[1..], 16).ok()).unwrap_or(0);
                        make(ReplacedKind::Swatch(color), (44.0, fs * 1.2), None)
                    }
                    "date" | "time" | "datetime-local" | "month" | "week" => {
                        let (label, hint) = date_time_label(&kind, e.attr("value").unwrap_or("").trim());
                        let width = (label.chars().count() as f32 + 3.0) * fs * 0.55;
                        make(control(Some(label), hint, None), (width, fs * 1.2), None)
                    }
                    _ => {
                        let value = self.doc.input_value(node).filter(|v| !v.is_empty());
                        let shown = match value {
                            Some(v) if kind == "password" => Some("•".repeat(v.chars().count())),
                            Some(v) => Some(v.to_string()),
                            None => None,
                        };
                        let hint = shown.is_none();
                        let label = shown.or_else(|| e.attr("placeholder").map(str::to_string));
                        // `size` is a width in characters; `field-sizing: content` sizes to the displayed text.
                        let chars = if style.field_sizing_content {
                            label.as_deref().map_or(0.0, |s| s.chars().count() as f32)
                        } else {
                            e.attr("size").and_then(|s| s.trim().parse::<f32>().ok()).filter(|s| *s > 0.0).unwrap_or(20.0).min(500.0)
                        };
                        let mut item = make(control(label, hint, None), (chars * fs * 0.5, fs * 1.2), None);
                        if let Some(Item::Replaced(r)) = &mut item {
                            r.compressible = true;
                        }
                        item
                    }
                }
            }
            "progress" | "meter" => {
                let num = |name: &str| e.attr(name).and_then(|v| v.trim().parse::<f32>().ok());
                let (min, max) = if e.name == "meter" { (num("min").unwrap_or(0.0), num("max").unwrap_or(1.0)) } else { (0.0, num("max").unwrap_or(1.0)) };
                let fraction = num("value").map_or(0.0, |v| if max > min { ((v - min) / (max - min)).clamp(0.0, 1.0) } else { 0.0 });
                make(ReplacedKind::Gauge { fraction, slider: false }, (160.0, fs), None)
            }
            "select" => {
                use slop_css::validity;
                let option_text = |o: NodeId| {
                    let label = self.doc.attribute(o, "label").filter(|l| !l.is_empty());
                    label.map(str::to_string).unwrap_or_else(|| self.doc.text_content(o).split_whitespace().collect::<Vec<_>>().join(" "))
                };
                let size = validity::display_size(self.doc, node);
                if size > 1 || e.attr("multiple").is_some() {
                    // A list box: every option (and group label), the selected ones highlighted.
                    let selected = validity::selected_options(self.doc, node);
                    let mut rows = Vec::new();
                    for &c in self.doc.children(node) {
                        match self.doc.element(c).map(|x| x.name.as_str()) {
                            Some("option") => rows.push(ListRow { text: option_text(c), selected: selected.contains(&c), group: false, disabled: validity::is_disabled(self.doc, c) }),
                            Some("optgroup") => {
                                rows.push(ListRow { text: self.doc.attribute(c, "label").unwrap_or("").to_string(), selected: false, group: true, disabled: false });
                                for &o in self.doc.children(c) {
                                    if self.doc.element(o).is_some_and(|x| x.is_html("option")) {
                                        rows.push(ListRow { text: format!("    {}", option_text(o)), selected: selected.contains(&o), group: false, disabled: validity::is_disabled(self.doc, o) });
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    let longest = if style.contain_size > 0 {
                        4.0
                    } else {
                        rows.iter().map(|r| r.text.chars().count()).max().unwrap_or(0).max(4) as f32
                    };
                    return make(ReplacedKind::ListBox(rows), (longest * fs * 0.55 + 20.0, size as f32 * fs * 1.2), None);
                }
                // Our arrow, unless the page asks for no native look. Like a
                // native drop-down, the box is as wide as its longest option
                // plus the arrow, so neither spills out of it.
                let arrow = style.appearance != slop_style::Appearance::None;
                let label = validity::selected_options(self.doc, node).first().map(|&o| option_text(o));
                let longest = if style.contain_size > 0 {
                    0.0
                } else if style.field_sizing_content {
                    label.as_deref().map_or(0.0, |s| s.chars().count() as f32)
                } else {
                    let options = self.doc.descendants(node).filter(|&o| self.doc.element(o).is_some_and(|x| x.is_html("option")));
                    options.map(|o| option_text(o).chars().count()).max().unwrap_or(0) as f32
                };
                let width = longest * fs * 0.55 + if arrow { fs * 1.5 } else { 0.0 };
                let focused = self.focus == Some(node);
                make(ReplacedKind::Control { label, hint: false, check: None, focused, multiline: false, placeholder: None, arrow }, (width.max(fs * 2.0), fs * 1.2), None)
            }
            "textarea" => {
                let text = self.doc.input_value(node).map(str::to_string).unwrap_or_else(|| self.doc.text_content(node));
                let hint = text.is_empty();
                let label = if hint { e.attr("placeholder").map(str::to_string) } else { Some(text) };
                let (cols, rows) = if style.field_sizing_content {
                    let text_str = label.as_deref().unwrap_or("");
                    let lines: Vec<&str> = text_str.split('\n').collect();
                    let max_cols = lines.iter().map(|l| l.chars().count()).max().unwrap_or(0) as f32;
                    (max_cols, lines.len().max(1) as f32)
                } else {
                    let rows = e.attr("rows").and_then(|r| r.trim().parse::<f32>().ok()).unwrap_or(2.0).clamp(1.0, 100.0);
                    let cols = e.attr("cols").and_then(|c| c.trim().parse::<f32>().ok()).unwrap_or(20.0).clamp(1.0, 1000.0);
                    (cols, rows)
                };
                let focused = self.focus == Some(node);
                let placeholder = self.styles.placeholder.get(&node).map(|s| (s.color, s.paint_opacity));
                make(ReplacedKind::Control { label, hint, check: None, focused, multiline: true, placeholder, arrow: false }, (cols * fs * 0.5, rows * fs * 1.2), None)
            }
            // A video shows its poster frame, when it has one.
            "video" if self.images.contains_key(&node) => {
                self.video_overlay(node);
                let size = self.images[&node];
                make(ReplacedKind::Image, size, Some(size))
            }
            // A canvas shows its bitmap, whose size (300 x 150 unless its
            // attributes say otherwise) is its natural size; undrawn, it is clear.
            "canvas" => {
                let size = self.images.get(&node).copied().unwrap_or((attr.0.unwrap_or(300.0), attr.1.unwrap_or(150.0)));
                Some(Item::Replaced(Replaced {
                    node,
                    style: style.clone(),
                    link,
                    kind: ReplacedKind::Image,
                    attr: (None, None),
                    intrinsic: Some(size),
                    ratio_only: None,
                    default: size,
                    margins: true,
                    stretch: false,
                    fill: false,
                    fill_v: false,
                    compressible: false,
                }))
            }
            // An iframe whose document was drawn shows it.
            "iframe" if self.images.contains_key(&node) => {
                let size = self.images[&node];
                make(ReplacedKind::Image, (300.0, 150.0), Some(size))
            }
            // A frame whose document is not drawn (about:blank, or not
            // loaded) is transparent, as an empty document is.
            "iframe" => make(ReplacedKind::Frame, (300.0, 150.0), None),
            // An <embed> or <object> whose data is an image shows it.
            "embed" | "object" if self.images.contains_key(&node) => {
                let size = self.images[&node];
                if size.0 == 0.0 && size.1 == 0.0 {
                    make(ReplacedKind::Image, (300.0, 150.0), None)
                } else if size.0 < 0.0 && size.1 < 0.0 {
                    let (dw, dh) = (size.0.abs(), size.1.abs());
                    Some(Item::Replaced(Replaced {
                        node,
                        style: style.clone(),
                        link,
                        kind: ReplacedKind::Image,
                        attr,
                        intrinsic: None,
                        ratio_only: Some(dw / dh),
                        default: (dw, dh),
                        margins: true,
                        stretch: false,
                        fill: false,
                        fill_v: false,
                        compressible: false,
                    }))
                } else {
                    make(ReplacedKind::Image, size, Some(size))
                }
            }
            // HTML 4.8.7: an <object> whose resource did not load falls back to
            // rendering its child content instead of a blank placeholder box.
            "object" => None,
            // HTML 4.8.9: a <video> without a poster or decoded frame yet is
            // transparent (shows its own CSS background or the container behind
            // it rather than a bright placeholder box).
            "video" => {
                self.video_overlay(node);
                make(ReplacedKind::Frame, (300.0, 150.0), None)
            }
            "embed" => make(ReplacedKind::Placeholder, (300.0, 150.0), None),
            _ => None,
        }
    }

    fn build_table(&self, node: NodeId, style: Rc<ComputedStyle>, depth: usize, link: Option<NodeId>) -> BlockBox {
        self.build_table_of(Some(node), self.doc.children(node), style, depth, link)
    }

    /// A table from its children: an element's, or (`node` None) the run of
    /// table parts an anonymous table is made for (CSS 2.1 17.2.1).
    fn build_table_of(&self, node: Option<NodeId>, children: &[NodeId], style: Rc<ComputedStyle>, depth: usize, link: Option<NodeId>) -> BlockBox {
        if depth > MAX_DEPTH {
            return BlockBox { node, style, kind: Kind::Block, content: Content::Blocks(Vec::new()), marker: None };
        }
        // Rows in three bands: the first header group goes on top and the
        // first footer group at the bottom, wherever they appear (CSS 2.1
        // 17.2). Each row remembers the group it came from, if any.
        let mut bands: [Vec<(BlockBox, Option<Group>)>; 3] = Default::default();
        let (mut head_used, mut foot_used) = (false, false);
        let mut rows: Vec<(BlockBox, Option<Group>)> = Vec::new();
        let mut captions = Vec::new();
        let mut columns: Vec<Size> = Vec::new();
        let mut column_styles: Vec<[Option<Rc<ComputedStyle>>; 2]> = Vec::new();
        let mut column_nodes: Vec<[Option<NodeId>; 2]> = Vec::new();
        let mut empty_band_groups: [Vec<(NodeId, usize)>; 3] = [Vec::new(), Vec::new(), Vec::new()];
        // Children that are not rows/captions get wrapped in an anonymous row and cell.
        let mut stray: Vec<(NodeId, Rc<ComputedStyle>)> = Vec::new();
        let mut stray_cells: Vec<BlockBox> = Vec::new();
        let row_style = Rc::new(style.anonymous_block());

        let flush = |stray: &mut Vec<(NodeId, Rc<ComputedStyle>)>, stray_cells: &mut Vec<BlockBox>, rows: &mut Vec<(BlockBox, Option<Group>)>| {
            if !stray.is_empty() {
                let cell = self.anonymous_styled(stray, &style, depth + 2, link, Kind::Cell { colspan: 1, rowspan: 1, col: 0 });
                if !matches!(&cell.content, Content::Blocks(v) if v.is_empty()) {
                    stray_cells.push(cell);
                }
                stray.clear();
            }
            if !stray_cells.is_empty() {
                let row = BlockBox { node: None, style: row_style.clone(), kind: Kind::Row { group: None }, content: Content::Blocks(std::mem::take(stray_cells)), marker: None };
                rows.push((row, None));
            }
        };
        let make_row = |r: NodeId, rs: Rc<ComputedStyle>| {
            let cells = self.build_cells(r, depth + 2, link);
            BlockBox { node: Some(r), style: rs, kind: Kind::Row { group: None }, content: Content::Blocks(cells), marker: None }
        };
        let mut flat_children: Vec<(NodeId, Rc<ComputedStyle>)> = Vec::new();
        self.flatten_table_children(children, &style, depth, &mut flat_children);
        let mut group_id = 0;
        for (child, pstyle) in flat_children {
            if let NodeData::Text(t) = &self.doc.node(child).data {
                if !t.trim().is_empty() || !stray.is_empty() {
                    stray.push((child, pstyle));
                }
                continue;
            }
            let tag = self.doc.element(child).map(|e| e.name.as_str()).unwrap_or("");
            if matches!(tag, "col" | "colgroup") || self.style(child).is_some_and(|s| s.table_column > 0) {
                // A column is a proper table child: it ends a run of stray ones.
                flush(&mut stray, &mut stray_cells, &mut rows);
                self.table_columns(child, &mut columns, &mut column_styles, &mut column_nodes, None, None);
                continue;
            }
            let Some(cs) = self.style(child).cloned() else { continue };
            match cs.display {
                Display::None => {}
                Display::TableRowGroup => {
                    flush(&mut stray, &mut stray_cells, &mut rows);
                    group_id += 1;
                    let band = match cs.table_group_kind {
                        1 if !head_used => { head_used = true; Some(0) }
                        2 if !foot_used => { foot_used = true; Some(2) }
                        _ => None,
                    };
                    let mut group_rows = Vec::new();
                    // Anything in a group that is not a row goes in an
                    // anonymous row, consecutive pieces together.
                    let mut loose: Vec<(NodeId, Rc<ComputedStyle>)> = Vec::new();
                    let group = Group { id: group_id, node: Some(child), style: cs.clone() };
                    let flush_loose = |loose: &mut Vec<(NodeId, Rc<ComputedStyle>)>, group_rows: &mut Vec<(BlockBox, Option<Group>)>| {
                        if loose.is_empty() {
                            return;
                        }
                        let cells = self.cells_of_styled(loose, &cs, depth + 2, link);
                        loose.clear();
                        if !cells.is_empty() {
                            let row = BlockBox { node: None, style: Rc::new(cs.anonymous_block()), kind: Kind::Row { group: None }, content: Content::Blocks(cells), marker: None };
                            group_rows.push((row, Some(group.clone())));
                        }
                    };
                    let gkids = self.kids(child);
                    let has_contents = gkids.iter().any(|&k| {
                        matches!(self.doc.node(k).data, NodeData::Element(_))
                            && self.style(k).is_some_and(|s| s.display == Display::Contents)
                    });
                    group_rows.reserve(gkids.len());
                    if !has_contents {
                        for &r in gkids.iter() {
                            match self.style(r) {
                                Some(rs) if rs.display == Display::TableRow => {
                                    flush_loose(&mut loose, &mut group_rows);
                                    group_rows.push((make_row(r, rs.clone()), Some(group.clone())));
                                }
                                Some(rs) if rs.display == Display::None => {}
                                _ => loose.push((r, cs.clone())),
                            }
                        }
                    } else {
                        let mut group_flat: Vec<(NodeId, Rc<ComputedStyle>)> = Vec::with_capacity(gkids.len());
                        self.flatten_table_children(&gkids, &cs, depth + 1, &mut group_flat);
                        for (r, rpstyle) in group_flat {
                            match self.style(r).cloned() {
                                Some(rs) if rs.display == Display::TableRow => {
                                    flush_loose(&mut loose, &mut group_rows);
                                    group_rows.push((make_row(r, rs), Some(group.clone())));
                                }
                                Some(rs) if rs.display == Display::None => {}
                                _ => loose.push((r, rpstyle)),
                            }
                        }
                    }
                    flush_loose(&mut loose, &mut group_rows);
                    if group_rows.is_empty() {
                        match band {
                            Some(b) => empty_band_groups[b].push((child, bands[b].len())),
                            None => empty_band_groups[1].push((child, rows.len())),
                        }
                    } else {
                        match band {
                            Some(b) => bands[b] = group_rows,
                            None => rows.extend(group_rows),
                        }
                    }
                }
                Display::TableRow => {
                    flush(&mut stray, &mut stray_cells, &mut rows);
                    rows.push((make_row(child, cs), None));
                }
                Display::TableCaption => captions.push(self.build_block(child, cs, depth + 1, link)),
                Display::TableCell => {
                    if !stray.is_empty() {
                        let cell = self.anonymous_styled(&stray, &style, depth + 2, link, Kind::Cell { colspan: 1, rowspan: 1, col: 0 });
                        if !matches!(&cell.content, Content::Blocks(v) if v.is_empty()) {
                            stray_cells.push(cell);
                        }
                        stray.clear();
                    }
                    stray_cells.push(self.build_block(child, cs, depth + 1, link));
                }
                _ => stray.push((child, pstyle)),
            }
        }
        flush(&mut stray, &mut stray_cells, &mut rows);
        bands[1] = rows;
        let [head, body, foot] = bands;
        let head_len = head.len();
        let body_len = body.len();
        let mut empty_groups = Vec::new();
        for (gn, off) in empty_band_groups[0].drain(..) {
            empty_groups.push((gn, off));
        }
        for (gn, off) in empty_band_groups[1].drain(..) {
            empty_groups.push((gn, head_len + off));
        }
        for (gn, off) in empty_band_groups[2].drain(..) {
            empty_groups.push((gn, head_len + body_len + off));
        }
        let (mut rows, groups): (Vec<BlockBox>, Vec<Option<Group>>) = head.into_iter().chain(body).chain(foot).unzip();
        let ncols = crate::table::assign_slots(&mut rows).max(columns.len().min(1000));
        let style = if style.border_collapse { crate::table::collapse_borders(&style, &mut rows, &groups, ncols, &column_styles) } else { style };
        let group_nodes: Vec<Option<NodeId>> = groups.iter().map(|g| g.as_ref().and_then(|g| g.node)).collect();
        for (row, g) in rows.iter_mut().zip(groups) {
            row.kind = Kind::Row { group: g.map(|g| g.style) };
        }
        BlockBox { node, style, kind: Kind::Table { captions, columns, ncols, column_styles, column_nodes, group_nodes, empty_groups }, content: Content::Blocks(rows), marker: None }
    }

    /// The widths a `<col>` or `<colgroup>` gives its columns (`span` of them).
    fn table_columns(
        &self,
        el: NodeId,
        columns: &mut Vec<Size>,
        styles: &mut Vec<[Option<Rc<ComputedStyle>>; 2]>,
        nodes: &mut Vec<[Option<NodeId>; 2]>,
        group: Option<&Rc<ComputedStyle>>,
        group_node: Option<NodeId>,
    ) {
        let Some(e) = self.doc.element(el) else { return };
        let span = e.attr("span").and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(1).clamp(1, 1000);
        let style = self.style(el).cloned();
        let width = style.as_ref().map_or(Size::Auto, |s| s.width.clone());
        let kind = style.as_ref().map_or(0, |s| s.table_column);
        let is_group = kind == 2 || (kind == 0 && e.name == "colgroup");
        if is_group && group.is_none() {
            let is_col = |c: NodeId| self.doc.element(c).is_some_and(|e| self.style(c).map_or(e.name == "col", |s| s.table_column == 1));
            let cols: Vec<NodeId> = self.doc.children(el).iter().copied().filter(|&c| is_col(c)).collect();
            if !cols.is_empty() {
                for c in cols {
                    let before = columns.len();
                    self.table_columns(c, columns, styles, nodes, style.as_ref(), Some(el));
                    // A column without a width of its own takes the group's.
                    for w in &mut columns[before..] {
                        if matches!(w, Size::Auto) {
                            *w = width.clone();
                        }
                    }
                }
                return;
            }
        }
        if columns.len() + span <= 1000 {
            columns.extend(std::iter::repeat_n(width, span));
            let entry = if is_group && group.is_none() { [style.clone(), None] } else { [group.cloned(), style.clone()] };
            styles.extend(std::iter::repeat_n(entry, span));
            let nentry = if is_group && group.is_none() { [Some(el), None] } else { [group_node, Some(el)] };
            nodes.extend(std::iter::repeat_n(nentry, span));
        }
    }

    fn build_cells(&self, row: NodeId, depth: usize, link: Option<NodeId>) -> Vec<BlockBox> {
        let Some(style) = self.style(row) else { return Vec::new() };
        if depth > MAX_DEPTH {
            return Vec::new();
        }
        let rkids = self.kids(row);
        let has_contents = rkids.iter().any(|&k| {
            matches!(self.doc.node(k).data, NodeData::Element(_))
                && self.style(k).is_some_and(|s| s.display == Display::Contents)
        });
        if !has_contents {
            let mut cells = Vec::with_capacity(rkids.len());
            let mut loose: Vec<(NodeId, Rc<ComputedStyle>)> = Vec::new();
            let flush = |loose: &mut Vec<(NodeId, Rc<ComputedStyle>)>, cells: &mut Vec<BlockBox>| {
                if loose.is_empty() {
                    return;
                }
                let cell = self.anonymous_styled(loose, style, depth + 1, link, Kind::Cell { colspan: 1, rowspan: 1, col: 0 });
                loose.clear();
                if !matches!(&cell.content, Content::Blocks(v) if v.is_empty()) {
                    cells.push(cell);
                }
            };
            for &child in rkids.iter() {
                match &self.doc.node(child).data {
                    NodeData::Text(t) => {
                        if !t.trim().is_empty() || !loose.is_empty() {
                            loose.push((child, style.clone()));
                        }
                    }
                    NodeData::Element(_) => {
                        let Some(cs) = self.style(child) else { continue };
                        match cs.display {
                            Display::None => {}
                            Display::TableCell => {
                                flush(&mut loose, &mut cells);
                                cells.push(self.build_block(child, cs.clone(), depth, link));
                            }
                            _ => loose.push((child, style.clone())),
                        }
                    }
                    _ => {}
                }
            }
            flush(&mut loose, &mut cells);
            return cells;
        }
        let style = style.clone();
        let mut flat: Vec<(NodeId, Rc<ComputedStyle>)> = Vec::with_capacity(rkids.len());
        self.flatten_table_children(&rkids, &style, depth, &mut flat);
        self.cells_of_styled(&flat, &style, depth, link)
    }

    /// The cells of a row from its children: anything that is not a cell
    /// (text, inline or block boxes) goes in an anonymous cell, consecutive
    /// pieces together (CSS 2.1 17.2.1).
    fn cells_of_styled(
        &self,
        children: &[(NodeId, Rc<ComputedStyle>)],
        row_style: &Rc<ComputedStyle>,
        depth: usize,
        link: Option<NodeId>,
    ) -> Vec<BlockBox> {
        let mut cells = Vec::new();
        if depth > MAX_DEPTH {
            return cells;
        }
        let mut loose: Vec<(NodeId, Rc<ComputedStyle>)> = Vec::new();
        let flush = |loose: &mut Vec<(NodeId, Rc<ComputedStyle>)>, cells: &mut Vec<BlockBox>| {
            if loose.is_empty() {
                return;
            }
            let cell = self.anonymous_styled(loose, row_style, depth + 1, link, Kind::Cell { colspan: 1, rowspan: 1, col: 0 });
            loose.clear();
            if !matches!(&cell.content, Content::Blocks(v) if v.is_empty()) {
                cells.push(cell);
            }
        };
        for (child, pstyle) in children {
            let child = *child;
            match &self.doc.node(child).data {
                NodeData::Text(t) => {
                    if !t.trim().is_empty() || !loose.is_empty() {
                        loose.push((child, pstyle.clone()));
                    }
                }
                NodeData::Element(_) => {
                    let Some(cs) = self.style(child).cloned() else { continue };
                    match cs.display {
                        Display::None => {}
                        Display::TableCell => {
                            flush(&mut loose, &mut cells);
                            cells.push(self.build_block(child, cs, depth, link));
                        }
                        _ => loose.push((child, pstyle.clone())),
                    }
                }
                _ => {}
            }
        }
        flush(&mut loose, &mut cells);
        cells
    }

    /// The list marker text for a list item: "•", "3.", "iv.", ...
    fn marker(&self, li: NodeId, style: &ComputedStyle) -> Option<String> {
        if self.styles.marker_none.contains(&li) {
            return None;
        }
        // `::marker { content: ... }` replaces the marker's text.
        if let Some(m) = self.styles.marker.get(&li) {
            return Some(m.content.to_string());
        }
        let ordinal = self.styles.list_item_value(li);
        let rtl = style.direction.is_rtl();
        match &style.list_style {
            ListStyle::None => None,
            ListStyle::Str(s) => Some(s.to_string()),
            ListStyle::Symbols(cs) => Some(cs.format_marker_standalone(ordinal, rtl)),
            ListStyle::Named(name) => {
                let reg = self.styles.counter_styles_for(self.doc, li);
                reg.format_marker(ordinal, name, rtl)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn counters() {
        let reg = slop_style::counter_style::CounterStyleRegistry::default();
        assert_eq!(reg.format_counter(1, "lower-alpha", false), "a");
        assert_eq!(reg.format_counter(27, "lower-alpha", false), "aa");
        assert_eq!(reg.format_counter(1994, "lower-roman", false), "mcmxciv");
    }
}

/// Give the first letter of a block's first line (with the punctuation
/// around it) the `::first-letter` style (CSS Pseudo 4 §2.4). A block that
/// starts with a block passes it on to that block's first line, unless
/// that block has a first letter of its own.
fn first_letter(content: &mut Content, letter: &Rc<ComputedStyle>, has_own: &dyn Fn(NodeId) -> bool) {
    match content {
        Content::Inline(items) => split_first_letter(items, letter),
        Content::Blocks(blocks) => {
            let Some(first) = blocks.iter_mut().find(|b| b.style.float == slop_style::Float::None && !b.style.is_out_of_flow()) else { return };
            if !matches!(first.kind, Kind::Block) || first.node.is_some_and(has_own) {
                return;
            }
            first_letter(&mut first.content, letter, has_own);
        }
    }
}

/// Mark the content the block's first line is in (its own, or its first
/// block's when it starts with a block) with the `::first-line` style.
fn first_line(content: &mut Content, line: &Rc<ComputedStyle>, has_own: &dyn Fn(NodeId) -> bool) {
    match content {
        Content::Inline(items) => items.insert(0, Item::FirstLine(line.clone())),
        Content::Blocks(blocks) => {
            let Some(first) = blocks.iter_mut().find(|b| b.style.float == slop_style::Float::None && !b.style.is_out_of_flow()) else { return };
            if !matches!(first.kind, Kind::Block) || first.node.is_some_and(has_own) {
                return;
            }
            first_line(&mut first.content, line, has_own);
        }
    }
}

/// Pixel density (`x` descriptor, default 1.0) of the selected `srcset`
/// candidate, matching `main.rs::pick_srcset` (HTML §4.8.4.3.7).
fn srcset_density(srcset: &str) -> f32 {
    let mut candidates: Vec<(f32, f32)> = Vec::new();
    let mut rest = srcset;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ',');
        if rest.is_empty() {
            break;
        }
        let end = rest.find(|c: char| c.is_ascii_whitespace()).unwrap_or(rest.len());
        let url = &rest[..end];
        rest = &rest[end..];
        let mut descriptor = "1x";
        if !url.ends_with(',') {
            let stop = rest.find(',').unwrap_or(rest.len());
            descriptor = rest[..stop].split_ascii_whitespace().next().unwrap_or("1x");
            rest = &rest[stop..];
        }
        let value = |suffix: char| descriptor.strip_suffix(suffix).and_then(|n| n.parse::<f32>().ok());
        let (weight, density) = if let Some(w) = value('w') {
            (w, 1.0)
        } else if let Some(x) = value('x').filter(|&x| x > 0.0 && x.is_finite()) {
            (x * 1000.0, x)
        } else {
            (1000.0, 1.0)
        };
        if !url.trim_end_matches(',').is_empty() {
            candidates.push((weight, density));
        }
    }
    let wanted = 800.0;
    candidates
        .iter()
        .filter(|c| c.0 >= wanted)
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .or_else(|| candidates.iter().max_by(|a, b| a.0.total_cmp(&b.0)))
        .map_or(1.0, |c| c.1)
}

fn split_first_letter(items: &mut Vec<Item>, letter: &Rc<ComputedStyle>) {
    let mut at = None;
    for (i, item) in items.iter().enumerate() {
        match item {
            Item::Gap(_) | Item::Open(..) | Item::Close(_) | Item::Bidi(_) | Item::Float(_) | Item::Abs(_) | Item::FirstLine(_) => {}
            Item::Text { text, .. } if text.chars().all(char::is_whitespace) => {}
            Item::Text { .. } => {
                at = Some(i);
                break;
            }
            _ => return,
        }
    }
    let Some(at) = at else { return };
    let Item::Text { text, style, link, background } = &items[at] else { return };
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut i = 0;
    while i < chars.len() && chars[i].1.is_whitespace() {
        // A preserved line break first: the letter is not on the first line.
        if chars[i].1 == '\n' && style.white_space.preserves_newlines() {
            return;
        }
        i += 1;
    }
    let start = chars[i].0;
    while i < chars.len() && is_letter_punctuation(chars[i].1) {
        i += 1;
    }
    // The letter, with the combining marks that go with it.
    if i >= chars.len() || chars[i].1.is_whitespace() {
        return;
    }
    i += 1;
    while i < chars.len() && is_combining(chars[i].1) {
        i += 1;
    }
    while i < chars.len() && is_letter_punctuation(chars[i].1) {
        i += 1;
    }
    let end = chars.get(i).map_or(text.len(), |c| c.0);
    let (before, part, after) = (text[..start].to_string(), text[start..end].to_string(), text[end..].to_string());
    let (style, link, background) = (style.clone(), *link, *background);
    let s = letter;
    let bg = if s.background_color.is_visible() { Some(s.background_color) } else { background };
    let mut new = Vec::new();
    if !before.is_empty() {
        new.push(Item::Text { text: before, style: style.clone(), link, background });
    }
    if s.float != slop_style::Float::None {
        let block = BlockBox { node: None, style: s.clone(), kind: Kind::Block, content: Content::Inline(vec![Item::Text { text: part, style: s.clone(), link, background: None }]), marker: None };
        new.push(Item::Float(Box::new(block)));
    } else {
        let margin = |i: usize| s.margin[i].resolve(0.0).unwrap_or(0.0).max(0.0);
        let inner = |i: usize| (s.border_width[i] + s.padding[i].resolve(0.0)).max(0.0);
        let decorated = s.visible && (s.background_color.is_visible() || s.border_width.iter().any(|w| *w > 0.0) || s.outline.is_some() || s.background.iter().any(|l| !matches!(l.image, slop_style::BgImage::None)));
        let gap = |new: &mut Vec<Item>, w: f32| {
            if w > 0.0 {
                new.push(Item::Gap(w));
            }
        };
        if decorated {
            // Drawn like an inline element's box, behind the letter.
            const ID: u32 = u32::MAX - 1;
            gap(&mut new, margin(3));
            new.push(Item::Open(ID, s.clone(), false));
            gap(&mut new, inner(3));
            new.push(Item::Text { text: part, style: s.clone(), link, background });
            gap(&mut new, inner(1));
            new.push(Item::Close(ID));
            gap(&mut new, margin(1));
        } else {
            gap(&mut new, margin(3) + inner(3));
            new.push(Item::Text { text: part, style: s.clone(), link, background: bg });
            gap(&mut new, margin(1) + inner(1));
        }
    }
    if !after.is_empty() {
        new.push(Item::Text { text: after, style, link, background });
    }
    items.splice(at..=at, new);
}

fn is_combining(c: char) -> bool {
    matches!(c as u32, 0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F)
}

/// Punctuation that goes with a first letter: Unicode's open (Ps), close
/// (Pe), initial (Pi), final (Pf) and other (Po) punctuation.
fn is_letter_punctuation(c: char) -> bool {
    const RANGES: &[(u32, u32)] = &[
        (0x21, 0x23), (0x25, 0x2A), (0x2C, 0x2C), (0x2E, 0x2F), (0x3A, 0x3B), (0x3F, 0x40), (0x5B, 0x5D), (0x7B, 0x7B), (0x7D, 0x7D),
        (0xA1, 0xA1), (0xA7, 0xA7), (0xAB, 0xAB), (0xB6, 0xB7), (0xBB, 0xBB), (0xBF, 0xBF), (0x37E, 0x37E), (0x387, 0x387),
        (0x55A, 0x55F), (0x589, 0x589), (0x5C0, 0x5C0), (0x5C3, 0x5C3), (0x5C6, 0x5C6), (0x5F3, 0x5F4), (0x609, 0x60A),
        (0x60C, 0x60D), (0x61B, 0x61B), (0x61D, 0x61F), (0x66A, 0x66D), (0x6D4, 0x6D4), (0x700, 0x70D), (0x7F7, 0x7F9),
        (0x830, 0x83E), (0x85E, 0x85E), (0x964, 0x965), (0x970, 0x970), (0x9FD, 0x9FD), (0xA76, 0xA76), (0xAF0, 0xAF0),
        (0xC77, 0xC77), (0xC84, 0xC84), (0xDF4, 0xDF4), (0xE4F, 0xE4F), (0xE5A, 0xE5B), (0xF04, 0xF12), (0xF14, 0xF14),
        (0xF3A, 0xF3D), (0xF85, 0xF85), (0xFD0, 0xFD4), (0xFD9, 0xFDA), (0x104A, 0x104F), (0x10FB, 0x10FB), (0x1360, 0x1368),
        (0x166E, 0x166E), (0x169B, 0x169C), (0x16EB, 0x16ED), (0x1735, 0x1736), (0x17D4, 0x17D6), (0x17D8, 0x17DA),
        (0x1800, 0x1805), (0x1807, 0x180A), (0x1944, 0x1945), (0x1A1E, 0x1A1F), (0x1AA0, 0x1AA6), (0x1AA8, 0x1AAD),
        (0x1B5A, 0x1B60), (0x1B7D, 0x1B7E), (0x1BFC, 0x1BFF), (0x1C3B, 0x1C3F), (0x1C7E, 0x1C7F), (0x1CC0, 0x1CC7), (0x1CD3, 0x1CD3),
        (0x2016, 0x2027), (0x2030, 0x203E), (0x2041, 0x2043), (0x2045, 0x2051), (0x2053, 0x2053), (0x2055, 0x205E), (0x207D, 0x207E), (0x208D, 0x208E),
        (0x2308, 0x230B), (0x2329, 0x232A), (0x2768, 0x2775), (0x27C5, 0x27C6), (0x27E6, 0x27EF), (0x2983, 0x2998), (0x29D8, 0x29DB),
        (0x29FC, 0x29FD), (0x2CF9, 0x2CFC), (0x2CFE, 0x2CFF), (0x2D70, 0x2D70), (0x2E00, 0x2E16), (0x2E18, 0x2E19), (0x2E1B, 0x2E2E),
        (0x2E30, 0x2E39), (0x2E3C, 0x2E3F), (0x2E41, 0x2E4F), (0x2E52, 0x2E5D), (0x3001, 0x3003), (0x3008, 0x3011), (0x3014, 0x301B),
        (0x301D, 0x301F), (0x303D, 0x303D), (0x30FB, 0x30FB), (0xA4FE, 0xA4FF), (0xA60D, 0xA60F), (0xA673, 0xA673), (0xA67E, 0xA67E),
        (0xA6F2, 0xA6F7), (0xA874, 0xA877), (0xA8CE, 0xA8CF), (0xA8F8, 0xA8FA), (0xA8FC, 0xA8FC), (0xA92E, 0xA92F), (0xA95F, 0xA95F),
        (0xA9C1, 0xA9CD), (0xA9DE, 0xA9DF), (0xAA5C, 0xAA5F), (0xAADE, 0xAADF), (0xAAF0, 0xAAF1), (0xABEB, 0xABEB), (0xFD3E, 0xFD3F),
        (0xFE10, 0xFE19), (0xFE30, 0xFE30), (0xFE35, 0xFE4C), (0xFE50, 0xFE52), (0xFE54, 0xFE57), (0xFE59, 0xFE61), (0xFE68, 0xFE68),
        (0xFE6A, 0xFE6B), (0xFF01, 0xFF03), (0xFF05, 0xFF0A), (0xFF0C, 0xFF0C), (0xFF0E, 0xFF0F), (0xFF1A, 0xFF1B), (0xFF1F, 0xFF20),
        (0xFF3B, 0xFF3D), (0xFF5B, 0xFF5B), (0xFF5D, 0xFF5D), (0xFF5F, 0xFF65), (0x10100, 0x10102), (0x1039F, 0x1039F), (0x103D0, 0x103D0),
        (0x1056F, 0x1056F), (0x10857, 0x10857), (0x1091F, 0x1091F), (0x1093F, 0x1093F), (0x10A50, 0x10A58), (0x10A7F, 0x10A7F),
        (0x10AF0, 0x10AF6), (0x10B39, 0x10B3F), (0x10B99, 0x10B9C), (0x11047, 0x1104D), (0x110BB, 0x110BC), (0x110BE, 0x110C1),
        (0x11140, 0x11143), (0x11174, 0x11175), (0x111C5, 0x111C8), (0x111CD, 0x111CD), (0x111DB, 0x111DB), (0x111DD, 0x111DF),
        (0x11238, 0x1123D), (0x112A9, 0x112A9), (0x1144B, 0x1144F), (0x1145A, 0x1145B), (0x1145D, 0x1145D), (0x114C6, 0x114C6),
        (0x115C1, 0x115D7), (0x11641, 0x11643), (0x11660, 0x1166C), (0x1173C, 0x1173E), (0x12470, 0x12474), (0x16A6E, 0x16A6F),
        (0x16AF5, 0x16AF5), (0x16B37, 0x16B3B), (0x16B44, 0x16B44), (0x1BC9F, 0x1BC9F), (0x1DA87, 0x1DA8B), (0x1E95E, 0x1E95F),
    ];
    let c = c as u32;
    RANGES.iter().any(|&(lo, hi)| c >= lo && c <= hi)
}

/// Split a text node at active custom highlight boundaries (CSS Custom Highlight API 1),
/// layering each highlight segment's color, background, text-shadow, and text-decoration
/// over the originating text style.
fn push_highlighted_text(
    c: &mut Collector,
    text: &str,
    style: &Rc<ComputedStyle>,
    link: Option<NodeId>,
    background: Option<Color>,
    segs: &[slop_style::HighlightSegment],
) {
    let composite = |fg: Color, bg: Option<Color>| -> Color {
        match bg {
            None => fg,
            Some(_) if fg.a == 255 => fg,
            Some(b) if fg.a == 0 => b,
            Some(b) => {
                let fa = fg.a as f32 / 255.0;
                let ba = b.a as f32 / 255.0;
                let oa = fa + ba * (1.0 - fa);
                if oa <= 0.0 {
                    return Color::TRANSPARENT;
                }
                let ch = |fc: u8, bc: u8| (((fc as f32 * fa) + (bc as f32 * ba * (1.0 - fa))) / oa).round().clamp(0.0, 255.0) as u8;
                Color { r: ch(fg.r, b.r), g: ch(fg.g, b.g), b: ch(fg.b, b.b), a: (oa * 255.0).round().clamp(0.0, 255.0) as u8 }
            }
        }
    };
    let len = text.len();
    let mut pos = 0usize;
    for seg in segs {
        let start = seg.start.min(len);
        let end = seg.end.min(len);
        if start >= end || !text.is_char_boundary(start) || !text.is_char_boundary(end) {
            continue;
        }
        if start > pos {
            push_text(c, &text[pos..start], style, link, background);
        }
        let mut hs = (**style).clone();
        if let Some(col) = seg.color {
            hs.color = col;
        }
        if let Some(sh) = &seg.text_shadow {
            hs.text_shadow = sh.clone();
        }
        if seg.underline {
            hs.underline = true;
        }
        if seg.overline {
            hs.overline = true;
        }
        if seg.line_through {
            hs.line_through = true;
        }
        if let Some(dc) = seg.decoration_color {
            hs.decoration_color = Some(dc);
        }
        if seg.decoration_style != 0 {
            hs.decoration_style = seg.decoration_style;
        }
        if let Some(dt) = seg.decoration_thickness {
            hs.decoration_thickness = Some(dt);
        }
        if let Some(uo) = seg.underline_offset {
            hs.underline_offset = Some(uo);
        }
        let merged_bg = match seg.background {
            Some(hbg) => Some(composite(hbg, background)),
            None => background,
        };
        push_text(c, &text[start..end], &Rc::new(hs), link, merged_bg);
        pos = end;
    }
    if pos < len {
        push_text(c, &text[pos..], style, link, background);
    }
}

/// A text node's text as inline items. Under `font-variant: small-caps`
/// lowercase letters (all letters under all-small-caps) are drawn as
/// capitals at a smaller size, as browsers synthesize small capitals.
fn push_text(c: &mut Collector, text: &str, style: &Rc<ComputedStyle>, link: Option<NodeId>, background: Option<Color>) {
    if style.small_caps == 0 || style.text_transform == slop_style::TextTransform::Uppercase {
        c.inline.push(Item::Text { text: text.to_string(), style: style.clone(), link, background });
        return;
    }
    let small = |ch: char| ch.is_lowercase() || (style.small_caps == 2 && ch.is_uppercase());
    let mut reduced: Option<Rc<ComputedStyle>> = None;
    let mut run = String::new();
    let mut run_small = false;
    let mut flush = |run: &mut String, run_small: bool, c: &mut Collector| {
        if run.is_empty() {
            return;
        }
        let item_style = if run_small {
            reduced
                .get_or_insert_with(|| {
                    let mut s = (**style).clone();
                    s.font_size *= 0.7;
                    s.small_caps = 0;
                    Rc::new(s)
                })
                .clone()
        } else {
            style.clone()
        };
        let text = if run_small { run.to_uppercase() } else { std::mem::take(run) };
        run.clear();
        c.inline.push(Item::Text { text, style: item_style, link, background });
    };
    for ch in text.chars() {
        // Spaces go with what is around them.
        let is_small = if ch.is_whitespace() { run_small } else { small(ch) };
        if is_small != run_small && !run.is_empty() {
            flush(&mut run, run_small, c);
        }
        run_small = is_small;
        run.push(ch);
    }
    flush(&mut run, run_small, c);
}
