//! Structured DevTools inspection snapshots, live DOM/CSS mutation helpers,
//! and the thread-safe JS DebuggerHub bridging `ScriptHost` with the UI and CDP.

use slop_html::{Document, NodeData, NodeId};
use slop_layout::LayoutResult;
use slop_style::ComputedStyle;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

// ---------------------------------------------------------------------
// DOM Tree, Box Model & Computed Style Snapshots

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeKind {
    Document,
    Doctype,
    Element,
    Text,
    Comment,
    ShadowRoot,
    Fragment,
}

impl NodeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            NodeKind::Document => "document",
            NodeKind::Doctype => "doctype",
            NodeKind::Element => "element",
            NodeKind::Text => "text",
            NodeKind::Comment => "comment",
            NodeKind::ShadowRoot => "shadow",
            NodeKind::Fragment => "fragment",
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s {
            "document" => NodeKind::Document,
            "doctype" => NodeKind::Doctype,
            "element" => NodeKind::Element,
            "text" => NodeKind::Text,
            "comment" => NodeKind::Comment,
            "shadow" => NodeKind::ShadowRoot,
            _ => NodeKind::Fragment,
        }
    }
}

#[derive(Clone, Debug)]
pub struct DomTreeRow {
    pub node_id: usize,
    pub parent_id: Option<usize>,
    pub depth: u16,
    pub kind: NodeKind,
    pub tag: String,
    pub attrs: Vec<(String, String)>,
    pub text: String,
    pub child_count: usize,
    pub rect: Option<[f32; 4]>,
    pub is_fixed: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct BoxModel {
    /// top, right, bottom, left
    pub margin: [f32; 4],
    pub border: [f32; 4],
    pub padding: [f32; 4],
    /// border box [x, y, w, h] in viewport CSS pixels
    pub rect: [f32; 4],
    /// content box width & height
    pub content_w: f32,
    pub content_h: f32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StackingEntry {
    pub selector: String,
    pub z_index: String,
    pub reason: String,
    pub is_self: bool,
}

#[derive(Clone, Debug)]
pub struct ContrastInfo {
    pub fg: [u8; 4],
    pub bg: [u8; 4],
    pub ratio: f32,
    pub large_text: bool,
    pub pass_aa: bool,
    pub pass_aaa: bool,
    pub suggested_fg: Option<String>,
}

#[derive(Clone, Debug)]
pub struct LayoutOverlay {
    pub kind: String,
    pub container_rect: [f32; 4],
    pub is_fixed: bool,
    pub info: String,
    pub children: Vec<[f32; 4]>,
}

#[derive(Clone, Debug)]
pub struct NodeDetail {
    pub node_id: usize,
    pub tag: String,
    pub selector: String,
    pub attrs: Vec<(String, String)>,
    pub inline_style: String,
    pub inline_decls: Vec<(String, String)>,
    pub computed: Vec<(String, String)>,
    pub box_model: BoxModel,
    pub outer_html: String,
    pub inactive_css: Vec<(String, String)>,
    pub stacking: Vec<StackingEntry>,
    pub offset_parent: String,
    pub contrast: Option<ContrastInfo>,
    pub layout_overlay: Option<LayoutOverlay>,
}

#[derive(Clone, Debug)]
pub struct HitResult {
    pub node_id: usize,
    pub label: String,
    pub rect: [f32; 4],
    pub is_fixed: bool,
    pub box_model: BoxModel,
}

/// Curated list of CSS properties shown in the Computed tab and CDP CSS domain.
pub const COMPUTED_PROPS: &[&str] = &[
    "display",
    "position",
    "box-sizing",
    "width",
    "height",
    "min-width",
    "max-width",
    "min-height",
    "max-height",
    "color",
    "background-color",
    "opacity",
    "visibility",
    "font-family",
    "font-size",
    "font-weight",
    "font-style",
    "line-height",
    "text-align",
    "text-decoration-line",
    "text-transform",
    "white-space",
    "letter-spacing",
    "margin-top",
    "margin-right",
    "margin-bottom",
    "margin-left",
    "padding-top",
    "padding-right",
    "padding-bottom",
    "padding-left",
    "border-top-width",
    "border-right-width",
    "border-bottom-width",
    "border-left-width",
    "border-top-style",
    "border-right-style",
    "border-bottom-style",
    "border-left-style",
    "border-top-color",
    "border-right-color",
    "border-bottom-color",
    "border-left-color",
    "border-top-left-radius",
    "overflow-x",
    "overflow-y",
    "z-index",
    "float",
    "clear",
    "cursor",
    "pointer-events",
    "flex-direction",
    "flex-wrap",
    "justify-content",
    "align-items",
    "align-content",
    "align-self",
    "flex-grow",
    "flex-shrink",
    "flex-basis",
    "row-gap",
    "column-gap",
    "order",
    "grid-template-columns",
    "grid-template-rows",
    "transform",
    "filter",
    "isolation",
    "vertical-align",
    "transition-property",
    "animation-name",
    "top",
    "right",
    "bottom",
    "left",
];

fn clip_str(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}

pub fn element_selector(dom: &Document, node: NodeId) -> String {
    let Some(el) = dom.element(node) else {
        return format!("#{node}");
    };
    let mut s = el.name.clone();
    if let Some(id) = el.attr("id").filter(|v| !v.is_empty()) {
        s.push('#');
        s.push_str(id);
    }
    if let Some(cls) = el.attr("class") {
        for c in cls.split_whitespace().take(3) {
            s.push('.');
            s.push_str(c);
        }
    }
    s
}

fn layout_box_for_node(layout: &LayoutResult, node: NodeId, scroll_y: f32) -> Option<([f32; 4], bool)> {
    if let Some(b) = layout.fixed_boxes.iter().rfind(|b| b.node == node) {
        return Some(([b.x, b.y, b.w, b.h], true));
    }
    layout
        .boxes
        .iter()
        .rfind(|b| b.node == node)
        .map(|b| ([b.x, b.y - scroll_y, b.w, b.h], false))
}

fn box_model_for_node(layout: Option<&LayoutResult>, node: NodeId, scroll_y: f32) -> BoxModel {
    let mut bm = BoxModel::default();
    let Some(layout) = layout else { return bm };
    if let Some((rect, _)) = layout_box_for_node(layout, node, scroll_y) {
        bm.rect = rect;
    }
    if let Some(Some(st)) = layout.styles.as_ref().and_then(|s| s.get(node)) {
        bm.border = st.border_width;
        let ref_w = bm.rect[2].max(0.0);
        for i in 0..4 {
            bm.padding[i] = st.padding[i].resolve(ref_w).max(0.0);
            bm.margin[i] = match st.margin[i] {
                slop_style::Size::Len(ref l) => l.resolve(ref_w),
                _ => 0.0,
            };
        }
    }
    bm.content_w = (bm.rect[2] - bm.border[1] - bm.border[3] - bm.padding[1] - bm.padding[3]).max(0.0);
    bm.content_h = (bm.rect[3] - bm.border[0] - bm.border[2] - bm.padding[0] - bm.padding[2]).max(0.0);
    bm
}

/// Builds a flat pre-order DOM tree snapshot capped at `max_nodes` for responsive UI rendering.
pub fn build_dom_tree(dom: &Document, layout: Option<&LayoutResult>, scroll_y: f32, max_nodes: usize) -> Vec<DomTreeRow> {
    let mut box_map: HashMap<NodeId, ([f32; 4], bool)> = HashMap::new();
    if let Some(l) = layout {
        for b in &l.boxes {
            box_map.insert(b.node, ([b.x, b.y - scroll_y, b.w, b.h], false));
        }
        for b in &l.fixed_boxes {
            box_map.insert(b.node, ([b.x, b.y, b.w, b.h], true));
        }
    }

    let mut rows = Vec::with_capacity(dom.nodes.len().min(max_nodes));
    // (node_id, parent_id, depth, is_shadow)
    let mut stack: Vec<(NodeId, Option<usize>, u16, bool)> = vec![(Document::ROOT, None, 0, false)];
    while let Some((node, parent_id, depth, shadow)) = stack.pop() {
        if rows.len() >= max_nodes {
            break;
        }
        let Some(n) = dom.nodes.get(node) else { continue };
        let (kind, tag, attrs, text) = match &n.data {
            NodeData::Document => (NodeKind::Document, "#document".into(), Vec::new(), String::new()),
            NodeData::Doctype { name, .. } => (NodeKind::Doctype, format!("<!doctype {name}>"), Vec::new(), String::new()),
            NodeData::Element(e) => {
                let attrs = e
                    .attrs
                    .iter()
                    .take(12)
                    .map(|a| (a.name.clone(), clip_str(&a.value, 96)))
                    .collect();
                (NodeKind::Element, e.name.clone(), attrs, String::new())
            }
            NodeData::Text(t) => {
                let trimmed = t.trim();
                if trimmed.is_empty() {
                    // Skip pure whitespace text nodes to keep the Elements tree clean like Chrome.
                    continue;
                }
                (NodeKind::Text, "#text".into(), Vec::new(), clip_str(trimmed, 120))
            }
            NodeData::Comment(c) => (NodeKind::Comment, "#comment".into(), Vec::new(), clip_str(c.trim(), 80)),
            _ if shadow => (NodeKind::ShadowRoot, "#shadow-root".into(), Vec::new(), String::new()),
            _ => (NodeKind::Fragment, "#fragment".into(), Vec::new(), String::new()),
        };

        let mut visible_children = 0usize;
        for &ch in &n.children {
            if let Some(cn) = dom.nodes.get(ch) {
                if let NodeData::Text(t) = &cn.data {
                    if t.trim().is_empty() {
                        continue;
                    }
                }
                visible_children += 1;
            }
        }
        if n.shadow_root.is_some() {
            visible_children += 1;
        }
        if n.template_contents.is_some() {
            visible_children += 1;
        }

        let (rect, is_fixed) = match box_map.get(&node) {
            Some(&(r, f)) => (Some(r), f),
            None => (None, false),
        };

        rows.push(DomTreeRow {
            node_id: node,
            parent_id,
            depth,
            kind,
            tag,
            attrs,
            text,
            child_count: visible_children,
            rect,
            is_fixed,
        });

        for &child in n.children.iter().rev() {
            stack.push((child, Some(node), depth.saturating_add(1), false));
        }
        if let Some(contents) = n.template_contents {
            stack.push((contents, Some(node), depth.saturating_add(1), false));
        }
        if let Some(root) = n.shadow_root {
            stack.push((root, Some(node), depth.saturating_add(1), true));
        }
    }
    rows
}

pub fn parse_inline_decls(style: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for part in style.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((k, v)) = part.split_once(':') {
            let k = k.trim();
            let v = v.trim();
            if !k.is_empty() {
                out.push((k.to_string(), v.to_string()));
            }
        }
    }
    out
}

pub fn extract_computed_styles(style: &ComputedStyle) -> Vec<(String, String)> {
    let mut out = Vec::with_capacity(COMPUTED_PROPS.len());
    for &prop in COMPUTED_PROPS {
        if let Some(val) = slop_style::cssom::css_value(style, prop) {
            if !val.is_empty() {
                out.push((prop.to_string(), val));
            }
        }
    }
    out
}

pub fn build_node_detail(dom: &Document, layout: Option<&LayoutResult>, node: NodeId, scroll_y: f32) -> Option<NodeDetail> {
    let n = dom.nodes.get(node)?;
    let (tag, attrs, inline_style) = match &n.data {
        NodeData::Element(e) => {
            let attrs: Vec<(String, String)> = e.attrs.iter().map(|a| (a.name.clone(), a.value.clone())).collect();
            let inline = e.attr("style").unwrap_or("").to_string();
            (e.name.clone(), attrs, inline)
        }
        NodeData::Text(t) => ("#text".into(), Vec::new(), clip_str(t, 200)),
        NodeData::Comment(c) => ("#comment".into(), Vec::new(), clip_str(c, 200)),
        NodeData::Document => ("#document".into(), Vec::new(), String::new()),
        _ => ("#node".into(), Vec::new(), String::new()),
    };
    let inline_decls = if dom.element(node).is_some() {
        parse_inline_decls(&inline_style)
    } else {
        Vec::new()
    };
    let computed = layout
        .and_then(|l| l.styles.as_ref())
        .and_then(|s| s.get(node))
        .and_then(|o| o.as_ref())
        .map(|st| extract_computed_styles(st))
        .unwrap_or_default();
    let box_model = box_model_for_node(layout, node, scroll_y);
    let selector = element_selector(dom, node);
    let outer_html = if dom.element(node).is_some() {
        clip_str(&dom.outer_html(node), 4096)
    } else {
        String::new()
    };
    let parent_display = dom
        .nodes
        .get(node)
        .and_then(|n| n.parent)
        .and_then(|p| style_prop(layout, p, "display"))
        .unwrap_or_default();
    let inactive_css = analyze_inactive_css(&tag, &inline_decls, &computed, &parent_display);
    let (stacking, offset_parent) = analyze_stacking_and_offset(dom, layout, node);
    let contrast = analyze_contrast(dom, layout, node, &computed);
    let layout_overlay = build_layout_overlay(dom, layout, node, scroll_y, &computed);
    Some(NodeDetail {
        node_id: node,
        tag,
        selector,
        attrs,
        inline_style,
        inline_decls,
        computed,
        box_model,
        outer_html,
        inactive_css,
        stacking,
        offset_parent,
        contrast,
        layout_overlay,
    })
}

fn style_prop(layout: Option<&LayoutResult>, node: NodeId, prop: &str) -> Option<String> {
    let st = layout?.styles.as_ref()?.get(node)?.as_ref()?;
    slop_style::cssom::css_value(st, prop).filter(|v| !v.is_empty())
}

fn computed_get<'a>(computed: &'a [(String, String)], prop: &str) -> &'a str {
    computed
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(prop))
        .map(|(_, v)| v.as_str())
        .unwrap_or("")
}

