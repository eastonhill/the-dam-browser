//! Cross-platform accessibility tree for SlopBrowse (HTML-AAM / ARIA 1.2 +
//! browser chrome).
//!
//! Used by the native Windows UI Automation provider (`uia_win.rs`), the
//! out-of-process renderer IPC snapshot (`slop_ipc::A11ySnapshotNode`), and the
//! `GET /a11y` debug endpoint.

use crate::chrome::Rect;
use crate::forms;
use slop_html::{Document, NodeData, NodeId};
use slop_layout::LayoutResult;
use std::collections::{HashMap, HashSet};

/// Stable node IDs for the window's top-level chrome controls.
pub const ID_WINDOW: u64 = 1;
pub const ID_TABLIST: u64 = 2;
pub const ID_TOOLBAR: u64 = 3;
pub const ID_BACK: u64 = 4;
pub const ID_FORWARD: u64 = 5;
pub const ID_RELOAD: u64 = 6;
pub const ID_ADDRESS: u64 = 7;
pub const ID_BOOKMARK: u64 = 8;
pub const ID_MENU: u64 = 9;
pub const ID_NEW_TAB: u64 = 10;
pub const ID_DOCUMENT: u64 = 11;
pub const ID_DIALOG: u64 = 12;
pub const ID_TAB_BASE: u64 = 100;
pub const ID_DOM_BASE: u64 = 1000;

/// Cap on semantic DOM nodes exported per page so huge documents stay fast.
pub const MAX_A11Y_DOM_NODES: usize = 2000;

/// Hard broker-side cap on untrusted IPC `A11yTreeUpdated` snapshots from renderers.
pub const MAX_IPC_A11Y_NODES: usize = 16_384;
/// Hard broker-side cap on `title`, `name`, `value`, and `description` strings.
pub const MAX_IPC_A11Y_STR_CHARS: usize = 1024;
/// Maximum allowed parent-chain depth to prevent stack overflow in COM/UIA tree walks.
const MAX_IPC_A11Y_DEPTH: usize = 512;

/// Validate and bound an untrusted `RendererToBrowser::A11yTreeUpdated` snapshot
/// before it reaches the browser accessibility tree or Windows UIA COM provider:
/// - caps total nodes to [`MAX_IPC_A11Y_NODES`] (16,384) and deduplicates `dom_node` IDs
/// - truncates `title`, `name`, `value`, and `description` to [`MAX_IPC_A11Y_STR_CHARS`] (1,024 chars)
/// - replaces non-finite geometry values with `0.0`
/// - breaks self-loops, cyclic `parent_dom_node` chains, dangling parents, and excessive depth
pub fn sanitize_ipc_a11y_snapshot(
    title: String,
    focus_node: Option<u64>,
    mut nodes: Vec<slop_ipc::A11ySnapshotNode>,
) -> (String, Option<u64>, Vec<slop_ipc::A11ySnapshotNode>) {
    let safe_title = truncate_str(title, MAX_IPC_A11Y_STR_CHARS);
    if nodes.len() > MAX_IPC_A11Y_NODES {
        nodes.truncate(MAX_IPC_A11Y_NODES);
    }

    // Deduplicate `dom_node` IDs and bound strings & floats.
    let mut seen: HashSet<u64> = HashSet::with_capacity(nodes.len());
    let mut deduped: Vec<slop_ipc::A11ySnapshotNode> = Vec::with_capacity(nodes.len());
    for mut n in nodes {
        if !seen.insert(n.dom_node) {
            continue;
        }
        n.name = truncate_str(n.name, MAX_IPC_A11Y_STR_CHARS);
        n.value = truncate_str(n.value, MAX_IPC_A11Y_STR_CHARS);
        n.description = truncate_str(n.description, MAX_IPC_A11Y_STR_CHARS);
        if !n.x.is_finite() { n.x = 0.0; }
        if !n.y.is_finite() { n.y = 0.0; }
        if !n.w.is_finite() || n.w < 0.0 { n.w = 0.0; }
        if !n.h.is_finite() || n.h < 0.0 { n.h = 0.0; }
        if n.parent_dom_node == Some(n.dom_node) {
            n.parent_dom_node = None;
        }
        deduped.push(n);
    }

    // Build index map `dom_node -> idx` so we can detect and break any cycle
    // or dangling parent pointer in O(N).
    let id_to_idx: HashMap<u64, usize> = deduped.iter().enumerate().map(|(i, n)| (n.dom_node, i)).collect();
    // 0 = unvisited, 1 = on current path, 2 = verified acyclic.
    let mut state: Vec<u8> = vec![0; deduped.len()];
    for start in 0..deduped.len() {
        if state[start] == 2 {
            continue;
        }
        let mut path: Vec<usize> = Vec::new();
        let mut cur = start;
        loop {
            state[cur] = 1;
            path.push(cur);
            let Some(p_id) = deduped[cur].parent_dom_node else {
                break;
            };
            let Some(&p_idx) = id_to_idx.get(&p_id) else {
                // Dangling parent reference -> re-parent directly to document root.
                deduped[cur].parent_dom_node = None;
                break;
            };
            if state[p_idx] == 1 || path.len() >= MAX_IPC_A11Y_DEPTH {
                // Cycle or excessive depth detected -> sever edge cleanly.
                deduped[cur].parent_dom_node = None;
                break;
            }
            if state[p_idx] == 2 {
                break;
            }
            cur = p_idx;
        }
        for idx in path {
            state[idx] = 2;
        }
    }

    let safe_focus = focus_node.filter(|id| id_to_idx.contains_key(id));
    (safe_title, safe_focus, deduped)
}

/// Semantic role for an accessibility node (HTML-AAM + chrome).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum A11yRole {
    Window = 0,
    Toolbar = 1,
    TabList = 2,
    Tab = 3,
    Document = 4,
    Heading = 5,
    Link = 6,
    Button = 7,
    TextField = 8,
    SearchBox = 9,
    CheckBox = 10,
    RadioButton = 11,
    ComboBox = 12,
    ListBox = 13,
    OptionItem = 14,
    Slider = 15,
    SpinButton = 16,
    List = 17,
    ListItem = 18,
    Image = 19,
    Paragraph = 20,
    Text = 21,
    Landmark = 22,
    Group = 23,
    Dialog = 24,
    Alert = 25,
    Table = 26,
    Row = 27,
    Cell = 28,
    Separator = 29,
}