/// Detects CSS properties that have no effect given the element's `display`/`position`
/// and its parent's `display` (Firefox-style Inactive CSS diagnostics).
pub fn analyze_inactive_css(
    tag: &str,
    inline_decls: &[(String, String)],
    computed: &[(String, String)],
    parent_display: &str,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let display = computed_get(computed, "display");
    let position = computed_get(computed, "position");
    let is_flex = matches!(display, "flex" | "inline-flex");
    let is_grid = matches!(display, "grid" | "inline-grid");
    let is_flex_or_grid = is_flex || is_grid;
    let parent_flex_or_grid = matches!(parent_display, "flex" | "inline-flex" | "grid" | "inline-grid");
    let is_inline = display == "inline";
    let is_replaced = matches!(
        tag.to_ascii_lowercase().as_str(),
        "img" | "svg" | "video" | "audio" | "canvas" | "iframe" | "input" | "button" | "select" | "textarea" | "object" | "embed"
    );

    let mut seen = std::collections::HashSet::new();
    let mut push = |prop: &str, msg: &str| {
        let key = prop.to_ascii_lowercase();
        if seen.insert(key) {
            out.push((prop.to_string(), msg.to_string()));
        }
    };

    // Check computed z-index on static non-flex/grid child
    let z = computed_get(computed, "z-index");
    if !z.is_empty() && z != "auto" && position == "static" && !parent_flex_or_grid {
        push("z-index", "z-index har ingen effekt på position: static (sätt position: relative/absolute/fixed eller gör föräldern till flex/grid).");
    }

    // Check inline declarations (explicit author intent)
    for (k, v) in inline_decls {
        let kl = k.to_ascii_lowercase();
        let vl = v.trim().to_ascii_lowercase();
        match kl.as_str() {
            "top" | "right" | "bottom" | "left" if position == "static" && vl != "auto" => {
                push(k, "Offset (top/right/bottom/left) har ingen effekt på position: static.");
            }
            "z-index" if position == "static" && !parent_flex_or_grid && vl != "auto" => {
                push(k, "z-index har ingen effekt på position: static (utom flex/grid-barn).");
            }
            "width" | "height" | "min-width" | "max-width" | "min-height" | "max-height"
                if is_inline && !is_replaced =>
            {
                push(k, "Bredd/höjd ignoreras på icke-ersatta display: inline-element — använd inline-block eller block.");
            }
            "margin-top" | "margin-bottom" if is_inline && !is_replaced => {
                push(k, "Vertikal margin ignoreras på display: inline — använd inline-block eller block.");
            }
            "overflow" | "overflow-x" | "overflow-y" if is_inline && !is_replaced => {
                push(k, "overflow har ingen effekt på display: inline.");
            }
            "justify-content" | "align-items" | "align-content" | "gap" | "row-gap" | "column-gap"
                if !is_flex_or_grid =>
            {
                push(k, "Kräver display: flex eller display: grid på elementet.");
            }
            "flex-direction" | "flex-wrap" | "flex-flow" if !is_flex => {
                push(k, "Kräver display: flex eller inline-flex på elementet.");
            }
            "grid-template-columns" | "grid-template-rows" | "grid-template-areas" | "grid-auto-flow"
                if !is_grid =>
            {
                push(k, "Kräver display: grid eller inline-grid på elementet.");
            }
            "flex" | "flex-grow" | "flex-shrink" | "flex-basis" | "order" | "align-self"
                if !parent_flex_or_grid =>
            {
                push(k, "Kräver att föräldraelementet har display: flex eller grid.");
            }
            "vertical-align" if matches!(display, "block" | "flex" | "grid" | "list-item") => {
                push(k, "vertical-align gäller bara inline-, inline-block- och table-cell-element.");
            }
            _ => {}
        }
    }

    // Also catch non-default computed flex/grid properties on non-flex/grid containers (from stylesheets)
    if !is_flex_or_grid {
        let jc = computed_get(computed, "justify-content");
        if !jc.is_empty() && !matches!(jc, "normal" | "flex-start" | "start") {
            push("justify-content", "Kräver display: flex eller display: grid på elementet.");
        }
        let ai = computed_get(computed, "align-items");
        if !ai.is_empty() && !matches!(ai, "normal" | "stretch") {
            push("align-items", "Kräver display: flex eller display: grid på elementet.");
        }
        for gp in ["row-gap", "column-gap"] {
            let g = computed_get(computed, gp);
            if !g.is_empty() && g != "normal" && g != "0px" && g != "0" {
                push(gp, "gap har ingen effekt utan display: flex, grid eller multi-column.");
            }
        }
    }
    out
}

fn stacking_reason(dom: &Document, layout: Option<&LayoutResult>, node: NodeId) -> Option<(String, String)> {
    let tag = dom.element(node)?.name.as_str();
    let z = style_prop(layout, node, "z-index").unwrap_or_else(|| "auto".into());
    if tag.eq_ignore_ascii_case("html") {
        return Some((z, "Rot-element (<html>)".into()));
    }
    let pos = style_prop(layout, node, "position").unwrap_or_else(|| "static".into());
    if matches!(pos.as_str(), "fixed" | "sticky") {
        return Some((z, format!("position: {pos}")));
    }
    if pos != "static" && z != "auto" {
        return Some((z.clone(), format!("position: {pos} + z-index: {z}")));
    }
    let parent_disp = dom
        .nodes
        .get(node)
        .and_then(|n| n.parent)
        .and_then(|p| style_prop(layout, p, "display"))
        .unwrap_or_default();
    if matches!(parent_disp.as_str(), "flex" | "inline-flex" | "grid" | "inline-grid") && z != "auto" {
        return Some((z.clone(), format!("flex/grid-barn + z-index: {z}")));
    }
    if let Some(op) = style_prop(layout, node, "opacity")
        && let Ok(v) = op.parse::<f32>()
        && v < 0.999
    {
        return Some((z, format!("opacity: {op}")));
    }
    if let Some(tr) = style_prop(layout, node, "transform")
        && tr != "none"
    {
        return Some((z, "transform != none".into()));
    }
    if let Some(fl) = style_prop(layout, node, "filter")
        && fl != "none"
    {
        return Some((z, "filter != none".into()));
    }
    if let Some(iso) = style_prop(layout, node, "isolation")
        && iso == "isolate"
    {
        return Some((z, "isolation: isolate".into()));
    }
    None
}

fn analyze_stacking_and_offset(dom: &Document, layout: Option<&LayoutResult>, node: NodeId) -> (Vec<StackingEntry>, String) {
    let mut chain = Vec::new();
    let mut offset_parent = String::new();
    let mut cur = Some(node);
    let mut guard = 0;
    while let Some(id) = cur {
        guard += 1;
        if guard > 128 {
            break;
        }
        if id != node && offset_parent.is_empty() && dom.element(id).is_some() {
            let pos = style_prop(layout, id, "position").unwrap_or_else(|| "static".into());
            let tag = dom.element(id).map(|e| e.name.as_str()).unwrap_or("");
            if pos != "static" || tag.eq_ignore_ascii_case("body") {
                offset_parent = element_selector(dom, id);
            }
        }
        if let Some((z_index, reason)) = stacking_reason(dom, layout, id) {
            chain.push(StackingEntry {
                selector: element_selector(dom, id),
                z_index,
                reason,
                is_self: id == node,
            });
        }
        cur = dom.nodes.get(id).and_then(|n| n.parent);
    }
    if offset_parent.is_empty() {
        offset_parent = "body".into();
    }
    (chain, offset_parent)
}

/// Parses `rgb(r, g, b)` or `rgba(r, g, b, a)` CSS strings produced by `css_value`.
pub fn parse_css_rgba(s: &str) -> Option<[u8; 4]> {
    let t = s.trim();
    let inner = t
        .strip_prefix("rgba(")
        .or_else(|| t.strip_prefix("rgb("))?
        .strip_suffix(')')?;
    let parts: Vec<&str> = inner.split([',', '/']).map(str::trim).filter(|p| !p.is_empty()).collect();
    if parts.len() < 3 {
        return None;
    }
    let r = parts[0].parse::<f32>().ok()?.round().clamp(0.0, 255.0) as u8;
    let g = parts[1].parse::<f32>().ok()?.round().clamp(0.0, 255.0) as u8;
    let b = parts[2].parse::<f32>().ok()?.round().clamp(0.0, 255.0) as u8;
    let a = if let Some(a_str) = parts.get(3) {
        let af = a_str.parse::<f32>().ok()?;
        (af * 255.0).round().clamp(0.0, 255.0) as u8
    } else {
        255
    };
    Some([r, g, b, a])
}

fn composite_over(fg: [u8; 4], bg: [u8; 4]) -> [u8; 4] {
    let a = fg[3] as f32 / 255.0;
    let inv = 1.0 - a;
    [
        (fg[0] as f32 * a + bg[0] as f32 * inv).round().clamp(0.0, 255.0) as u8,
        (fg[1] as f32 * a + bg[1] as f32 * inv).round().clamp(0.0, 255.0) as u8,
        (fg[2] as f32 * a + bg[2] as f32 * inv).round().clamp(0.0, 255.0) as u8,
        255,
    ]
}

fn rel_luminance(rgb: [u8; 4]) -> f32 {
    let lin = |c: u8| {
        let s = c as f32 / 255.0;
        if s <= 0.03928 { s / 12.92 } else { ((s + 0.055) / 1.055).powf(2.4) }
    };
    0.2126 * lin(rgb[0]) + 0.7152 * lin(rgb[1]) + 0.0722 * lin(rgb[2])
}

/// Computes the WCAG 2.1 contrast ratio (`1.0` to `21.0`) between `fg` and `bg`.
pub fn wcag_contrast_ratio(fg: [u8; 4], bg: [u8; 4]) -> f32 {
    let eff_fg = composite_over(fg, bg);
    let l1 = rel_luminance(eff_fg);
    let l2 = rel_luminance(bg);
    let (hi, lo) = if l1 > l2 { (l1, l2) } else { (l2, l1) };
    (hi + 0.05) / (lo + 0.05)
}

/// Finds the closest color toward white or black from `fg` that meets `target` contrast against `bg`.
pub fn suggest_accessible_fg(fg: [u8; 4], bg: [u8; 4], target: f32) -> Option<String> {
    let black = [0, 0, 0, 255];
    let white = [255, 255, 255, 255];
    let goal = if wcag_contrast_ratio(white, bg) >= wcag_contrast_ratio(black, bg) { white } else { black };
    if wcag_contrast_ratio(goal, bg) < target {
        return None;
    }
    let mut lo = 0.0f32;
    let mut hi = 1.0f32;
    let mut best = goal;
    for _ in 0..16 {
        let mid = (lo + hi) * 0.5;
        let cand = [
            (fg[0] as f32 + (goal[0] as f32 - fg[0] as f32) * mid).round().clamp(0.0, 255.0) as u8,
            (fg[1] as f32 + (goal[1] as f32 - fg[1] as f32) * mid).round().clamp(0.0, 255.0) as u8,
            (fg[2] as f32 + (goal[2] as f32 - fg[2] as f32) * mid).round().clamp(0.0, 255.0) as u8,
            255,
        ];
        if wcag_contrast_ratio(cand, bg) >= target {
            best = cand;
            hi = mid;
        } else {
            lo = mid;
        }
    }
    Some(format!("#{:02x}{:02x}{:02x}", best[0], best[1], best[2]))
}