impl A11yRole {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Window,
            1 => Self::Toolbar,
            2 => Self::TabList,
            3 => Self::Tab,
            4 => Self::Document,
            5 => Self::Heading,
            6 => Self::Link,
            7 => Self::Button,
            8 => Self::TextField,
            9 => Self::SearchBox,
            10 => Self::CheckBox,
            11 => Self::RadioButton,
            12 => Self::ComboBox,
            13 => Self::ListBox,
            14 => Self::OptionItem,
            15 => Self::Slider,
            16 => Self::SpinButton,
            17 => Self::List,
            18 => Self::ListItem,
            19 => Self::Image,
            20 => Self::Paragraph,
            21 => Self::Text,
            22 => Self::Landmark,
            23 => Self::Group,
            24 => Self::Dialog,
            25 => Self::Alert,
            26 => Self::Table,
            27 => Self::Row,
            28 => Self::Cell,
            29 => Self::Separator,
            _ => Self::Group,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Window => "window",
            Self::Toolbar => "toolbar",
            Self::TabList => "tablist",
            Self::Tab => "tab",
            Self::Document => "document",
            Self::Heading => "heading",
            Self::Link => "link",
            Self::Button => "button",
            Self::TextField => "textbox",
            Self::SearchBox => "searchbox",
            Self::CheckBox => "checkbox",
            Self::RadioButton => "radio",
            Self::ComboBox => "combobox",
            Self::ListBox => "listbox",
            Self::OptionItem => "option",
            Self::Slider => "slider",
            Self::SpinButton => "spinbutton",
            Self::List => "list",
            Self::ListItem => "listitem",
            Self::Image => "img",
            Self::Paragraph => "paragraph",
            Self::Text => "text",
            Self::Landmark => "region",
            Self::Group => "group",
            Self::Dialog => "dialog",
            Self::Alert => "alert",
            Self::Table => "table",
            Self::Row => "row",
            Self::Cell => "cell",
            Self::Separator => "separator",
        }
    }

    pub fn supports_invoke(self) -> bool {
        matches!(self, Self::Button | Self::Link | Self::Tab | Self::OptionItem)
    }

    pub fn supports_value(self) -> bool {
        matches!(self, Self::TextField | Self::SearchBox | Self::ComboBox | Self::Slider | Self::SpinButton)
    }

    pub fn supports_toggle(self) -> bool {
        matches!(self, Self::CheckBox | Self::RadioButton)
    }
}

/// Action requested by an assistive technology (screen reader / UIA client).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum A11yAction {
    Invoke,
    Focus,
    SetValue(String),
    Toggle,
}

/// One node in the composed window accessibility tree.
#[derive(Clone, Debug)]
pub struct A11yNode {
    pub id: u64,
    pub parent: Option<u64>,
    pub children: Vec<u64>,
    pub role: A11yRole,
    pub name: String,
    pub value: String,
    pub description: String,
    /// Bounding rectangle `[x, y, width, height]` in physical window pixels.
    pub bounds: [f32; 4],
    /// Heading level `1..=6` when `role == A11yRole::Heading`.
    pub heading_level: u8,
    pub focused: bool,
    pub disabled: bool,
    pub checked: Option<bool>,
    pub selected: bool,
    pub is_password: bool,
    pub is_keyboard_focusable: bool,
    /// Original DOM `NodeId` when this node comes from the active web page.
    pub dom_node: Option<u64>,
}

impl A11yNode {
    fn new(id: u64, parent: Option<u64>, role: A11yRole, name: impl Into<String>) -> Self {
        Self {
            id,
            parent,
            children: Vec::new(),
            role,
            name: name.into(),
            value: String::new(),
            description: String::new(),
            bounds: [0.0; 4],
            heading_level: 0,
            focused: false,
            disabled: false,
            checked: None,
            selected: false,
            is_password: false,
            is_keyboard_focusable: false,
            dom_node: None,
        }
    }
}

/// Complete accessibility tree for a SlopBrowse window (chrome + active document).
#[derive(Clone, Debug, Default)]
pub struct A11yTree {
    pub root: u64,
    pub focus: u64,
    pub nodes: Vec<A11yNode>,
    index: HashMap<u64, usize>,
}

impl A11yTree {
    pub fn get(&self, id: u64) -> Option<&A11yNode> {
        self.index.get(&id).and_then(|&i| self.nodes.get(i))
    }

    pub fn node_at_point(&self, x: f32, y: f32) -> u64 {
        let mut best = self.root;
        let mut best_area = f32::INFINITY;
        for n in &self.nodes {
            if n.id == self.root {
                continue;
            }
            let [bx, by, bw, bh] = n.bounds;
            if bw > 0.0 && bh > 0.0 && x >= bx && x < bx + bw && y >= by && y < by + bh {
                let area = bw * bh;
                if area <= best_area {
                    best_area = area;
                    best = n.id;
                }
            }
        }
        best
    }

    fn rebuild_index(&mut self) {
        self.index.clear();
        for (i, n) in self.nodes.iter().enumerate() {
            self.index.insert(n.id, i);
        }
    }