fn analyze_contrast(dom: &Document, layout: Option<&LayoutResult>, node: NodeId, computed: &[(String, String)]) -> Option<ContrastInfo> {
    let fg = parse_css_rgba(computed_get(computed, "color"))?;
    // Walk up ancestors collecting background layers to composite over white page default.
    let mut layers: Vec<[u8; 4]> = Vec::new();
    let mut cur = Some(node);
    let mut guard = 0;
    while let Some(id) = cur {
        guard += 1;
        if guard > 64 {
            break;
        }
        if let Some(bg_s) = style_prop(layout, id, "background-color")
            && let Some(c) = parse_css_rgba(&bg_s)
            && c[3] > 0
        {
            layers.push(c);
            if c[3] == 255 {
                break;
            }
        }
        cur = dom.nodes.get(id).and_then(|n| n.parent);
    }
    let mut bg = [255u8, 255, 255, 255];
    for layer in layers.into_iter().rev() {
        bg = composite_over(layer, bg);
    }
    let fs_px = computed_get(computed, "font-size")
        .trim_end_matches("px")
        .parse::<f32>()
        .unwrap_or(16.0);
    let fw = computed_get(computed, "font-weight").parse::<u32>().unwrap_or(400);
    let large_text = fs_px >= 24.0 || (fs_px >= 18.66 && fw >= 700);
    let ratio = wcag_contrast_ratio(fg, bg);
    let aa_req = if large_text { 3.0 } else { 4.5 };
    let aaa_req = if large_text { 4.5 } else { 7.0 };
    let pass_aa = ratio >= aa_req;
    let pass_aaa = ratio >= aaa_req;
    let suggested_fg = if pass_aa { None } else { suggest_accessible_fg(fg, bg, aa_req) };
    Some(ContrastInfo {
        fg: composite_over(fg, bg),
        bg,
        ratio,
        large_text,
        pass_aa,
        pass_aaa,
        suggested_fg,
    })
}

fn build_layout_overlay(
    dom: &Document,
    layout: Option<&LayoutResult>,
    node: NodeId,
    scroll_y: f32,
    computed: &[(String, String)],
) -> Option<LayoutOverlay> {
    let layout = layout?;
    let disp = computed_get(computed, "display");
    let kind = match disp {
        "flex" | "inline-flex" => "flex",
        "grid" | "inline-grid" => "grid",
        _ => return None,
    };
    let mut container_rect = None;
    let mut is_fixed = false;
    for b in &layout.fixed_boxes {
        if b.node == node {
            container_rect = Some([b.x, b.y, b.w, b.h]);
            is_fixed = true;
            break;
        }
    }
    if container_rect.is_none() {
        for b in &layout.boxes {
            if b.node == node {
                container_rect = Some([b.x, b.y - scroll_y, b.w, b.h]);
                break;
            }
        }
    }
    let container_rect = container_rect?;
    let mut children = Vec::new();
    if let Some(n) = dom.nodes.get(node) {
        let child_set: std::collections::HashSet<NodeId> = n.children.iter().copied().collect();
        let src = if is_fixed { &layout.fixed_boxes } else { &layout.boxes };
        for b in src {
            if child_set.contains(&b.node) && dom.element(b.node).is_some() {
                let y = if is_fixed { b.y } else { b.y - scroll_y };
                children.push([b.x, y, b.w, b.h]);
                if children.len() >= 64 {
                    break;
                }
            }
        }
    }
    let mut parts = vec![disp.to_string()];
    if kind == "flex" {
        let dir = computed_get(computed, "flex-direction");
        if !dir.is_empty() {
            parts.push(dir.into());
        }
        let jc = computed_get(computed, "justify-content");
        if !jc.is_empty() && jc != "normal" {
            parts.push(format!("justify: {jc}"));
        }
        let ai = computed_get(computed, "align-items");
        if !ai.is_empty() && ai != "normal" {
            parts.push(format!("align: {ai}"));
        }
    } else {
        let cols = computed_get(computed, "grid-template-columns");
        if !cols.is_empty() && cols != "none" {
            parts.push(format!("cols: {}", clip_str(cols, 32)));
        }
    }
    let rg = computed_get(computed, "row-gap");
    let cg = computed_get(computed, "column-gap");
    if (!rg.is_empty() && rg != "normal" && rg != "0px") || (!cg.is_empty() && cg != "normal" && cg != "0px") {
        parts.push(format!("gap: {rg} / {cg}"));
    }
    Some(LayoutOverlay {
        kind: kind.into(),
        container_rect,
        is_fixed,
        info: parts.join(" · "),
        children,
    })
}

/// Hit-tests the deepest element at viewport CSS coordinates `(vx, vy)`.
pub fn hit_test_element(dom: &Document, layout: &LayoutResult, scroll_y: f32, vx: f32, vy: f32) -> Option<HitResult> {
    let doc_y = vy + scroll_y;
    let mut best: Option<(NodeId, [f32; 4], bool)> = None;
    for b in layout.fixed_boxes.iter().rev() {
        if vx >= b.x && vx <= b.x + b.w && vy >= b.y && vy <= b.y + b.h && dom.element(b.node).is_some() {
            best = Some((b.node, [b.x, b.y, b.w, b.h], true));
            break;
        }
    }
    if best.is_none() {
        for b in layout.boxes.iter().rev() {
            if vx >= b.x && vx <= b.x + b.w && doc_y >= b.y && doc_y <= b.y + b.h && dom.element(b.node).is_some() {
                best = Some((b.node, [b.x, b.y - scroll_y, b.w, b.h], false));
                break;
            }
        }
    }
    let (node_id, rect, is_fixed) = best?;
    let mut bm = box_model_for_node(Some(layout), node_id, scroll_y);
    bm.rect = rect;
    let label = element_selector(dom, node_id);
    Some(HitResult {
        node_id,
        label,
        rect,
        is_fixed,
        box_model: bm,
    })
}

/// Applies or updates a single CSS property in an element's inline `style` attribute.
/// If `value` is empty, removes that property from the inline style.
#[allow(dead_code)]
pub fn apply_inline_style_prop(dom: &mut Document, node: NodeId, prop: &str, value: &str) -> bool {
    let prop = prop.trim();
    if prop.is_empty() || dom.element(node).is_none() {
        return false;
    }
    let existing = dom
        .element(node)
        .and_then(|e| e.attr("style"))
        .unwrap_or("")
        .to_string();
    let mut decls = parse_inline_decls(&existing);
    let val = value.trim();
    let mut found = false;
    decls.retain_mut(|(k, v)| {
        if k.eq_ignore_ascii_case(prop) {
            found = true;
            if val.is_empty() {
                return false;
            }
            *v = val.to_string();
        }
        true
    });
    if !found && !val.is_empty() {
        decls.push((prop.to_string(), val.to_string()));
    }
    let new_style = decls
        .iter()
        .map(|(k, v)| format!("{k}: {v}"))
        .collect::<Vec<_>>()
        .join("; ");
    if new_style.is_empty() {
        dom.remove_attribute(node, "style");
    } else {
        dom.set_attribute(node, "style", &new_style);
    }
    true
}

/// Replaces the entire inline `style` attribute text on `node`.
pub fn apply_set_style(dom: &mut Document, node: NodeId, style_text: &str) -> bool {
    if dom.element(node).is_none() {
        return false;
    }
    if style_text.trim().is_empty() {
        dom.remove_attribute(node, "style");
    } else {
        dom.set_attribute(node, "style", style_text.trim());
    }
    true
}

pub fn apply_set_attr(dom: &mut Document, node: NodeId, name: &str, value: &str) -> bool {
    if dom.element(node).is_none() || name.trim().is_empty() {
        return false;
    }
    dom.set_attribute(node, name.trim(), value);
    true
}

pub fn apply_remove_node(dom: &mut Document, node: NodeId) -> bool {
    if node == Document::ROOT || dom.nodes.get(node).is_none() {
        return false;
    }
    dom.remove_child(node);
    true
}

// ---------------------------------------------------------------------
// Thread-safe JS DebuggerHub (Script thread <-> UI / Renderer / CDP)

#[derive(Clone, Debug)]
pub struct ScriptSnapshot {
    pub id: u32,
    pub url: String,
    pub source: String,
    pub line_count: u32,
}

#[derive(Clone, Debug)]
pub struct BreakpointEntry {
    pub id: u32,
    pub url: String,
    pub line: u32,
    pub condition: Option<String>,
    pub enabled: bool,
}

#[derive(Clone, Debug)]
pub struct PausedSnapshot {
    pub reason: String,
    pub frames: Vec<slop_js::CallFrameInfo>,
    pub locals: Vec<slop_js::LocalVar>,
}

#[derive(Clone, Debug)]
pub enum DebugPendingOp {
    Action(slop_js::DebugAction),
    EvalInFrame { frame: usize, expr: String },
}