    /// Serialize the tree as redacted JSON for `GET /a11y`.
    pub fn to_json(&self) -> String {
        use crate::diag::json;
        use std::fmt::Write;
        let mut out = format!("{{\"root\":{},\"focus\":{},\"count\":{},\"nodes\":[", self.root, self.focus, self.nodes.len());
        for (i, n) in self.nodes.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let _ = write!(
                out,
                "{{\"id\":{},\"parent\":{},\"role\":{},\"name\":{},\"value\":{},\"bounds\":[{:.1},{:.1},{:.1},{:.1}],\"heading_level\":{},\"focused\":{},\"disabled\":{},\"is_password\":{}",
                n.id,
                n.parent.map_or_else(|| "null".to_string(), |p| p.to_string()),
                json(n.role.as_str()),
                json(&n.name),
                json(&n.value),
                n.bounds[0],
                n.bounds[1],
                n.bounds[2],
                n.bounds[3],
                n.heading_level,
                n.focused,
                n.disabled,
                n.is_password,
            );
            if let Some(c) = n.checked {
                let _ = write!(out, ",\"checked\":{c}");
            }
            if n.selected {
                out.push_str(",\"selected\":true");
            }
            if let Some(dn) = n.dom_node {
                let _ = write!(out, ",\"dom_node\":{dn}");
            }
            out.push_str(",\"children\":[");
            for (j, ch) in n.children.iter().enumerate() {
                if j > 0 {
                    out.push(',');
                }
                let _ = write!(out, "{ch}");
            }
            out.push_str("]}");
        }
        out.push_str("]}\n");
        out
    }
}

/// Page accessibility snapshot produced by either an in-process document or an
/// out-of-process renderer (`slop_ipc::A11ySnapshotNode`).
#[derive(Clone, Debug, Default)]
pub struct A11yDocumentSnapshot {
    pub title: String,
    pub focus_dom_node: Option<u64>,
    pub nodes: Vec<slop_ipc::A11ySnapshotNode>,
}

/// Snapshot of browser chrome state used to compose the full window tree.
pub struct ChromeA11yInfo<'a> {
    pub window_title: &'a str,
    pub window_size: (f32, f32),
    pub toolbar_bottom: f32,
    pub tabs: &'a [(usize, String, Rect, bool)],
    pub new_tab_rect: Rect,
    pub back_rect: Rect,
    pub can_back: bool,
    pub forward_rect: Rect,
    pub can_forward: bool,
    pub reload_rect: Rect,
    pub loading: bool,
    pub address: &'a str,
    pub address_rect: Rect,
    pub editing_address: bool,
    pub bookmark_rect: Option<Rect>,
    pub bookmarked: bool,
    pub menu_rect: Rect,
    pub active_dialog: Option<(String, String)>,
}

fn rect_arr(r: Rect) -> [f32; 4] {
    [r.x, r.y, r.w, r.h]
}

/// Compose the full window accessibility tree from chrome geometry and the
/// active page's [`A11yDocumentSnapshot`].
pub fn compose_window_tree(chrome: &ChromeA11yInfo<'_>, doc: Option<&A11yDocumentSnapshot>) -> A11yTree {
    let mut nodes: Vec<A11yNode> = Vec::with_capacity(32 + doc.map_or(0, |d| d.nodes.len()));
    let mut focus_id = ID_DOCUMENT;

    // 0. Root Window
    let mut win = A11yNode::new(ID_WINDOW, None, A11yRole::Window, chrome.window_title);
    win.bounds = [0.0, 0.0, chrome.window_size.0, chrome.window_size.1];
    win.children.push(ID_TABLIST);
    win.children.push(ID_TOOLBAR);
    if chrome.active_dialog.is_some() {
        win.children.push(ID_DIALOG);
    }
    win.children.push(ID_DOCUMENT);
    nodes.push(win);

    // 1. TabList + Tabs
    let mut tablist = A11yNode::new(ID_TABLIST, Some(ID_WINDOW), A11yRole::TabList, "Flikar");
    tablist.bounds = [0.0, 0.0, chrome.window_size.0, chrome.toolbar_bottom * 0.5];
    for &(idx, ref title, rect, active) in chrome.tabs {
        let id = ID_TAB_BASE + idx as u64;
        tablist.children.push(id);
        let mut tab = A11yNode::new(id, Some(ID_TABLIST), A11yRole::Tab, title.as_str());
        tab.bounds = rect_arr(rect);
        tab.selected = active;
        tab.is_keyboard_focusable = true;
        nodes.push(tab);
    }
    tablist.children.push(ID_NEW_TAB);
    let mut new_tab = A11yNode::new(ID_NEW_TAB, Some(ID_TABLIST), A11yRole::Button, "Ny flik");
    new_tab.bounds = rect_arr(chrome.new_tab_rect);
    new_tab.is_keyboard_focusable = true;
    nodes.push(new_tab);
    nodes.push(tablist);

    // 2. Toolbar
    let mut toolbar = A11yNode::new(ID_TOOLBAR, Some(ID_WINDOW), A11yRole::Toolbar, "Verktygsfält");
    toolbar.bounds = [0.0, chrome.toolbar_bottom * 0.5, chrome.window_size.0, chrome.toolbar_bottom * 0.5];
    toolbar.children.extend([ID_BACK, ID_FORWARD, ID_RELOAD, ID_ADDRESS]);
    if chrome.bookmark_rect.is_some() {
        toolbar.children.push(ID_BOOKMARK);
    }
    toolbar.children.push(ID_MENU);

    let mut back = A11yNode::new(ID_BACK, Some(ID_TOOLBAR), A11yRole::Button, "Bakåt");
    back.bounds = rect_arr(chrome.back_rect);
    back.disabled = !chrome.can_back;
    back.is_keyboard_focusable = true;
    nodes.push(back);

    let mut forward = A11yNode::new(ID_FORWARD, Some(ID_TOOLBAR), A11yRole::Button, "Framåt");
    forward.bounds = rect_arr(chrome.forward_rect);
    forward.disabled = !chrome.can_forward;
    forward.is_keyboard_focusable = true;
    nodes.push(forward);

    let mut reload = A11yNode::new(
        ID_RELOAD,
        Some(ID_TOOLBAR),
        A11yRole::Button,
        if chrome.loading { "Stoppa" } else { "Läs in igen" },
    );
    reload.bounds = rect_arr(chrome.reload_rect);
    reload.is_keyboard_focusable = true;
    nodes.push(reload);

    let mut addr = A11yNode::new(ID_ADDRESS, Some(ID_TOOLBAR), A11yRole::TextField, "Adressfält");
    addr.value = chrome.address.to_string();
    addr.bounds = rect_arr(chrome.address_rect);
    addr.focused = chrome.editing_address;
    addr.is_keyboard_focusable = true;
    if chrome.editing_address {
        focus_id = ID_ADDRESS;
    }
    nodes.push(addr);

    if let Some(rect) = chrome.bookmark_rect {
        let mut bm = A11yNode::new(
            ID_BOOKMARK,
            Some(ID_TOOLBAR),
            A11yRole::Button,
            if chrome.bookmarked { "Ta bort bokmärke" } else { "Bokmärk sidan" },
        );
        bm.bounds = rect_arr(rect);
        bm.is_keyboard_focusable = true;
        nodes.push(bm);
    }

    let mut menu = A11yNode::new(ID_MENU, Some(ID_TOOLBAR), A11yRole::Button, "Meny");
    menu.bounds = rect_arr(chrome.menu_rect);
    menu.is_keyboard_focusable = true;
    nodes.push(menu);
    nodes.push(toolbar);

    // 3. Optional modal browser/JS dialog
    if let Some((title, msg)) = &chrome.active_dialog {
        let mut dlg = A11yNode::new(ID_DIALOG, Some(ID_WINDOW), A11yRole::Dialog, title.as_str());
        dlg.description = msg.clone();
        dlg.bounds = [
            chrome.window_size.0 * 0.25,
            chrome.window_size.1 * 0.3,
            chrome.window_size.0 * 0.5,
            chrome.window_size.1 * 0.3,
        ];
        dlg.focused = true;
        dlg.is_keyboard_focusable = true;
        focus_id = ID_DIALOG;
        nodes.push(dlg);
    }

    // 4. Document root + DOM semantic nodes
    let doc_title = doc.map(|d| d.title.as_str()).filter(|t| !t.is_empty()).unwrap_or(chrome.window_title);
    let mut doc_node = A11yNode::new(ID_DOCUMENT, Some(ID_WINDOW), A11yRole::Document, doc_title);
    doc_node.bounds = [0.0, chrome.toolbar_bottom, chrome.window_size.0, (chrome.window_size.1 - chrome.toolbar_bottom).max(0.0)];
    doc_node.is_keyboard_focusable = true;

    if let Some(snap) = doc {
        let mut valid_ids: HashSet<u64> = HashSet::with_capacity(snap.nodes.len() + 1);
        valid_ids.insert(ID_DOCUMENT);
        for sn in &snap.nodes {
            valid_ids.insert(ID_DOM_BASE + sn.dom_node);
        }
        let mut children_map: HashMap<u64, Vec<u64>> = HashMap::new();
        for sn in &snap.nodes {
            let id = ID_DOM_BASE + sn.dom_node;
            let parent_id = sn
                .parent_dom_node
                .map(|p| ID_DOM_BASE + p)
                .filter(|pid| valid_ids.contains(pid))
                .unwrap_or(ID_DOCUMENT);
            children_map.entry(parent_id).or_default().push(id);
        }
        if let Some(root_kids) = children_map.remove(&ID_DOCUMENT) {
            doc_node.children = root_kids;
        }
        let mut doc_children_nodes = Vec::with_capacity(snap.nodes.len());
        for sn in &snap.nodes {
            let id = ID_DOM_BASE + sn.dom_node;
            let parent_id = sn
                .parent_dom_node
                .map(|p| ID_DOM_BASE + p)
                .filter(|pid| valid_ids.contains(pid))
                .unwrap_or(ID_DOCUMENT);
            let role = A11yRole::from_u8(sn.role);
            let mut node = A11yNode::new(id, Some(parent_id), role, sn.name.clone());
            node.value = sn.value.clone();
            node.description = sn.description.clone();
            node.bounds = [sn.x, sn.y + chrome.toolbar_bottom, sn.w, sn.h];
            node.heading_level = sn.heading_level;
            node.disabled = (sn.flags & slop_ipc::A11Y_FLAG_DISABLED) != 0;
            node.is_password = (sn.flags & slop_ipc::A11Y_FLAG_PASSWORD) != 0;
            node.selected = (sn.flags & slop_ipc::A11Y_FLAG_SELECTED) != 0;
            node.is_keyboard_focusable = (sn.flags & slop_ipc::A11Y_FLAG_FOCUSABLE) != 0;
            if (sn.flags & slop_ipc::A11Y_FLAG_CHECKABLE) != 0 {
                node.checked = Some((sn.flags & slop_ipc::A11Y_FLAG_CHECKED) != 0);
            }
            node.dom_node = Some(sn.dom_node);
            let is_focused = !chrome.editing_address
                && chrome.active_dialog.is_none()
                && snap.focus_dom_node == Some(sn.dom_node);
            node.focused = is_focused;
            if is_focused {
                focus_id = id;
            }
            if let Some(kids) = children_map.remove(&id) {
                node.children = kids;
            }
            doc_children_nodes.push(node);
        }
        doc_node.focused = focus_id == ID_DOCUMENT;
        nodes.push(doc_node);
        nodes.extend(doc_children_nodes);
    } else {
        doc_node.focused = focus_id == ID_DOCUMENT;
        nodes.push(doc_node);
    }

    let mut tree = A11yTree {
        root: ID_WINDOW,
        focus: focus_id,
        nodes,
        index: HashMap::new(),
    };
    tree.rebuild_index();
    tree
}

fn clean_ws(s: &str) -> String {
    let mut out = String::new();
    let mut first = true;
    for w in s.split_whitespace() {
        if !first {
            out.push(' ');
        }
        first = false;
        out.push_str(w);
    }
    out
}