#[derive(Default)]
struct HubInner {
    enabled: bool,
    scripts: Vec<ScriptSnapshot>,
    breakpoints: Vec<BreakpointEntry>,
    next_bp_id: u32,
    bp_dirty: bool,
    pause_on_exceptions: bool,
    paused: Option<PausedSnapshot>,
    pending: Option<DebugPendingOp>,
    eval_result: Option<(u64, String)>,
    eval_seq: u64,
    profiler_active: bool,
    profiler_report: String,
    shutdown: bool,
    /// Optional redraw notifier invoked whenever pause state or script list changes.
    on_change: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// Shared debugger state bridging a page's JS `Runtime` and the DevTools UI / CDP.
pub struct DebuggerHub {
    inner: Mutex<HubInner>,
    cv: Condvar,
    pause_flag: Arc<AtomicBool>,
}

impl Default for DebuggerHub {
    fn default() -> Self {
        Self::new()
    }
}

impl DebuggerHub {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HubInner {
                next_bp_id: 1,
                ..Default::default()
            }),
            cv: Condvar::new(),
            pause_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn set_on_change(&self, cb: Arc<dyn Fn() + Send + Sync>) {
        if let Ok(mut g) = self.inner.lock() {
            g.on_change = Some(cb);
        }
    }

    fn notify_ui(&self) {
        let cb = self.inner.lock().ok().and_then(|g| g.on_change.clone());
        if let Some(cb) = cb {
            cb();
        }
    }

    /// Attaches this hub to a `slop_js::Runtime` on the script thread.
    pub fn attach_to_runtime(self: &Arc<Self>, rt: &mut slop_js::Runtime) {
        let hub = Arc::clone(self);
        let rt_pause = rt.debug_pause_handle();
        // Keep pause_flag synced via check in sync_to_runtime; handler waits on condvar.
        let _ = rt_pause;
        rt.set_debug_handler(move |rt, ev| hub.on_pause(rt, ev));
        // Keep debugger disabled by default until user enables Sources/breakpoints/pause.
        rt.disable_debugger();
    }

    /// Syncs script list & pending breakpoint/enable flags between `Runtime` and `DebuggerHub`.
    /// Called at the end of script loads / turns on the script thread.
    pub fn sync_runtime(&self, rt: &mut slop_js::Runtime) {
        let (want_enabled, bp_dirty, bps, pause_exc, want_pause) = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let rt_scripts = rt.scripts();
            if rt_scripts.len() != g.scripts.len() {
                g.scripts = rt_scripts
                    .iter()
                    .map(|s| ScriptSnapshot {
                        id: s.id,
                        url: s.url.clone(),
                        source: s.source.clone(),
                        line_count: s.line_count,
                    })
                    .collect();
            }
            let dirty = g.bp_dirty;
            g.bp_dirty = false;
            (
                g.enabled || !g.breakpoints.is_empty() || g.pause_on_exceptions,
                dirty,
                if dirty { g.breakpoints.clone() } else { Vec::new() },
                g.pause_on_exceptions,
                self.pause_flag.swap(false, Ordering::Relaxed),
            )
        };

        if want_enabled || want_pause {
            if !rt.is_debugger_enabled() {
                rt.enable_debugger();
            }
            if want_pause {
                rt.request_pause();
            }
            rt.set_pause_on_exceptions(pause_exc);
            if bp_dirty {
                for old in rt.breakpoints() {
                    rt.remove_breakpoint(old.id);
                }
                for bp in bps {
                    if bp.enabled {
                        rt.set_breakpoint(&bp.url, bp.line, bp.condition);
                    }
                }
            }
        } else if rt.is_debugger_enabled() {
            rt.disable_debugger();
        }
    }

    /// Called synchronously on the JS thread when execution hits a breakpoint/step/debugger;.
    fn on_pause(&self, rt: &mut slop_js::Runtime, ev: slop_js::PauseEvent) -> slop_js::DebugAction {
        let reason_str = match &ev.reason {
            slop_js::PauseReason::Breakpoint(id) => format!("Breakpoint #{id}"),
            slop_js::PauseReason::DebuggerStatement => "debugger statement".into(),
            slop_js::PauseReason::Step => "Step".into(),
            slop_js::PauseReason::PauseRequest => "Paused".into(),
            slop_js::PauseReason::Exception(m) => format!("Exception: {m}"),
        };
        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            // Sync scripts right before pausing so Sources tab has the current script!
            let rt_scripts = rt.scripts();
            if rt_scripts.len() != g.scripts.len() {
                g.scripts = rt_scripts
                    .iter()
                    .map(|s| ScriptSnapshot {
                        id: s.id,
                        url: s.url.clone(),
                        source: s.source.clone(),
                        line_count: s.line_count,
                    })
                    .collect();
            }
            g.paused = Some(PausedSnapshot {
                reason: reason_str,
                frames: ev.frames,
                locals: ev.locals,
            });
            g.pending = None;
        }
        self.notify_ui();

        let action = loop {
            let op = {
                let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                while g.pending.is_none() && !g.shutdown {
                    g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
                }
                if g.shutdown {
                    break slop_js::DebugAction::Resume;
                }
                g.pending.take()
            };
            match op {
                Some(DebugPendingOp::Action(act)) => break act,
                Some(DebugPendingOp::EvalInFrame { frame, expr }) => {
                    let result = match rt.eval_in_frame(frame, &expr) {
                        Ok(v) => rt.to_string(&v),
                        Err(e) => format!("✖ {}: {}", e.name, e.message),
                    };
                    let locals = rt.frame_locals(frame);
                    let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    g.eval_seq += 1;
                    let seq = g.eval_seq;
                    g.eval_result = Some((seq, result));
                    if let Some(p) = &mut g.paused {
                        p.locals = locals;
                    }
                    self.cv.notify_all();
                    drop(g);
                    self.notify_ui();
                }
                None => {}
            }
        };

        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.paused = None;
            // Sync any breakpoint changes made while paused.
            if g.bp_dirty {
                g.bp_dirty = false;
                let bps = g.breakpoints.clone();
                let pause_exc = g.pause_on_exceptions;
                drop(g);
                rt.set_pause_on_exceptions(pause_exc);
                for old in rt.breakpoints() {
                    rt.remove_breakpoint(old.id);
                }
                for bp in bps {
                    if bp.enabled {
                        rt.set_breakpoint(&bp.url, bp.line, bp.condition);
                    }
                }
            }
        }
        self.notify_ui();
        action
    }

    pub fn set_enabled(&self, enabled: bool) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.enabled = enabled;
        g.bp_dirty = true;
        if !enabled && g.paused.is_some() {
            g.pending = Some(DebugPendingOp::Action(slop_js::DebugAction::Resume));
            self.cv.notify_all();
        }
    }

    pub fn toggle_breakpoint(&self, url: &str, line: u32, condition: Option<String>) -> (u32, bool) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = g.breakpoints.iter().position(|b| b.url == url && b.line == line) {
            let id = g.breakpoints[pos].id;
            g.breakpoints.remove(pos);
            g.bp_dirty = true;
            return (id, false);
        }
        let id = g.next_bp_id;
        g.next_bp_id += 1;
        g.enabled = true;
        g.breakpoints.push(BreakpointEntry {
            id,
            url: url.to_string(),
            line,
            condition,
            enabled: true,
        });
        g.bp_dirty = true;
        (id, true)
    }

    pub fn set_breakpoint(&self, url: &str, line: u32, condition: Option<String>) -> u32 {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = g.breakpoints.iter_mut().find(|b| b.url == url && b.line == line) {
            existing.condition = condition;
            existing.enabled = true;
            let id = existing.id;
            g.bp_dirty = true;
            return id;
        }
        let id = g.next_bp_id;
        g.next_bp_id += 1;
        g.enabled = true;
        g.breakpoints.push(BreakpointEntry {
            id,
            url: url.to_string(),
            line,
            condition,
            enabled: true,
        });
        g.bp_dirty = true;
        id
    }

    pub fn remove_breakpoint(&self, id: u32) -> bool {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let before = g.breakpoints.len();
        g.breakpoints.retain(|b| b.id != id);
        if g.breakpoints.len() != before {
            g.bp_dirty = true;
            true
        } else {
            false
        }
    }

    pub fn set_pause_on_exceptions(&self, on: bool) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.pause_on_exceptions = on;
        if on {
            g.enabled = true;
        }
        g.bp_dirty = true;
    }

    pub fn request_pause(&self) {
        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.enabled = true;
        }
        self.pause_flag.store(true, Ordering::Relaxed);
    }

    pub fn send_action(&self, action: slop_js::DebugAction) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.paused.is_some() {
            g.pending = Some(DebugPendingOp::Action(action));
            self.cv.notify_all();
        }
    }

    pub fn eval_while_paused(&self, frame: usize, expr: String) -> Option<String> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.paused.is_none() {
            return None;
        }
        let prev_seq = g.eval_seq;
        g.pending = Some(DebugPendingOp::EvalInFrame { frame, expr });
        self.cv.notify_all();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while g.eval_seq == prev_seq && g.paused.is_some() && !g.shutdown {
            let rem = deadline.saturating_duration_since(std::time::Instant::now());
            if rem.is_zero() {
                break;
            }
            let (guard, _) = self.cv.wait_timeout(g, rem).unwrap_or_else(|e| e.into_inner());
            g = guard;
        }
        g.eval_result.as_ref().filter(|(s, _)| *s > prev_seq).map(|(_, v)| v.clone())
    }

    pub fn shutdown(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.shutdown = true;
        g.pending = Some(DebugPendingOp::Action(slop_js::DebugAction::Resume));
        self.cv.notify_all();
    }

    pub fn scripts(&self) -> Vec<ScriptSnapshot> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).scripts.clone()
    }

    pub fn breakpoints(&self) -> Vec<BreakpointEntry> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).breakpoints.clone()
    }

    pub fn pause_on_exceptions(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).pause_on_exceptions
    }

    pub fn paused(&self) -> Option<PausedSnapshot> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).paused.clone()
    }

    pub fn set_profiler_state(&self, active: bool, report: Option<String>) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.profiler_active = active;
        if let Some(r) = report {
            g.profiler_report = r;
        }
    }

    pub fn profiler_state(&self) -> (bool, String) {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (g.profiler_active, g.profiler_report.clone())
    }
}