fn truncate_str(s: String, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s;
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn is_hidden_element(dom: &Document, node: NodeId) -> bool {
    let Some(el) = dom.element(node) else { return false };
    let tag = el.name.as_str();
    if matches!(tag, "head" | "script" | "style" | "noscript" | "template" | "meta" | "link" | "title") {
        return true;
    }
    if el.attr("hidden").is_some() {
        return true;
    }
    if el.attr("aria-hidden").is_some_and(|v| v.trim().eq_ignore_ascii_case("true")) {
        return true;
    }
    if tag == "input" && el.attr("type").is_some_and(|t| t.trim().eq_ignore_ascii_case("hidden")) {
        return true;
    }
    false
}

fn collect_text(dom: &Document, root: NodeId, depth: usize, out: &mut String) {
    if depth > 24 || out.len() > 2048 {
        return;
    }
    for &child in dom.children(root) {
        match &dom.nodes[child].data {
            NodeData::Text(t) => {
                if !out.is_empty() && !out.ends_with(' ') && !t.starts_with(char::is_whitespace) {
                    out.push(' ');
                }
                out.push_str(t);
            }
            NodeData::Element(el) => {
                if is_hidden_element(dom, child) {
                    continue;
                }
                if el.name == "img" {
                    if let Some(alt) = el.attr("alt") {
                        let a = alt.trim();
                        if !a.is_empty() {
                            if !out.is_empty() {
                                out.push(' ');
                            }
                            out.push_str(a);
                        }
                    }
                    continue;
                }
                collect_text(dom, child, depth + 1, out);
            }
            _ => {}
        }
    }
}

fn text_of(dom: &Document, node: NodeId) -> String {
    let mut s = String::new();
    collect_text(dom, node, 0, &mut s);
    clean_ws(&s)
}

fn find_label_for(dom: &Document, id: &str, labels_by_for: &HashMap<String, Vec<NodeId>>) -> Option<String> {
    let list = labels_by_for.get(id)?;
    let mut parts = Vec::new();
    for &lbl in list {
        let t = text_of(dom, lbl);
        if !t.is_empty() {
            parts.push(t);
        }
    }
    let joined = clean_ws(&parts.join(" "));
    (!joined.is_empty()).then_some(joined)
}

fn find_ancestor_label(dom: &Document, node: NodeId) -> Option<String> {
    let mut cur = dom.parent(node);
    while let Some(p) = cur {
        if dom.element(p).is_some_and(|e| e.is_html("label")) {
            let t = text_of(dom, p);
            if !t.is_empty() {
                return Some(t);
            }
        }
        cur = dom.parent(p);
    }
    None
}

fn compute_name(
    dom: &Document,
    node: NodeId,
    role: A11yRole,
    by_id: &HashMap<String, NodeId>,
    labels_by_for: &HashMap<String, Vec<NodeId>>,
) -> String {
    let Some(el) = dom.element(node) else { return String::new() };
    // 1. aria-labelledby
    if let Some(ids) = el.attr("aria-labelledby") {
        let mut parts = Vec::new();
        for id in ids.split_whitespace() {
            if let Some(&target) = by_id.get(id) {
                let t = dom
                    .attribute(target, "aria-label")
                    .map(clean_ws)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| text_of(dom, target));
                if !t.is_empty() {
                    parts.push(t);
                }
            }
        }
        let joined = clean_ws(&parts.join(" "));
        if !joined.is_empty() {
            return truncate_str(joined, 300);
        }
    }
    // 2. aria-label
    if let Some(label) = el.attr("aria-label") {
        let cleaned = clean_ws(label);
        if !cleaned.is_empty() {
            return truncate_str(cleaned, 300);
        }
    }
    // 3. Host-language labels
    let tag = el.name.as_str();
    if tag == "img" {
        return truncate_str(clean_ws(el.attr("alt").unwrap_or("")), 300);
    }
    if tag == "input" {
        let ty = el.attr("type").unwrap_or("text").trim().to_ascii_lowercase();
        if matches!(ty.as_str(), "button" | "submit" | "reset") {
            let v = clean_ws(el.attr("value").unwrap_or(""));
            if !v.is_empty() {
                return truncate_str(v, 200);
            }
            return match ty.as_str() {
                "submit" => "Skicka".into(),
                "reset" => "Återställ".into(),
                _ => String::new(),
            };
        }
        if ty == "image" {
            let a = clean_ws(el.attr("alt").or_else(|| el.attr("value")).unwrap_or("Skicka"));
            return truncate_str(a, 200);
        }
    }
    if matches!(tag, "input" | "textarea" | "select") {
        if let Some(id) = el.attr("id").filter(|s| !s.is_empty())
            && let Some(lbl) = find_label_for(dom, id, labels_by_for)
        {
            return truncate_str(lbl, 300);
        }
        if let Some(lbl) = find_ancestor_label(dom, node) {
            return truncate_str(lbl, 300);
        }
        if let Some(ph) = el.attr("placeholder") {
            let cleaned = clean_ws(ph);
            if !cleaned.is_empty() {
                return truncate_str(cleaned, 200);
            }
        }
    }
    // 4. Content for name-from-content roles
    if matches!(
        role,
        A11yRole::Heading
            | A11yRole::Link
            | A11yRole::Button
            | A11yRole::Tab
            | A11yRole::OptionItem
            | A11yRole::Paragraph
            | A11yRole::Text
            | A11yRole::ListItem
            | A11yRole::Cell
            | A11yRole::Alert
    ) {
        let t = text_of(dom, node);
        if !t.is_empty() {
            return truncate_str(t, 400);
        }
    }
    // 5. Fallback: title attribute
    if let Some(t) = el.attr("title") {
        let cleaned = clean_ws(t);
        if !cleaned.is_empty() {
            return truncate_str(cleaned, 200);
        }
    }
    String::new()
}

fn classify_element(dom: &Document, node: NodeId) -> Option<(A11yRole, u8)> {
    let el = dom.element(node)?;
    if let Some(given) = el.attr("role").and_then(|r| r.split_whitespace().next()) {
        let r = match given.to_ascii_lowercase().as_str() {
            "none" | "presentation" => return None,
            "heading" => {
                let lvl = el.attr("aria-level").and_then(|v| v.trim().parse::<u8>().ok()).unwrap_or(2).clamp(1, 6);
                return Some((A11yRole::Heading, lvl));
            }
            "link" => Some(A11yRole::Link),
            "button" => Some(A11yRole::Button),
            "textbox" => Some(A11yRole::TextField),
            "searchbox" => Some(A11yRole::SearchBox),
            "checkbox" | "switch" => Some(A11yRole::CheckBox),
            "radio" => Some(A11yRole::RadioButton),
            "combobox" => Some(A11yRole::ComboBox),
            "listbox" => Some(A11yRole::ListBox),
            "option" => Some(A11yRole::OptionItem),
            "slider" => Some(A11yRole::Slider),
            "spinbutton" => Some(A11yRole::SpinButton),
            "tablist" => Some(A11yRole::TabList),
            "tab" => Some(A11yRole::Tab),
            "list" => Some(A11yRole::List),
            "listitem" => Some(A11yRole::ListItem),
            "img" => Some(A11yRole::Image),
            "navigation" | "main" | "banner" | "contentinfo" | "complementary" | "search" | "region" => Some(A11yRole::Landmark),
            "dialog" | "alertdialog" => Some(A11yRole::Dialog),
            "alert" | "status" => Some(A11yRole::Alert),
            "table" | "grid" => Some(A11yRole::Table),
            "row" => Some(A11yRole::Row),
            "cell" | "gridcell" | "columnheader" | "rowheader" => Some(A11yRole::Cell),
            "separator" => Some(A11yRole::Separator),
            _ => None,
        };
        if let Some(role) = r {
            return Some((role, 0));
        }
    }
    match el.name.as_str() {
        "h1" => Some((A11yRole::Heading, 1)),
        "h2" => Some((A11yRole::Heading, 2)),
        "h3" => Some((A11yRole::Heading, 3)),
        "h4" => Some((A11yRole::Heading, 4)),
        "h5" => Some((A11yRole::Heading, 5)),
        "h6" => Some((A11yRole::Heading, 6)),
        "a" | "area" if el.attr("href").is_some() => Some((A11yRole::Link, 0)),
        "button" | "summary" => Some((A11yRole::Button, 0)),
        "textarea" => Some((A11yRole::TextField, 0)),
        "select" => {
            let multiple = el.attr("multiple").is_some();
            let size = el.attr("size").and_then(|s| s.parse::<u32>().ok()).unwrap_or(1);
            Some((if multiple || size > 1 { A11yRole::ListBox } else { A11yRole::ComboBox }, 0))
        }
        "input" => {
            let ty = el.attr("type").unwrap_or("text").trim().to_ascii_lowercase();
            match ty.as_str() {
                "hidden" => None,
                "button" | "submit" | "reset" | "image" => Some((A11yRole::Button, 0)),
                "checkbox" => Some((A11yRole::CheckBox, 0)),
                "radio" => Some((A11yRole::RadioButton, 0)),
                "search" => Some((A11yRole::SearchBox, 0)),
                "range" => Some((A11yRole::Slider, 0)),
                "number" => Some((A11yRole::SpinButton, 0)),
                _ => Some((A11yRole::TextField, 0)),
            }
        }
        "img" => {
            let alt = el.attr("alt").unwrap_or("");
            if alt.trim().is_empty() && el.attr("aria-label").is_none() {
                None
            } else {
                Some((A11yRole::Image, 0))
            }
        }
        "nav" | "main" | "aside" => Some((A11yRole::Landmark, 0)),
        "header" | "footer" | "section" if el.attr("aria-label").is_some() || el.attr("aria-labelledby").is_some() => {
            Some((A11yRole::Landmark, 0))
        }
        "ul" | "ol" => Some((A11yRole::List, 0)),
        "li" => Some((A11yRole::ListItem, 0)),
        "p" | "blockquote" | "figcaption" => Some((A11yRole::Paragraph, 0)),
        "dialog" if el.attr("open").is_some() => Some((A11yRole::Dialog, 0)),
        "table" => Some((A11yRole::Table, 0)),
        "tr" => Some((A11yRole::Row, 0)),
        "td" | "th" => Some((A11yRole::Cell, 0)),
        "hr" => Some((A11yRole::Separator, 0)),
        _ => None,
    }
}