// ---------------------------------------------------------------------
// Compact JSON encoding & parsing (for out-of-process DebugInspect + CDP)

pub fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn dom_tree_to_json(rows: &[DomTreeRow]) -> String {
    let mut out = String::with_capacity(rows.len() * 96 + 16);
    out.push('[');
    for (i, r) in rows.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            "{{\"id\":{},\"p\":{},\"d\":{},\"k\":{},\"tag\":{},\"txt\":{},\"cc\":{},\"fx\":{},\"a\":[",
            r.node_id,
            r.parent_id.map_or_else(|| "null".to_string(), |p| p.to_string()),
            r.depth,
            json_str(r.kind.as_str()),
            json_str(&r.tag),
            json_str(&r.text),
            r.child_count,
            r.is_fixed,
        );
        for (j, (k, v)) in r.attrs.iter().enumerate() {
            if j > 0 {
                out.push(',');
            }
            let _ = write!(out, "[{},{}]", json_str(k), json_str(v));
        }
        out.push_str("],\"r\":");
        if let Some([x, y, w, h]) = r.rect {
            let _ = write!(out, "[{x:.1},{y:.1},{w:.1},{h:.1}]");
        } else {
            out.push_str("null");
        }
        out.push('}');
    }
    out.push(']');
    out
}

pub fn node_detail_to_json(d: &NodeDetail) -> String {
    let mut out = String::with_capacity(2048);
    let _ = write!(
        out,
        "{{\"id\":{},\"tag\":{},\"sel\":{},\"inline\":{},\"html\":{},\"bm\":{{\"m\":[{:.1},{:.1},{:.1},{:.1}],\"b\":[{:.1},{:.1},{:.1},{:.1}],\"p\":[{:.1},{:.1},{:.1},{:.1}],\"r\":[{:.1},{:.1},{:.1},{:.1}],\"cw\":{:.1},\"ch\":{:.1}}},\"attrs\":[",
        d.node_id,
        json_str(&d.tag),
        json_str(&d.selector),
        json_str(&d.inline_style),
        json_str(&d.outer_html),
        d.box_model.margin[0], d.box_model.margin[1], d.box_model.margin[2], d.box_model.margin[3],
        d.box_model.border[0], d.box_model.border[1], d.box_model.border[2], d.box_model.border[3],
        d.box_model.padding[0], d.box_model.padding[1], d.box_model.padding[2], d.box_model.padding[3],
        d.box_model.rect[0], d.box_model.rect[1], d.box_model.rect[2], d.box_model.rect[3],
        d.box_model.content_w, d.box_model.content_h,
    );
    for (i, (k, v)) in d.attrs.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "[{},{}]", json_str(k), json_str(v));
    }
    out.push_str("],\"computed\":[");
    for (i, (k, v)) in d.computed.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "[{},{}]", json_str(k), json_str(v));
    }
    out.push_str("],\"inactive\":[");
    for (i, (k, v)) in d.inactive_css.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "[{},{}]", json_str(k), json_str(v));
    }
    let _ = write!(out, "],\"op\":{},\"stack\":[", json_str(&d.offset_parent));
    for (i, st) in d.stacking.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            "{{\"s\":{},\"z\":{},\"r\":{},\"me\":{}}}",
            json_str(&st.selector),
            json_str(&st.z_index),
            json_str(&st.reason),
            st.is_self,
        );
    }
    out.push_str("],\"contrast\":");
    if let Some(c) = &d.contrast {
        let sug = c.suggested_fg.as_deref().map(json_str).unwrap_or_else(|| "null".into());
        let _ = write!(
            out,
            "{{\"fg\":[{},{},{},{}],\"bg\":[{},{},{},{}],\"r\":{:.2},\"lg\":{},\"aa\":{},\"aaa\":{},\"sug\":{}}}",
            c.fg[0], c.fg[1], c.fg[2], c.fg[3],
            c.bg[0], c.bg[1], c.bg[2], c.bg[3],
            c.ratio, c.large_text, c.pass_aa, c.pass_aaa, sug,
        );
    } else {
        out.push_str("null");
    }
    out.push_str(",\"lo\":");
    if let Some(lo) = &d.layout_overlay {
        let _ = write!(
            out,
            "{{\"k\":{},\"fx\":{},\"i\":{},\"r\":[{:.1},{:.1},{:.1},{:.1}],\"ch\":[",
            json_str(&lo.kind),
            lo.is_fixed,
            json_str(&lo.info),
            lo.container_rect[0], lo.container_rect[1], lo.container_rect[2], lo.container_rect[3],
        );
        for (i, ch) in lo.children.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let _ = write!(out, "[{:.1},{:.1},{:.1},{:.1}]", ch[0], ch[1], ch[2], ch[3]);
        }
        out.push_str("]}");
    } else {
        out.push_str("null");
    }
    out.push('}');
    out
}

pub fn hit_result_to_json(h: &HitResult) -> String {
    format!(
        "{{\"id\":{},\"label\":{},\"fx\":{},\"r\":[{:.1},{:.1},{:.1},{:.1}],\"m\":[{:.1},{:.1},{:.1},{:.1}],\"b\":[{:.1},{:.1},{:.1},{:.1}],\"p\":[{:.1},{:.1},{:.1},{:.1}],\"cw\":{:.1},\"ch\":{:.1}}}",
        h.node_id,
        json_str(&h.label),
        h.is_fixed,
        h.rect[0], h.rect[1], h.rect[2], h.rect[3],
        h.box_model.margin[0], h.box_model.margin[1], h.box_model.margin[2], h.box_model.margin[3],
        h.box_model.border[0], h.box_model.border[1], h.box_model.border[2], h.box_model.border[3],
        h.box_model.padding[0], h.box_model.padding[1], h.box_model.padding[2], h.box_model.padding[3],
        h.box_model.content_w, h.box_model.content_h,
    )
}

pub fn scripts_to_json(scripts: &[ScriptSnapshot]) -> String {
    let mut out = String::from("[");
    for (i, s) in scripts.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            "{{\"id\":{},\"url\":{},\"lines\":{},\"src\":{}}}",
            s.id,
            json_str(&s.url),
            s.line_count,
            json_str(&s.source),
        );
    }
    out.push(']');
    out
}

pub fn debugger_state_to_json(hub: &DebuggerHub) -> String {
    let bps = hub.breakpoints();
    let paused = hub.paused();
    let pause_exc = hub.pause_on_exceptions();
    let (prof_active, prof_report) = hub.profiler_state();
    let mut out = String::with_capacity(1024);
    let _ = write!(
        out,
        "{{\"pause_exc\":{},\"prof_active\":{},\"prof_report\":{},\"bps\":[",
        pause_exc,
        prof_active,
        json_str(&prof_report),
    );
    for (i, bp) in bps.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            "{{\"id\":{},\"url\":{},\"line\":{},\"enabled\":{}}}",
            bp.id,
            json_str(&bp.url),
            bp.line,
            bp.enabled,
        );
    }
    out.push_str("],\"paused\":");
    if let Some(p) = paused {
        let _ = write!(out, "{{\"reason\":{},\"frames\":[", json_str(&p.reason));
        for (i, f) in p.frames.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let _ = write!(
                out,
                "{{\"idx\":{},\"fn\":{},\"url\":{},\"line\":{},\"col\":{},\"sid\":{}}}",
                f.index,
                json_str(&f.function_name),
                json_str(&f.url),
                f.line,
                f.column,
                f.script_id.map_or_else(|| "null".to_string(), |id| id.to_string()),
            );
        }
        out.push_str("],\"locals\":[");
        for (i, v) in p.locals.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let _ = write!(
                out,
                "{{\"n\":{},\"v\":{},\"t\":{},\"s\":{}}}",
                json_str(&v.name),
                json_str(&v.value),
                json_str(&v.type_name),
                json_str(&v.scope),
            );
        }
        out.push_str("]}");
    } else {
        out.push_str("null");
    }
    out.push('}');
    out
}