/// Build an [`A11yDocumentSnapshot`] from a live DOM and optional layout boxes.
/// Coordinates are converted into physical window pixels using `viewport_origin`
/// `(ox, oy)` and `page_scale` (`window_scale * zoom`).
pub fn build_document_snapshot(
    dom: &Document,
    layout: Option<&LayoutResult>,
    scroll_y: f32,
    viewport_origin: (f32, f32),
    page_scale: f32,
    focused_node: Option<NodeId>,
    title: &str,
) -> A11yDocumentSnapshot {
    let mut by_id: HashMap<String, NodeId> = HashMap::new();
    let mut labels_by_for: HashMap<String, Vec<NodeId>> = HashMap::new();
    for n in dom.descendants(Document::ROOT) {
        if let Some(el) = dom.element(n) {
            if let Some(id) = el.attr("id").filter(|s| !s.is_empty()) {
                by_id.entry(id.to_string()).or_insert(n);
            }
            if el.is_html("label")
                && let Some(f) = el.attr("for").filter(|s| !s.is_empty())
            {
                labels_by_for.entry(f.to_string()).or_default().push(n);
            }
        }
    }

    let mut boxes: HashMap<NodeId, [f32; 4]> = HashMap::new();
    if let Some(lay) = layout {
        for b in &lay.boxes {
            boxes.entry(b.node).or_insert([b.x, b.y, b.w, b.h]);
        }
    }

    let mut out = Vec::new();
    walk_dom(
        dom,
        Document::ROOT,
        None,
        &by_id,
        &labels_by_for,
        &boxes,
        scroll_y,
        viewport_origin,
        page_scale,
        &mut out,
    );

    A11yDocumentSnapshot {
        title: title.to_string(),
        focus_dom_node: focused_node.map(|n| n as u64),
        nodes: out,
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_dom(
    dom: &Document,
    node: NodeId,
    semantic_parent: Option<u64>,
    by_id: &HashMap<String, NodeId>,
    labels_by_for: &HashMap<String, Vec<NodeId>>,
    boxes: &HashMap<NodeId, [f32; 4]>,
    scroll_y: f32,
    viewport_origin: (f32, f32),
    page_scale: f32,
    out: &mut Vec<slop_ipc::A11ySnapshotNode>,
) {
    if out.len() >= MAX_A11Y_DOM_NODES {
        return;
    }
    for &child in dom.children(node) {
        if out.len() >= MAX_A11Y_DOM_NODES {
            return;
        }
        let Some(el) = dom.element(child) else { continue };
        if is_hidden_element(dom, child) {
            continue;
        }
        let next_parent = if let Some((role, heading_level)) = classify_element(dom, child) {
            let name = compute_name(dom, child, role, by_id, labels_by_for);
            // Skip empty paragraphs / empty cells / unlabeled landmarks with no interactive role.
            let is_interactive = matches!(
                role,
                A11yRole::Link
                    | A11yRole::Button
                    | A11yRole::TextField
                    | A11yRole::SearchBox
                    | A11yRole::CheckBox
                    | A11yRole::RadioButton
                    | A11yRole::ComboBox
                    | A11yRole::ListBox
                    | A11yRole::Slider
                    | A11yRole::SpinButton
                    | A11yRole::Tab
            );
            let is_container = matches!(
                role,
                A11yRole::Landmark | A11yRole::List | A11yRole::Table | A11yRole::Row | A11yRole::Dialog | A11yRole::TabList
            );
            let keep = is_interactive || is_container || !name.is_empty() || role == A11yRole::Separator;
            if keep {
                let is_password = el.is_html("input")
                    && el.attr("type").is_some_and(|t| t.trim().eq_ignore_ascii_case("password"));
                let value = if role.supports_value() {
                    let raw = forms::value(dom, child);
                    if is_password {
                        "•".repeat(raw.chars().count())
                    } else {
                        truncate_str(raw, 400)
                    }
                } else {
                    String::new()
                };
                let description = el
                    .attr("aria-description")
                    .or_else(|| el.attr("title"))
                    .map(clean_ws)
                    .filter(|d| !d.is_empty() && *d != name)
                    .map(|d| truncate_str(d, 300))
                    .unwrap_or_default();
                let mut flags = 0u16;
                if el.attr("disabled").is_some()
                    || el.attr("aria-disabled").is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
                {
                    flags |= slop_ipc::A11Y_FLAG_DISABLED;
                }
                if is_password {
                    flags |= slop_ipc::A11Y_FLAG_PASSWORD;
                }
                if is_interactive || el.attr("tabindex").is_some() {
                    flags |= slop_ipc::A11Y_FLAG_FOCUSABLE;
                }
                if matches!(role, A11yRole::CheckBox | A11yRole::RadioButton) {
                    flags |= slop_ipc::A11Y_FLAG_CHECKABLE;
                    let checked = el.attr("checked").is_some()
                        || el.attr("aria-checked").is_some_and(|v| v.trim().eq_ignore_ascii_case("true"));
                    if checked {
                        flags |= slop_ipc::A11Y_FLAG_CHECKED;
                    }
                }
                if el.attr("aria-selected").is_some_and(|v| v.trim().eq_ignore_ascii_case("true")) {
                    flags |= slop_ipc::A11Y_FLAG_SELECTED;
                }
                let [x, y, w, h] = boxes
                    .get(&child)
                    .map(|&[bx, by, bw, bh]| {
                        [
                            viewport_origin.0 + bx * page_scale,
                            viewport_origin.1 + (by - scroll_y) * page_scale,
                            bw * page_scale,
                            bh * page_scale,
                        ]
                    })
                    .unwrap_or([0.0; 4]);
                out.push(slop_ipc::A11ySnapshotNode {
                    dom_node: child as u64,
                    parent_dom_node: semantic_parent,
                    role: role as u8,
                    heading_level,
                    flags,
                    x,
                    y,
                    w,
                    h,
                    name,
                    value,
                    description,
                });
                // Leaf text/controls don't need duplicate nested paragraph children.
                if matches!(
                    role,
                    A11yRole::Heading
                        | A11yRole::Button
                        | A11yRole::Link
                        | A11yRole::TextField
                        | A11yRole::SearchBox
                        | A11yRole::CheckBox
                        | A11yRole::RadioButton
                        | A11yRole::Image
                        | A11yRole::Separator
                ) {
                    continue;
                }
                Some(child as u64)
            } else {
                semantic_parent
            }
        } else {
            semantic_parent
        };

        walk_dom(
            dom,
            child,
            next_parent,
            by_id,
            labels_by_for,
            boxes,
            scroll_y,
            viewport_origin,
            page_scale,
            out,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_semantic_tree_with_labels_headings_controls_and_masked_passwords() {
        let html = r#"<!doctype html>
            <html><head><title>A11y Demo</title></head><body>
              <nav aria-label="Huvudmeny"><a href="/home">Hem</a></nav>
              <main>
                <h1>Välkommen</h1>
                <p>En textrad.</p>
                <label for="u">Användarnamn</label>
                <input id="u" type="text" value="alice">
                <label for="p">Lösenord</label>
                <input id="p" type="password" value="Secret123">
                <input id="c" type="checkbox" checked aria-label="Kom ihåg mig">
                <button>Logga in</button>
                <img src="logo.png" alt="Företagslogga">
                <img src="decor.png" alt="">
                <div aria-hidden="true"><button>Dold knapp</button></div>
              </main>
            </body></html>"#;
        let dom = slop_html::parse(html);
        let snap = build_document_snapshot(&dom, None, 0.0, (0.0, 80.0), 1.0, None, "A11y Demo");
        let roles_names: Vec<(A11yRole, &str)> = snap
            .nodes
            .iter()
            .map(|n| (A11yRole::from_u8(n.role), n.name.as_str()))
            .collect();

        assert!(roles_names.contains(&(A11yRole::Landmark, "Huvudmeny")), "{roles_names:?}");
        assert!(roles_names.contains(&(A11yRole::Link, "Hem")), "{roles_names:?}");
        assert!(roles_names.contains(&(A11yRole::Heading, "Välkommen")), "{roles_names:?}");
        assert!(roles_names.contains(&(A11yRole::Paragraph, "En textrad.")), "{roles_names:?}");
        assert!(roles_names.contains(&(A11yRole::TextField, "Användarnamn")), "{roles_names:?}");
        assert!(roles_names.contains(&(A11yRole::TextField, "Lösenord")), "{roles_names:?}");
        assert!(roles_names.contains(&(A11yRole::CheckBox, "Kom ihåg mig")), "{roles_names:?}");
        assert!(roles_names.contains(&(A11yRole::Button, "Logga in")), "{roles_names:?}");
        assert!(roles_names.contains(&(A11yRole::Image, "Företagslogga")), "{roles_names:?}");
        // Decorative image and aria-hidden button must be excluded.
        assert!(!roles_names.iter().any(|(_, n)| *n == "Dold knapp"), "{roles_names:?}");
        assert_eq!(snap.nodes.iter().filter(|n| A11yRole::from_u8(n.role) == A11yRole::Image).count(), 1);

        // Heading level & password masking checks.
        let h1 = snap.nodes.iter().find(|n| n.name == "Välkommen").unwrap();
        assert_eq!(h1.heading_level, 1);
        let pw = snap.nodes.iter().find(|n| n.name == "Lösenord").unwrap();
        assert_ne!(pw.flags & slop_ipc::A11Y_FLAG_PASSWORD, 0);
        assert_eq!(pw.value, "•••••••••");
        assert!(!pw.value.contains("Secret123"));
        let cb = snap.nodes.iter().find(|n| n.name == "Kom ihåg mig").unwrap();
        assert_ne!(cb.flags & slop_ipc::A11Y_FLAG_CHECKED, 0);

        // Compose full window tree and verify JSON output has no plaintext password.
        let tabs = vec![(0, "A11y Demo".to_string(), Rect::new(0.0, 0.0, 180.0, 36.0), true)];
        let chrome = ChromeA11yInfo {
            window_title: "A11y Demo — SlopBrowse",
            window_size: (1100.0, 800.0),
            toolbar_bottom: 80.0,
            tabs: &tabs,
            new_tab_rect: Rect::new(184.0, 4.0, 28.0, 28.0),
            back_rect: Rect::new(8.0, 44.0, 28.0, 28.0),
            can_back: false,
            forward_rect: Rect::new(40.0, 44.0, 28.0, 28.0),
            can_forward: false,
            reload_rect: Rect::new(72.0, 44.0, 28.0, 28.0),
            loading: false,
            address: "https://example.test/",
            address_rect: Rect::new(110.0, 42.0, 800.0, 32.0),
            editing_address: false,
            bookmark_rect: Some(Rect::new(920.0, 44.0, 28.0, 28.0)),
            bookmarked: false,
            menu_rect: Rect::new(1050.0, 44.0, 28.0, 28.0),
            active_dialog: None,
        };
        let tree = compose_window_tree(&chrome, Some(&snap));
        assert!(tree.get(ID_WINDOW).is_some());
        assert!(tree.get(ID_ADDRESS).unwrap().value == "https://example.test/");
        let json_out = tree.to_json();
        assert!(json_out.contains("\"Välkommen\""));
        assert!(!json_out.contains("Secret123"));
    }

    #[test]
    fn sanitize_ipc_a11y_bounds_nodes_strings_and_breaks_cycles() {
        let mk = |dom_node: u64, parent_dom_node: Option<u64>| slop_ipc::A11ySnapshotNode {
            dom_node,
            parent_dom_node,
            role: A11yRole::Button as u8,
            heading_level: 0,
            flags: 0,
            x: f32::NAN,
            y: f32::INFINITY,
            w: -5.0,
            h: 10.0,
            name: "N".repeat(5000),
            value: "V".repeat(5000),
            description: "D".repeat(5000),
        };

        // 1. Oversized node vector (> 16,384) and huge strings are strictly bounded.
        let huge: Vec<_> = (0..(MAX_IPC_A11Y_NODES as u64 + 500)).map(|i| mk(i, None)).collect();
        let (title, _, bounded) = sanitize_ipc_a11y_snapshot("T".repeat(4000), Some(1), huge);
        assert_eq!(title.chars().count(), MAX_IPC_A11Y_STR_CHARS);
        assert_eq!(bounded.len(), MAX_IPC_A11Y_NODES);
        assert_eq!(bounded[0].name.chars().count(), MAX_IPC_A11Y_STR_CHARS);
        assert_eq!(bounded[0].value.chars().count(), MAX_IPC_A11Y_STR_CHARS);
        assert_eq!(bounded[0].description.chars().count(), MAX_IPC_A11Y_STR_CHARS);
        assert_eq!(bounded[0].x, 0.0);
        assert_eq!(bounded[0].y, 0.0);
        assert_eq!(bounded[0].w, 0.0);
        assert_eq!(bounded[0].h, 10.0);

        // 2. Self-cycle (1 -> 1) and multi-node cycle (2 -> 3 -> 4 -> 2) are broken.
        let cyclic = vec![
            mk(1, Some(1)),
            mk(2, Some(4)),
            mk(3, Some(2)),
            mk(4, Some(3)),
            mk(5, Some(999)), // dangling parent
        ];
        let (_, _, acyclic) = sanitize_ipc_a11y_snapshot("ok".into(), Some(999), cyclic);
        let parent_of: HashMap<u64, Option<u64>> = acyclic.iter().map(|n| (n.dom_node, n.parent_dom_node)).collect();
        assert_eq!(parent_of[&1], None, "self-loop must be cleared");
        assert_eq!(parent_of[&5], None, "dangling parent must be cleared");
        // Verify walking parent pointers from EVERY node terminates without revisiting any node.
        for n in &acyclic {
            let mut seen = HashSet::new();
            let mut cur = Some(n.dom_node);
            while let Some(id) = cur {
                assert!(seen.insert(id), "cycle remained in a11y tree at node {id}: {parent_of:?}");
                cur = parent_of.get(&id).copied().flatten();
            }
        }
    }
}