// ---------------------------------------------------------------------
// Minimal zero-dependency JSON parser for decoding DebugInspect / CDP payloads

#[derive(Clone, Debug, PartialEq)]
pub enum JsonVal {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<JsonVal>),
    Obj(Vec<(String, JsonVal)>),
}

impl JsonVal {
    pub fn get(&self, key: &str) -> Option<&JsonVal> {
        match self {
            JsonVal::Obj(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            JsonVal::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            JsonVal::Num(n) => Some(*n),
            _ => None,
        }
    }
    pub fn as_u64(&self) -> Option<u64> {
        self.as_f64().filter(|n| *n >= 0.0).map(|n| n as u64)
    }
    pub fn as_usize(&self) -> Option<usize> {
        self.as_u64().map(|n| n as usize)
    }
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            JsonVal::Bool(b) => Some(*b),
            _ => None,
        }
    }
    pub fn as_arr(&self) -> Option<&[JsonVal]> {
        match self {
            JsonVal::Arr(a) => Some(a.as_slice()),
            _ => None,
        }
    }
}

pub fn parse_json(input: &str) -> Option<JsonVal> {
    let mut p = JsonParser { bytes: input.as_bytes(), pos: 0 };
    let v = p.value()?;
    Some(v)
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\r' | b'\n') {
            self.pos += 1;
        }
    }
    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }
    fn value(&mut self) -> Option<JsonVal> {
        match self.peek()? {
            b'n' => {
                if self.bytes.get(self.pos..self.pos + 4) == Some(b"null") {
                    self.pos += 4;
                    Some(JsonVal::Null)
                } else {
                    None
                }
            }
            b't' => {
                if self.bytes.get(self.pos..self.pos + 4) == Some(b"true") {
                    self.pos += 4;
                    Some(JsonVal::Bool(true))
                } else {
                    None
                }
            }
            b'f' => {
                if self.bytes.get(self.pos..self.pos + 5) == Some(b"false") {
                    self.pos += 5;
                    Some(JsonVal::Bool(false))
                } else {
                    None
                }
            }
            b'"' => self.string().map(JsonVal::Str),
            b'[' => self.array(),
            b'{' => self.object(),
            b'-' | b'0'..=b'9' => self.number(),
            _ => None,
        }
    }
    fn string(&mut self) -> Option<String> {
        self.skip_ws();
        if self.bytes.get(self.pos) != Some(&b'"') {
            return None;
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            match b {
                b'"' => return Some(out),
                b'\\' => {
                    let esc = *self.bytes.get(self.pos)?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'u' => {
                            let hex = std::str::from_utf8(self.bytes.get(self.pos..self.pos + 4)?).ok()?;
                            self.pos += 4;
                            let code = u32::from_str_radix(hex, 16).ok()?;
                            if let Some(ch) = char::from_u32(code) {
                                out.push(ch);
                            }
                        }
                        _ => out.push(esc as char),
                    }
                }
                _ if b < 0x80 => out.push(b as char),
                _ => {
                    // UTF-8 multi-byte sequence
                    let start = self.pos - 1;
                    let len = if b & 0xE0 == 0xC0 {
                        2
                    } else if b & 0xF0 == 0xE0 {
                        3
                    } else {
                        4
                    };
                    let end = (start + len).min(self.bytes.len());
                    if let Ok(s) = std::str::from_utf8(&self.bytes[start..end]) {
                        out.push_str(s);
                    }
                    self.pos = end;
                }
            }
        }
        None
    }
    fn number(&mut self) -> Option<JsonVal> {
        self.skip_ws();
        let start = self.pos;
        if self.bytes.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        while self.pos < self.bytes.len() && matches!(self.bytes[self.pos], b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-') {
            self.pos += 1;
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos]).ok()?;
        s.parse::<f64>().ok().map(JsonVal::Num)
    }
    fn array(&mut self) -> Option<JsonVal> {
        self.pos += 1;
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Some(JsonVal::Arr(items));
        }
        loop {
            items.push(self.value()?);
            match self.peek()? {
                b',' => self.pos += 1,
                b']' => {
                    self.pos += 1;
                    return Some(JsonVal::Arr(items));
                }
                _ => return None,
            }
        }
    }
    fn object(&mut self) -> Option<JsonVal> {
        self.pos += 1;
        let mut entries = Vec::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Some(JsonVal::Obj(entries));
        }
        loop {
            let k = self.string()?;
            if self.peek() != Some(b':') {
                return None;
            }
            self.pos += 1;
            let v = self.value()?;
            entries.push((k, v));
            match self.peek()? {
                b',' => self.pos += 1,
                b'}' => {
                    self.pos += 1;
                    return Some(JsonVal::Obj(entries));
                }
                _ => return None,
            }
        }
    }
}

pub fn dom_tree_from_json(s: &str) -> Option<Vec<DomTreeRow>> {
    let arr = parse_json(s)?.as_arr()?.to_vec();
    let mut rows = Vec::with_capacity(arr.len());
    for item in arr {
        let node_id = item.get("id")?.as_usize()?;
        let parent_id = item.get("p").and_then(|v| v.as_usize());
        let depth = item.get("d")?.as_u64()? as u16;
        let kind = NodeKind::from_str(item.get("k")?.as_str()?);
        let tag = item.get("tag")?.as_str()?.to_string();
        let text = item.get("txt").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let child_count = item.get("cc").and_then(|v| v.as_usize()).unwrap_or(0);
        let is_fixed = item.get("fx").and_then(|v| v.as_bool()).unwrap_or(false);
        let mut attrs = Vec::new();
        if let Some(aa) = item.get("a").and_then(|v| v.as_arr()) {
            for pair in aa {
                if let Some(p) = pair.as_arr() {
                    if let (Some(k), Some(v)) = (p.first().and_then(|x| x.as_str()), p.get(1).and_then(|x| x.as_str())) {
                        attrs.push((k.to_string(), v.to_string()));
                    }
                }
            }
        }
        let rect = item.get("r").and_then(|v| v.as_arr()).and_then(|r| {
            if r.len() == 4 {
                Some([r[0].as_f64()? as f32, r[1].as_f64()? as f32, r[2].as_f64()? as f32, r[3].as_f64()? as f32])
            } else {
                None
            }
        });
        rows.push(DomTreeRow {
            node_id,
            parent_id,
            depth,
            kind,
            tag,
            attrs,
            text,
            child_count,
            rect,
            is_fixed,
        });
    }
    Some(rows)
}

pub fn node_detail_from_json(s: &str) -> Option<NodeDetail> {
    let obj = parse_json(s)?;
    let node_id = obj.get("id")?.as_usize()?;
    let tag = obj.get("tag")?.as_str()?.to_string();
    let selector = obj.get("sel")?.as_str()?.to_string();
    let inline_style = obj.get("inline").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let outer_html = obj.get("html").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let inline_decls = parse_inline_decls(&inline_style);
    let mut attrs = Vec::new();
    if let Some(aa) = obj.get("attrs").and_then(|v| v.as_arr()) {
        for pair in aa {
            if let Some(p) = pair.as_arr() {
                if let (Some(k), Some(v)) = (p.first().and_then(|x| x.as_str()), p.get(1).and_then(|x| x.as_str())) {
                    attrs.push((k.to_string(), v.to_string()));
                }
            }
        }
    }
    let mut computed = Vec::new();
    if let Some(cc) = obj.get("computed").and_then(|v| v.as_arr()) {
        for pair in cc {
            if let Some(p) = pair.as_arr() {
                if let (Some(k), Some(v)) = (p.first().and_then(|x| x.as_str()), p.get(1).and_then(|x| x.as_str())) {
                    computed.push((k.to_string(), v.to_string()));
                }
            }
        }
    }
    let mut bm = BoxModel::default();
    if let Some(b) = obj.get("bm") {
        let arr4 = |k: &str| -> [f32; 4] {
            b.get(k)
                .and_then(|v| v.as_arr())
                .filter(|a| a.len() == 4)
                .map(|a| [
                    a[0].as_f64().unwrap_or(0.0) as f32,
                    a[1].as_f64().unwrap_or(0.0) as f32,
                    a[2].as_f64().unwrap_or(0.0) as f32,
                    a[3].as_f64().unwrap_or(0.0) as f32,
                ])
                .unwrap_or([0.0; 4])
        };
        bm.margin = arr4("m");
        bm.border = arr4("b");
        bm.padding = arr4("p");
        bm.rect = arr4("r");
        bm.content_w = b.get("cw").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
        bm.content_h = b.get("ch").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
    }
    let mut inactive_css = Vec::new();
    if let Some(ii) = obj.get("inactive").and_then(|v| v.as_arr()) {
        for pair in ii {
            if let Some(p) = pair.as_arr()
                && let (Some(k), Some(v)) = (p.first().and_then(|x| x.as_str()), p.get(1).and_then(|x| x.as_str()))
            {
                inactive_css.push((k.to_string(), v.to_string()));
            }
        }
    }
    let offset_parent = obj.get("op").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let mut stacking = Vec::new();
    if let Some(ss) = obj.get("stack").and_then(|v| v.as_arr()) {
        for item in ss {
            if let (Some(sel), Some(z), Some(r)) = (
                item.get("s").and_then(|v| v.as_str()),
                item.get("z").and_then(|v| v.as_str()),
                item.get("r").and_then(|v| v.as_str()),
            ) {
                stacking.push(StackingEntry {
                    selector: sel.to_string(),
                    z_index: z.to_string(),
                    reason: r.to_string(),
                    is_self: item.get("me").and_then(|v| v.as_bool()).unwrap_or(false),
                });
            }
        }
    }
    let contrast = obj.get("contrast").and_then(|c| {
        let u8x4 = |k: &str| -> Option<[u8; 4]> {
            let a = c.get(k)?.as_arr()?;
            if a.len() != 4 {
                return None;
            }
            Some([
                a[0].as_u64()? as u8,
                a[1].as_u64()? as u8,
                a[2].as_u64()? as u8,
                a[3].as_u64()? as u8,
            ])
        };
        Some(ContrastInfo {
            fg: u8x4("fg")?,
            bg: u8x4("bg")?,
            ratio: c.get("r")?.as_f64()? as f32,
            large_text: c.get("lg").and_then(|v| v.as_bool()).unwrap_or(false),
            pass_aa: c.get("aa").and_then(|v| v.as_bool()).unwrap_or(false),
            pass_aaa: c.get("aaa").and_then(|v| v.as_bool()).unwrap_or(false),
            suggested_fg: c.get("sug").and_then(|v| v.as_str()).map(str::to_string),
        })
    });
    let layout_overlay = obj.get("lo").and_then(|lo| {
        let arr4 = |v: &JsonVal| -> Option<[f32; 4]> {
            let a = v.as_arr()?;
            if a.len() != 4 {
                return None;
            }
            Some([
                a[0].as_f64()? as f32,
                a[1].as_f64()? as f32,
                a[2].as_f64()? as f32,
                a[3].as_f64()? as f32,
            ])
        };
        let container_rect = arr4(lo.get("r")?)?;
        let mut children = Vec::new();
        if let Some(ch) = lo.get("ch").and_then(|v| v.as_arr()) {
            for item in ch {
                if let Some(r) = arr4(item) {
                    children.push(r);
                }
            }
        }
        Some(LayoutOverlay {
            kind: lo.get("k")?.as_str()?.to_string(),
            container_rect,
            is_fixed: lo.get("fx").and_then(|v| v.as_bool()).unwrap_or(false),
            info: lo.get("i").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            children,
        })
    });
    Some(NodeDetail {
        node_id,
        tag,
        selector,
        attrs,
        inline_style,
        inline_decls,
        computed,
        box_model: bm,
        outer_html,
        inactive_css,
        stacking,
        offset_parent,
        contrast,
        layout_overlay,
    })
}

pub fn hit_result_from_json(s: &str) -> Option<HitResult> {
    let obj = parse_json(s)?;
    let node_id = obj.get("id")?.as_usize()?;
    let label = obj.get("label")?.as_str()?.to_string();
    let is_fixed = obj.get("fx").and_then(|v| v.as_bool()).unwrap_or(false);
    let arr4 = |k: &str| -> [f32; 4] {
        obj.get(k)
            .and_then(|v| v.as_arr())
            .filter(|a| a.len() == 4)
            .map(|a| [
                a[0].as_f64().unwrap_or(0.0) as f32,
                a[1].as_f64().unwrap_or(0.0) as f32,
                a[2].as_f64().unwrap_or(0.0) as f32,
                a[3].as_f64().unwrap_or(0.0) as f32,
            ])
            .unwrap_or([0.0; 4])
    };
    let rect = arr4("r");
    let bm = BoxModel {
        margin: arr4("m"),
        border: arr4("b"),
        padding: arr4("p"),
        rect,
        content_w: obj.get("cw").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32,
        content_h: obj.get("ch").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32,
    };
    Some(HitResult {
        node_id,
        label,
        rect,
        is_fixed,
        box_model: bm,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dom_tree_and_node_detail_roundtrip() {
        let doc = slop_html::parse("<!doctype html><html><body><div id=\"app\" class=\"box main\" style=\"color: red; padding: 8px\">Hello</div></body></html>");
        let rows = build_dom_tree(&doc, None, 0.0, 200);
        assert!(rows.iter().any(|r| r.tag == "div" && r.attrs.iter().any(|(k, v)| k == "id" && v == "app")));
        let json = dom_tree_to_json(&rows);
        let decoded = dom_tree_from_json(&json).unwrap();
        assert_eq!(decoded.len(), rows.len());

        let div_id = rows.iter().find(|r| r.tag == "div").unwrap().node_id;
        let detail = build_node_detail(&doc, None, div_id, 0.0).unwrap();
        assert_eq!(detail.selector, "div#app.box.main");
        assert_eq!(detail.inline_decls.len(), 2);
        let djson = node_detail_to_json(&detail);
        let d2 = node_detail_from_json(&djson).unwrap();
        assert_eq!(d2.selector, detail.selector);
        assert_eq!(d2.inline_decls, detail.inline_decls);
    }

    #[test]
    fn inline_style_mutation_updates_and_removes() {
        let mut doc = slop_html::parse("<div id=\"x\" style=\"color: red; margin: 4px\"></div>");
        let div_id = doc.nodes.iter().position(|n| matches!(&n.data, NodeData::Element(e) if e.name == "div")).unwrap();
        assert!(apply_inline_style_prop(&mut doc, div_id, "color", "blue"));
        assert!(apply_inline_style_prop(&mut doc, div_id, "padding", "10px"));
        let st = doc.element(div_id).unwrap().attr("style").unwrap();
        assert!(st.contains("color: blue"));
        assert!(st.contains("padding: 10px"));
        assert!(apply_inline_style_prop(&mut doc, div_id, "margin", ""));
        let st2 = doc.element(div_id).unwrap().attr("style").unwrap();
        assert!(!st2.contains("margin"));
    }

    #[test]
    fn inactive_css_and_wcag_contrast_diagnostics() {
        let computed = vec![
            ("display".into(), "inline".into()),
            ("position".into(), "static".into()),
            ("z-index".into(), "999".into()),
        ];
        let inline = vec![
            ("width".into(), "200px".into()),
            ("align-items".into(), "center".into()),
            ("top".into(), "10px".into()),
        ];
        let inactive = analyze_inactive_css("span", &inline, &computed, "block");
        let props: Vec<&str> = inactive.iter().map(|(k, _)| k.as_str()).collect();
        assert!(props.contains(&"z-index"));
        assert!(props.contains(&"width"));
        assert!(props.contains(&"align-items"));
        assert!(props.contains(&"top"));

        // Black on white = 21:1
        let r_bw = wcag_contrast_ratio([0, 0, 0, 255], [255, 255, 255, 255]);
        assert!((r_bw - 21.0).abs() < 0.05, "expected 21:1, got {r_bw}");
        // Light gray on white fails AA; suggestion must meet >= 4.5:1
        let light = [180, 180, 180, 255];
        let white = [255, 255, 255, 255];
        assert!(wcag_contrast_ratio(light, white) < 4.5);
        let sug = suggest_accessible_fg(light, white, 4.5).expect("suggested color");
        assert!(sug.starts_with('#') && sug.len() == 7);
        let sr = u8::from_str_radix(&sug[1..3], 16).unwrap();
        let sg = u8::from_str_radix(&sug[3..5], 16).unwrap();
        let sb = u8::from_str_radix(&sug[5..7], 16).unwrap();
        assert!(wcag_contrast_ratio([sr, sg, sb, 255], white) >= 4.5);
    }
}
