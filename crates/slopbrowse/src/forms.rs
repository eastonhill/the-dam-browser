//! Form controls: what clicking one does, editing values, and building the
//! request a form submits (HTML Standard 4.10.21 "Form submission").
//!
//! These work on a DOM directly, so the window (for pages without scripts)
//! and a page's script thread (for pages with them) share them.

use slop_html::{Document, NodeId};
use slop_css::validity;
use slop_net::encoding::{Encoded, Encoding};
use slop_url::Url;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// A file picked by the user for an `<input type="file">`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectedFile {
    pub name: String,
    pub content_type: String,
    pub data: Vec<u8>,
}

const MAX_PICKED_FILE_BYTES: u64 = 64 << 20;

static FILE_SELECTIONS: OnceLock<Mutex<HashMap<NodeId, Vec<SelectedFile>>>> = OnceLock::new();

pub fn set_files(node: NodeId, files: Vec<SelectedFile>) {
    let map = FILE_SELECTIONS.get_or_init(Default::default);
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    if files.is_empty() {
        guard.remove(&node);
    } else {
        guard.insert(node, files);
    }
}

pub fn files(node: NodeId) -> Vec<SelectedFile> {
    FILE_SELECTIONS
        .get()
        .and_then(|m| m.lock().ok())
        .and_then(|g| g.get(&node).cloned())
        .unwrap_or_default()
}

pub fn mime_for_extension(name: &str) -> &'static str {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        "bmp" => "image/bmp",
        "avif" => "image/avif",
        "heic" => "image/heic",
        "heif" => "image/heif",
        "jxl" => "image/jxl",
        "tif" | "tiff" => "image/tiff",
        "pdf" => "application/pdf",
        "txt" | "md" | "rs" | "py" | "toml" | "yaml" | "yml" => "text/plain",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" => "text/javascript",
        "json" => "application/json",
        "csv" => "text/csv",
        "xml" => "application/xml",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",
        _ => "application/octet-stream",
    }
}

/// Username and password extracted from a login form on submission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoginCredentials {
    pub username: String,
    pub password: String,
}

fn is_visible_enabled_input(dom: &Document, node: NodeId) -> bool {
    if name(dom, node) != Some("input") || disabled(dom, node) {
        return false;
    }
    let mut cur = Some(node);
    while let Some(n) = cur {
        if skips_focus_subtree(dom, n) {
            return false;
        }
        cur = dom.parent(n);
    }
    true
}

fn is_password_input(dom: &Document, node: NodeId) -> bool {
    is_visible_enabled_input(dom, node) && input_type(dom, node) == "password"
}

fn is_username_candidate(dom: &Document, node: NodeId) -> bool {
    if !is_visible_enabled_input(dom, node) {
        return false;
    }
    let ty = input_type(dom, node);
    matches!(ty.as_str(), "text" | "email" | "tel")
}

fn username_score(dom: &Document, node: NodeId) -> u8 {
    let ac = dom.attribute(node, "autocomplete").unwrap_or("").to_ascii_lowercase();
    if ac.split_ascii_whitespace().any(|t| t == "username" || t == "email") {
        return 3;
    }
    if input_type(dom, node) == "email" {
        return 2;
    }
    let hint = format!(
        "{} {} {}",
        dom.attribute(node, "name").unwrap_or(""),
        dom.attribute(node, "id").unwrap_or(""),
        dom.attribute(node, "placeholder").unwrap_or("")
    )
    .to_ascii_lowercase();
    if ["user", "email", "mail", "login", "account", "anvand", "epost"].iter().any(|k| hint.contains(k)) {
        return 2;
    }
    1
}

/// Whether `dom` contains at least one visible enabled `<input type="password">`.
pub fn has_login_form(dom: &Document) -> bool {
    dom.descendants(Document::ROOT).any(|n| is_password_input(dom, n))
}

fn password_and_username_nodes(dom: &Document, scope: Option<NodeId>, require_nonempty_password: bool) -> Option<(NodeId, Option<NodeId>)> {
    let root = scope.unwrap_or(Document::ROOT);
    let nodes: Vec<NodeId> = dom.descendants(root).collect();
    let passwords: Vec<NodeId> = nodes
        .iter()
        .copied()
        .filter(|&n| is_password_input(dom, n) && (!require_nonempty_password || !value(dom, n).is_empty()))
        .collect();
    // Prefer `autocomplete="current-password"` when filling; otherwise first visible password input.
    let pw_node = passwords
        .iter()
        .copied()
        .find(|&n| {
            dom.attribute(n, "autocomplete")
                .is_some_and(|ac| ac.split_ascii_whitespace().any(|t| t.eq_ignore_ascii_case("current-password")))
        })
        .or_else(|| passwords.first().copied())?;

    let pw_form = form_of(dom, pw_node);
    let pw_pos = nodes.iter().position(|&n| n == pw_node).unwrap_or(nodes.len());
    // Search preceding username candidates in the same form (or whole scope when form-less).
    let mut best: Option<(u8, usize, NodeId)> = None;
    for (idx, &n) in nodes[..pw_pos].iter().enumerate() {
        if !is_username_candidate(dom, n) {
            continue;
        }
        if pw_form.is_some() && form_of(dom, n) != pw_form {
            continue;
        }
        let score = username_score(dom, n);
        // Prefer higher score, tie-breaking by nearest to the password input.
        if best.is_none_or(|(bs, bi, _)| score > bs || (score == bs && idx > bi)) {
            best = Some((score, idx, n));
        }
    }
    Some((pw_node, best.map(|(_, _, n)| n)))
}

/// Extract `(username, password)` from `scope` (a `<form>` or whole document)
/// when a non-empty password input is present.
pub fn extract_login_credentials(dom: &Document, scope: Option<NodeId>) -> Option<LoginCredentials> {
    let (pw_node, user_node) = password_and_username_nodes(dom, scope, true)?;
    let password = value(dom, pw_node);
    if password.is_empty() {
        return None;
    }
    let username = user_node.map(|u| value(dom, u).trim().to_string()).unwrap_or_default();
    Some(LoginCredentials { username, password })
}

/// Fill saved `(username, password)` into the document's login form.
/// When `overwrite` is `false` (automatic load autofill), fields that already
/// hold non-empty text are left untouched so user input is never clobbered.
/// Returns the `NodeId`s of inputs that were updated (so scripts can be notified
/// with `input` and `change` events).
pub fn fill_login_form(dom: &mut Document, username: &str, password: &str, overwrite: bool) -> Vec<NodeId> {
    let Some((pw_node, user_node)) = password_and_username_nodes(dom, None, false) else {
        return Vec::new();
    };
    let mut changed = Vec::new();
    if let Some(u_node) = user_node
        && !username.is_empty()
        && (overwrite || value(dom, u_node).is_empty())
    {
        set_value(dom, u_node, username);
        changed.push(u_node);
    }
    if !password.is_empty() && (overwrite || value(dom, pw_node).is_empty()) {
        set_value(dom, pw_node, password);
        changed.push(pw_node);
    }
    changed
}

/// Whether submitting a form to `target` sends data over an unencrypted
/// non-loopback `http://` connection (Mixed Content / insecure form warning).
pub fn is_insecure_submission(target: &Url) -> bool {
    target.scheme() == "http" && !slop_net::mixed::potentially_trustworthy(target)
}

/// Parse an element's `tabindex` attribute as an integer, if valid.
fn tabindex_of(dom: &Document, node: NodeId) -> Option<i32> {
    dom.attribute(node, "tabindex")?.trim().parse::<i32>().ok()
}

/// Whether `node`'s subtree should be skipped during sequential Tab navigation
/// (non-rendered containers, hidden/inert regions, closed dialogs/popovers).
fn skips_focus_subtree(dom: &Document, node: NodeId) -> bool {
    let Some(e) = dom.element(node) else { return false };
    if e.namespace == slop_html::Namespace::Html {
        if matches!(e.name.as_str(), "head" | "script" | "style" | "template" | "noscript" | "title") {
            return true;
        }
        if e.attr("inert").is_some() {
            return true;
        }
        if let Some(h) = e.attr("hidden")
            && !h.eq_ignore_ascii_case("until-found")
        {
            return true;
        }
        if e.name == "dialog" && e.attr("open").is_none() {
            return true;
        }
        if e.attr("popover").is_some() && !dom.open_popovers.contains(&node) {
            return true;
        }
    }
    false
}

/// Whether `node` is natively focusable (HTML Standard §6.6.3) without an
/// explicit `tabindex`.
fn is_natively_focusable(dom: &Document, node: NodeId) -> bool {
    let Some(e) = dom.element(node) else { return false };
    if e.namespace != slop_html::Namespace::Html {
        return false;
    }
    if contenteditable_host(dom, node) == Some(node) {
        return true;
    }
    match e.name.as_str() {
        "a" | "area" => e.attr("href").is_some(),
        "input" => input_type(dom, node) != "hidden" && !disabled(dom, node),
        "button" | "select" | "textarea" => !disabled(dom, node),
        "iframe" => true,
        "summary" => dom.parent(node).is_some_and(|p| {
            name(dom, p) == Some("details")
                && dom.children(p).iter().copied().find(|&c| name(dom, c) == Some("summary")) == Some(node)
        }),
        "audio" | "video" => e.attr("controls").is_some(),
        _ => false,
    }
}

/// Sequential focus navigation order (HTML Standard §6.6.3):
/// positive `tabindex` ascending (tie-broken by tree order), followed by
/// `tabindex="0"` and natively focusable elements in tree order.
/// Elements with negative `tabindex` are excluded from Tab order.
pub fn focusable_elements(dom: &Document) -> Vec<NodeId> {
    let mut positive: Vec<(i32, usize, NodeId)> = Vec::new();
    let mut normal: Vec<NodeId> = Vec::new();
    let mut order = 0usize;

    fn walk(
        dom: &Document,
        node: NodeId,
        positive: &mut Vec<(i32, usize, NodeId)>,
        normal: &mut Vec<NodeId>,
        order: &mut usize,
    ) {
        if skips_focus_subtree(dom, node) {
            return;
        }
        if dom.element(node).is_some() {
            let ti = tabindex_of(dom, node);
            match ti {
                Some(v) if v < 0 => {}
                Some(v) if v > 0 => {
                    if !disabled(dom, node) {
                        positive.push((v, *order, node));
                        *order += 1;
                    }
                }
                Some(0) => {
                    if !disabled(dom, node) {
                        normal.push(node);
                        *order += 1;
                    }
                }
                _ if is_natively_focusable(dom, node) => {
                    normal.push(node);
                    *order += 1;
                }
                _ => {}
            }
        }
        // Closed `<details>` only exposes its `<summary>` child.
        let closed_details = name(dom, node) == Some("details") && dom.attribute(node, "open").is_none();
        for &child in dom.children(node) {
            if closed_details && name(dom, child) != Some("summary") {
                continue;
            }
            walk(dom, child, positive, normal, order);
        }
    }

    walk(dom, Document::ROOT, &mut positive, &mut normal, &mut order);
    positive.sort_by_key(|&(ti, idx, _)| (ti, idx));
    let mut out: Vec<NodeId> = positive.into_iter().map(|(_, _, n)| n).collect();
    out.extend(normal);
    out
}

/// The next (or previous, when `backwards` is true) element in sequential
/// keyboard focus order relative to `current`, wrapping cleanly at the ends.
pub fn next_focusable(dom: &Document, current: Option<NodeId>, backwards: bool) -> Option<NodeId> {
    let list = focusable_elements(dom);
    if list.is_empty() {
        return None;
    }
    let Some(cur) = current else {
        return Some(if backwards { list[list.len() - 1] } else { list[0] });
    };
    if let Some(pos) = list.iter().position(|&n| n == cur) {
        let next = if backwards {
            (pos + list.len() - 1) % list.len()
        } else {
            (pos + 1) % list.len()
        };
        return Some(list[next]);
    }
    // `current` is focusable programmatically (e.g. `tabindex="-1"`) so it is
    // not in the sequential list: pick the nearest sequential target in DOM order.
    let mut tree_pos = HashMap::new();
    let mut idx = 0usize;
    let mut stack = vec![Document::ROOT];
    while let Some(n) = stack.pop() {
        tree_pos.insert(n, idx);
        idx += 1;
        for &c in dom.children(n).iter().rev() {
            stack.push(c);
        }
    }
    let cur_pos = tree_pos.get(&cur).copied().unwrap_or(0);
    if backwards {
        list.iter()
            .copied()
            .filter(|n| tree_pos.get(n).copied().unwrap_or(usize::MAX) < cur_pos)
            .max_by_key(|n| tree_pos.get(n).copied().unwrap_or(0))
            .or_else(|| list.last().copied())
    } else {
        list.iter()
            .copied()
            .filter(|n| tree_pos.get(n).copied().unwrap_or(0) > cur_pos)
            .min_by_key(|n| tree_pos.get(n).copied().unwrap_or(usize::MAX))
            .or_else(|| list.first().copied())
    }
}

/// Open the operating system's native file chooser and read the picked file(s).
pub fn pick_files_dialog(multiple: bool) -> Vec<SelectedFile> {
    let paths: Vec<std::path::PathBuf> = {
        #[cfg(target_os = "linux")]
        {
            let mut cmd = std::process::Command::new("zenity");
            cmd.args(["--file-selection", "--title=Välj fil"]);
            if multiple {
                cmd.args(["--multiple", "--separator=\n"]);
            }
            if let Ok(out) = cmd.output() {
                if out.status.success() {
                    String::from_utf8_lossy(&out.stdout)
                        .lines()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(std::path::PathBuf::from)
                        .collect()
                } else {
                    Vec::new()
                }
            } else {
                let mut cmd = std::process::Command::new("kdialog");
                cmd.arg("--getopenfilename");
                if multiple {
                    cmd.args(["--multiple", "--separate-output"]);
                }
                cmd.output()
                    .ok()
                    .filter(|o| o.status.success())
                    .map(|o| {
                        String::from_utf8_lossy(&o.stdout)
                            .lines()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(std::path::PathBuf::from)
                            .collect()
                    })
                    .unwrap_or_default()
            }
        }
        #[cfg(target_os = "windows")]
        {
            let multi = if multiple { "$d.Multiselect = $true;" } else { "" };
            let script = format!(
                "Add-Type -AssemblyName System.Windows.Forms; \
                 $d = New-Object System.Windows.Forms.OpenFileDialog; {multi} \
                 if ($d.ShowDialog() -eq 'OK') {{ $d.FileNames -join \"`n\" }}"
            );
            std::process::Command::new("powershell")
                .args(["-NoProfile", "-Command", &script])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| {
                    String::from_utf8_lossy(&o.stdout)
                        .lines()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(std::path::PathBuf::from)
                        .collect()
                })
                .unwrap_or_default()
        }
        #[cfg(target_os = "macos")]
        {
            let script = if multiple {
                "set fs to choose file with multiple selections allowed\nset out to \"\"\nrepeat with f in fs\nset out to out & POSIX path of f & linefeed\nend repeat\nreturn out"
            } else {
                "POSIX path of (choose file)"
            };
            std::process::Command::new("osascript")
                .args(["-e", script])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| {
                    String::from_utf8_lossy(&o.stdout)
                        .lines()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(std::path::PathBuf::from)
                        .collect()
                })
                .unwrap_or_default()
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
        {
            let _ = multiple;
            Vec::new()
        }
    };

    let mut out = Vec::new();
    for path in paths {
        let Ok(meta) = std::fs::metadata(&path) else { continue };
        if !meta.is_file() || meta.len() > MAX_PICKED_FILE_BYTES {
            continue;
        }
        let Ok(data) = std::fs::read(&path) else { continue };
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file").to_string();
        let content_type = mime_for_extension(&name).to_string();
        out.push(SelectedFile { name, content_type, data });
    }
    out
}

/// Open the operating system's native file chooser filtered for HTML bookmark
/// files (`bookmarks.html`). Returns `Ok(Some(path))` when a file was chosen,
/// `Ok(None)` when the user cancelled, or `Err(reason)` if no native dialog
/// helper is available.
pub fn pick_html_file_dialog() -> Result<Option<std::path::PathBuf>, String> {
    #[cfg(target_os = "linux")]
    {
        let mut cmd = std::process::Command::new("zenity");
        cmd.args([
            "--file-selection",
            "--title=Importera bokmärken (bookmarks.html)",
            "--file-filter=Bokmärken (*.html *.htm) | *.html *.htm *.HTML *.HTM",
            "--file-filter=Alla filer | *",
        ]);
        match cmd.output() {
            Ok(out) => {
                if out.status.success() {
                    let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    return Ok((!path.is_empty()).then(|| std::path::PathBuf::from(path)));
                }
                return Ok(None);
            }
            Err(_) => {
                let mut kd = std::process::Command::new("kdialog");
                kd.args(["--getopenfilename", ".", "*.html *.htm|HTML-bokmärken"]);
                match kd.output() {
                    Ok(out) => {
                        if out.status.success() {
                            let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
                            return Ok((!path.is_empty()).then(|| std::path::PathBuf::from(path)));
                        }
                        return Ok(None);
                    }
                    Err(_) => {
                        return Err("Kunde inte öppna filväljaren (kräver zenity eller kdialog på Linux).".into());
                    }
                }
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        let script = "Add-Type -AssemblyName System.Windows.Forms; \
            $d = New-Object System.Windows.Forms.OpenFileDialog; \
            $d.Title = 'Importera bokmärken (bookmarks.html)'; \
            $d.Filter = 'HTML-bokmärken (*.html;*.htm)|*.html;*.htm|Alla filer (*.*)|*.*'; \
            if ($d.ShowDialog() -eq 'OK') { $d.FileName }";
        match std::process::Command::new("powershell").args(["-NoProfile", "-Command", script]).output() {
            Ok(out) => {
                if out.status.success() {
                    let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    return Ok((!path.is_empty()).then(|| std::path::PathBuf::from(path)));
                }
                Ok(None)
            }
            Err(e) => Err(format!("Kunde inte öppna filväljaren: {e}")),
        }
    }
    #[cfg(target_os = "macos")]
    {
        let script = r#"POSIX path of (choose file of type {"public.html"} with prompt "Importera bokmärken (bookmarks.html)")"#;
        match std::process::Command::new("osascript").args(["-e", script]).output() {
            Ok(out) => {
                if out.status.success() {
                    let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    return Ok((!path.is_empty()).then(|| std::path::PathBuf::from(path)));
                }
                Ok(None)
            }
            Err(e) => Err(format!("Kunde inte öppna filväljaren: {e}")),
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        Err("Filväljaren stöds inte på denna plattform.".into())
    }
}

/// What a click on a control asks for.
#[derive(Debug, PartialEq)]
pub enum Action {
    /// A text field or contenteditable element: give it the keyboard.
    Focus(NodeId),
    /// A checkbox, radio button or `<details>` changed.
    Changed(NodeId),
    /// A `<select>` dropdown should open for this node.
    Select(NodeId),
    /// An `<input type="file">` should open a native file chooser.
    FilePicker(NodeId),
    /// Submit `form`, by `submitter` if a button did it.
    Submit { form: NodeId, submitter: Option<NodeId> },
    /// Not a control.
    None,
}

/// A request a form makes.
#[derive(Debug, Clone, PartialEq)]
pub struct Submission {
    pub url: Url,
    /// For `method=post`: the content type and body.
    pub post: Option<(String, Vec<u8>)>,
}

fn name(dom: &Document, node: NodeId) -> Option<&str> {
    dom.element(node).filter(|e| e.namespace == slop_html::Namespace::Html).map(|e| e.name.as_str())
}

fn input_type(dom: &Document, node: NodeId) -> String {
    dom.attribute(node, "type").unwrap_or("text").trim().to_ascii_lowercase()
}

/// The nearest ancestor (or `node` itself) that defines `contenteditable=true`
/// or `plaintext-only`, unless a closer ancestor sets `contenteditable=false`.
pub fn contenteditable_host(dom: &Document, node: NodeId) -> Option<NodeId> {
    let mut host = None;
    for n in ancestors(dom, node) {
        if let Some(val) = dom.attribute(n, "contenteditable") {
            let v = val.trim().to_ascii_lowercase();
            if v == "false" {
                return None;
            }
            if v.is_empty() || v == "true" || v == "plaintext-only" {
                host = Some(n);
            }
        }
    }
    host
}

/// Whether `node` is in (or is) an editing host: `contenteditable` content,
/// which the page's own editing handles while its scripts run.
pub fn is_content_editable(dom: &Document, node: NodeId) -> bool {
    !matches!(name(dom, node), Some("input" | "textarea")) && contenteditable_host(dom, node).is_some()
}

/// Does typing go into this element?
pub fn is_text_field(dom: &Document, node: NodeId) -> bool {
    match name(dom, node) {
        Some("textarea") => true,
        Some("input") => matches!(input_type(dom, node).as_str(), "text" | "search" | "email" | "url" | "tel" | "password" | "number" | "" | "date" | "time" | "month" | "week"),
        _ => contenteditable_host(dom, node) == Some(node),
    }
}

/// Is this a multiline editing target (`<textarea>` or `contenteditable`)?
pub fn is_multiline(dom: &Document, node: NodeId) -> bool {
    name(dom, node) == Some("textarea") || contenteditable_host(dom, node) == Some(node)
}

fn is_submit_button(dom: &Document, node: NodeId) -> bool {
    match name(dom, node) {
        Some("input") => matches!(input_type(dom, node).as_str(), "submit" | "image"),
        Some("button") => matches!(dom.attribute(node, "type").map(|t| t.trim().to_ascii_lowercase()).as_deref(), None | Some("submit") | Some("")),
        _ => false,
    }
}

fn disabled(dom: &Document, node: NodeId) -> bool {
    validity::is_disabled(dom, node)
}

fn ancestors(dom: &Document, node: NodeId) -> impl Iterator<Item = NodeId> + '_ {
    std::iter::successors(Some(node), move |&n| dom.parent(n))
}

fn by_id(dom: &Document, id: &str) -> Option<NodeId> {
    dom.descendants(Document::ROOT).find(|&n| dom.attribute(n, "id") == Some(id))
}

/// The form a control belongs to: its `form` attribute, else the nearest `<form>` ancestor.
pub fn form_of(dom: &Document, node: NodeId) -> Option<NodeId> {
    if let Some(id) = dom.attribute(node, "form") {
        return by_id(dom, id).filter(|&f| name(dom, f) == Some("form"));
    }
    ancestors(dom, node).find(|&n| name(dom, n) == Some("form"))
}

/// The control a click on `node` activates: the control itself or one of its
/// ancestors, or the control a `<label>` points at.
pub fn control_for(dom: &Document, node: NodeId) -> Option<NodeId> {
    for n in ancestors(dom, node) {
        match name(dom, n) {
            Some("input" | "select" | "textarea" | "button") => return Some(n),
            Some("label") => {
                return match dom.attribute(n, "for") {
                    Some(id) => by_id(dom, id),
                    None => dom.descendants(n).find(|&d| matches!(name(dom, d), Some("input" | "select" | "textarea" | "button"))),
                };
            }
            Some("a") if dom.attribute(n, "href").is_some() => return None,
            _ => {}
        }
    }
    None
}

/// Child text content of a `<textarea>` (direct `Text` children only),
/// with CR/CRLF normalized to LF (HTML §4.10.11).
fn textarea_default_value(dom: &Document, node: NodeId) -> String {
    let mut raw = String::new();
    for &child in dom.children(node) {
        if let slop_html::NodeData::Text(t) = &dom.nodes[child].data {
            raw.push_str(t);
        }
    }
    normalize_lf(&raw)
}

fn normalize_lf(s: &str) -> String {
    if !s.contains('\r') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            out.push('\n');
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// The current value of a control.
pub fn value(dom: &Document, node: NodeId) -> String {
    match name(dom, node) {
        Some("textarea") => dom.input_values.get(&node).map(|v| normalize_lf(v)).unwrap_or_else(|| textarea_default_value(dom, node)),
        Some("select") => selected_option(dom, node).map(|o| option_value(dom, o)).unwrap_or_default(),
        _ if contenteditable_host(dom, node) == Some(node) => dom.text_content(node),
        _ => dom.input_value(node).unwrap_or("").to_string(),
    }
}

pub fn set_value(dom: &mut Document, node: NodeId, value: &str) {
    match name(dom, node) {
        Some("textarea") => {
            dom.input_values.insert(node, value.to_string());
        }
        _ if contenteditable_host(dom, node) == Some(node) => dom.set_text_content(node, value),
        // User edits update the element's live dirty value (HTML 4.10.5.1.1),
        // not its `value` content attribute (`defaultValue`), so controlled
        // inputs whose `.value` was set by script see the new text.
        _ => {
            dom.input_values.insert(node, value.to_string());
        }
    }
}

fn options(dom: &Document, select: NodeId) -> Vec<NodeId> {
    validity::select_options(dom, select).into_iter().filter(|&o| !validity::is_disabled(dom, o)).collect()
}

/// All enabled `<option>` elements of `select`: `(index, visible_label, is_selected)`.
pub fn select_options(dom: &Document, select: NodeId) -> Vec<(usize, String, bool)> {
    let all = options(dom, select);
    let current = selected_option(dom, select);
    all.into_iter()
        .enumerate()
        .map(|(i, o)| {
            let label = dom
                .attribute(o, "label")
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .unwrap_or_else(|| dom.text_content(o).split_whitespace().collect::<Vec<_>>().join(" "));
            (i, label, Some(o) == current)
        })
        .collect()
}

/// Select the `index`-th enabled option of `select`. Returns true if found.
pub fn set_select_option(dom: &mut Document, select: NodeId, index: usize) -> bool {
    let all = options(dom, select);
    let Some(&chosen) = all.get(index) else { return false };
    for &o in &all {
        dom.remove_attribute(o, "selected");
    }
    dom.set_attribute(chosen, "selected", "");
    true
}

/// Advance `<select>` to the next option (fallback where no popup menu is shown, e.g. inside iframes).
pub fn cycle_select(dom: &mut Document, select: NodeId) -> bool {
    let all = options(dom, select);
    if all.is_empty() {
        return false;
    }
    let current = selected_option(dom, select).and_then(|s| all.iter().position(|&o| o == s)).unwrap_or(0);
    set_select_option(dom, select, (current + 1) % all.len())
}

fn selected_option(dom: &Document, select: NodeId) -> Option<NodeId> {
    validity::selected_options(dom, select).first().copied()
}

fn option_value(dom: &Document, option: NodeId) -> String {
    validity::option_value(dom, option)
}

/// What clicking `node` does to the form controls in `dom`, applying
/// checkbox, radio and select changes right away.
pub fn click(dom: &mut Document, node: NodeId) -> Action {
    // A click in a <details> element's first <summary> opens or closes it.
    let summary = ancestors(dom, node).find(|&n| name(dom, n) == Some("summary"));
    if let Some(s) = summary
        && let Some(details) = dom.parent(s).filter(|&d| name(dom, d) == Some("details"))
        && dom.children(details).iter().copied().find(|&c| name(dom, c) == Some("summary")) == Some(s)
    {
        if dom.attribute(details, "open").is_some() {
            dom.remove_attribute(details, "open");
        } else {
            dom.set_attribute(details, "open", "");
        }
        return Action::Changed(details);
    }
    let Some(control) = control_for(dom, node) else {
        if let Some(ce) = contenteditable_host(dom, node) {
            return Action::Focus(ce);
        }
        return Action::None;
    };
    if disabled(dom, control) {
        return Action::None;
    }
    if is_text_field(dom, control) {
        return Action::Focus(control);
    }
    if is_submit_button(dom, control) {
        return match form_of(dom, control) {
            Some(form) => Action::Submit { form, submitter: Some(control) },
            None => Action::None,
        };
    }
    match (name(dom, control), input_type(dom, control).as_str()) {
        (Some("input"), "file") => Action::FilePicker(control),
        (Some("input"), "checkbox") => {
            let next = !dom.is_checked(control);
            dom.input_checked.insert(control, next);
            Action::Changed(control)
        }
        (Some("input"), "radio") => {
            // Checking one radio button unchecks the others of its group
            // (same non-empty name, same form owner, same tree).
            let group = dom.attribute(control, "name").unwrap_or("").to_string();
            let owner = form_of(dom, control);
            let scope = owner.unwrap_or(Document::ROOT);
            let others: Vec<NodeId> = dom
                .descendants(scope)
                .filter(|&n| {
                    n != control
                        && name(dom, n) == Some("input")
                        && input_type(dom, n) == "radio"
                        && !group.is_empty()
                        && dom.attribute(n, "name") == Some(group.as_str())
                        && form_of(dom, n) == owner
                })
                .collect();
            for n in others {
                dom.input_checked.insert(n, false);
            }
            dom.input_checked.insert(control, true);
            Action::Changed(control)
        }
        (Some("select"), _) => {
            if options(dom, control).is_empty() {
                Action::None
            } else {
                Action::Select(control)
            }
        }
        _ => Action::None,
    }
}

/// `application/x-www-form-urlencoded` (URL Standard 5.2): "percent-encode
/// after encoding" in `encoding`, with the space as `+`. A code point the
/// encoding lacks becomes `%26%23` + its number + `%3B`.
fn urlencode(s: &str, encoding: Encoding) -> String {
    fn push(out: &mut String, bytes: &[u8]) {
        for &b in bytes {
            match b {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => out.push(b as char),
                b' ' => out.push('+'),
                _ => out.push_str(&format!("%{b:02X}")),
            }
        }
    }
    let mut out = String::with_capacity(s.len());
    if encoding == Encoding::Utf8 {
        push(&mut out, s.as_bytes());
        return out;
    }
    encoding.encode_with(s, &mut |e| match e {
        Encoded::Bytes(b) => push(&mut out, b),
        Encoded::Unmappable(c) => out.push_str(&format!("%26%23{}%3B", c as u32)),
    });
    out
}

/// "Pick an encoding for the form" (HTML 4.10.21.3): the first label of
/// `accept-charset` that names an encoding, or (without the attribute) the
/// document's encoding; then its output encoding (UTF-16 gives UTF-8).
pub fn form_encoding(dom: &Document, form: NodeId, document: Encoding) -> Encoding {
    let encoding = match dom.attribute(form, "accept-charset") {
        Some(labels) => labels.split_ascii_whitespace().find_map(Encoding::for_label).unwrap_or(Encoding::Utf8),
        None => document,
    };
    encoding.output_encoding()
}

/// One entry's value: a string, or a file (from `<input type=file>`, which
/// never has files here, or a script's `FormData`).
#[derive(Debug, Clone, PartialEq)]
pub enum EntryValue {
    Text(String),
    File { filename: String, content_type: String, data: Vec<u8> },
}

impl EntryValue {
    /// The value as text: a file stands for its name (as in `application/x-www-form-urlencoded`).
    pub fn as_text(&self) -> &str {
        match self {
            EntryValue::Text(t) => t,
            EntryValue::File { filename, .. } => filename,
        }
    }
}

/// An entry list (HTML 4.10.21.4).
pub type EntryList = Vec<(String, EntryValue)>;

/// The entry list `form` submits, files included (HTML 4.10.21.4
/// "Constructing the entry list"), as `FormData` sees it: in UTF-8.
pub fn entry_list(dom: &Document, form: NodeId, submitter: Option<NodeId>) -> EntryList {
    entry_list_in(dom, form, submitter, Encoding::Utf8)
}

/// The entry list for a submission in `encoding`, which a `_charset_`
/// hidden field reports.
pub fn entry_list_in(dom: &Document, form: NodeId, submitter: Option<NodeId>, encoding: Encoding) -> EntryList {
    let mut out: EntryList = Vec::new();
    let text = |out: &mut EntryList, k: String, v: String| out.push((k, EntryValue::Text(v)));
    for n in validity::form_controls(dom, form) {
        if disabled(dom, n) || ancestors(dom, n).any(|a| name(dom, a) == Some("datalist")) {
            continue;
        }
        // Image buttons submit their coordinates even without a name.
        if name(dom, n) == Some("input") && input_type(dom, n) == "image" {
            if Some(n) == submitter {
                let field = dom.attribute(n, "name").unwrap_or("");
                let prefix = if field.is_empty() { String::new() } else { format!("{field}.") };
                text(&mut out, format!("{prefix}x"), "0".into());
                text(&mut out, format!("{prefix}y"), "0".into());
            }
            continue;
        }
        let Some(field) = dom.attribute(n, "name").filter(|f| !f.is_empty()).map(str::to_string) else { continue };
        match name(dom, n) {
            Some("button") => {
                if Some(n) == submitter {
                    text(&mut out, field, dom.input_value(n).unwrap_or("").to_string());
                }
            }
            Some("input") => match input_type(dom, n).as_str() {
                "submit" => {
                    if Some(n) == submitter {
                        text(&mut out, field, dom.input_value(n).unwrap_or("").to_string());
                        dirname(dom, n, &mut out);
                    }
                }
                "checkbox" | "radio" => {
                    if dom.is_checked(n) {
                        text(&mut out, field, dom.input_value(n).unwrap_or("on").to_string());
                    }
                }
                "file" => {
                    let chosen = files(n);
                    if chosen.is_empty() {
                        // Nothing chosen: an empty file stands in (4.10.21.4 step 5.10).
                        out.push((field, EntryValue::File { filename: String::new(), content_type: "application/octet-stream".into(), data: Vec::new() }));
                    } else {
                        for f in chosen {
                            out.push((field.clone(), EntryValue::File { filename: f.name, content_type: f.content_type, data: f.data }));
                        }
                    }
                }
                "button" | "reset" => {}
                // `_charset_` hidden fields tell the server the encoding.
                "hidden" if field.eq_ignore_ascii_case("_charset_") => {
                    text(&mut out, field, encoding.name().into());
                    dirname(dom, n, &mut out);
                }
                ty => {
                    text(&mut out, field, value(dom, n));
                    if matches!(ty, "hidden" | "text" | "search" | "tel" | "url" | "email" | "password") {
                        dirname(dom, n, &mut out);
                    }
                }
            },
            Some("select") => {
                for o in validity::selected_options(dom, n) {
                    if !disabled(dom, o) {
                        text(&mut out, field.clone(), option_value(dom, o));
                    }
                }
            }
            Some("textarea") => {
                text(&mut out, field, textarea_submission_value(dom, n));
                dirname(dom, n, &mut out);
            }
            _ => {}
        }
    }
    out
}

/// HTML §4.10.11 textarea wrapping transformation for `wrap="hard"`.
fn textarea_submission_value(dom: &Document, n: NodeId) -> String {
    let val = value(dom, n);
    let is_hard = dom.attribute(n, "wrap").is_some_and(|w| w.eq_ignore_ascii_case("hard"));
    if !is_hard {
        return val;
    }
    let cols = dom
        .attribute(n, "cols")
        .and_then(|c| c.trim_matches(|ch: char| ch.is_ascii_whitespace()).parse::<usize>().ok())
        .filter(|&c| c > 0)
        .unwrap_or(20);
    let mut wrapped = Vec::new();
    for line in val.split('\n') {
        let chars: Vec<char> = line.chars().collect();
        if chars.len() <= cols {
            wrapped.push(line.to_string());
            continue;
        }
        let mut pos = 0;
        while chars.len() - pos > cols {
            let mut cut = None;
            for i in (pos..pos + cols).rev() {
                if chars[i] == ' ' {
                    cut = Some(i + 1);
                    break;
                }
            }
            let next = cut.unwrap_or(pos + cols);
            wrapped.push(chars[pos..next].iter().collect());
            pos = next;
        }
        wrapped.push(chars[pos..].iter().collect());
    }
    wrapped.join("\n")
}

fn first_strong_is_rtl(s: &str) -> bool {
    for ch in s.chars() {
        let cp = ch as u32;
        if (0x0590..=0x08FF).contains(&cp)
            || (0xFB1D..=0xFDFF).contains(&cp)
            || (0xFE70..=0xFEFF).contains(&cp)
            || (0x10800..=0x10FFF).contains(&cp)
            || (0x1E800..=0x1EFFF).contains(&cp)
        {
            return true;
        }
        if (0x0041..=0x005A).contains(&cp)
            || (0x0061..=0x007A).contains(&cp)
            || (0x00C0..=0x02AF).contains(&cp)
            || (0x0370..=0x058F).contains(&cp)
            || (0x0900..=0x1FFF).contains(&cp)
            || (0x2C00..=0xD7FF).contains(&cp)
            || (0xF900..=0xFAFF).contains(&cp)
        {
            return false;
        }
    }
    false
}

/// `dirname` adds the text direction as an entry of its own.
fn dirname(dom: &Document, n: NodeId, out: &mut EntryList) {
    if let Some(d) = dom.attribute(n, "dirname").filter(|d| !d.is_empty()) {
        let dir = ancestors(dom, n)
            .find_map(|a| match dom.attribute(a, "dir").map(|v| v.to_ascii_lowercase()).as_deref() {
                Some("rtl") => Some("rtl"),
                Some("ltr") => Some("ltr"),
                Some("auto") => {
                    let txt = match name(dom, a) {
                        Some("input") | Some("textarea") => value(dom, a),
                        _ => dom.text_content(a),
                    };
                    Some(if first_strong_is_rtl(&txt) { "rtl" } else { "ltr" })
                }
                _ => None,
            })
            .unwrap_or("ltr");
        out.push((d.to_string(), EntryValue::Text(dir.into())));
    }
}

/// Line breaks become CR LF pairs (HTML 4.10.21.8 "converting an entry list
/// to a list of name-value pairs", and the multipart algorithm).
fn crlf(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                out.push_str("\r\n");
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
            }
            '\n' => out.push_str("\r\n"),
            c => out.push(c),
        }
    }
    out
}

/// The `application/x-www-form-urlencoded` serialization of an entry list,
/// in `encoding`.
pub fn urlencoded(list: &EntryList, encoding: Encoding) -> String {
    list.iter().map(|(k, v)| format!("{}={}", urlencode(&crlf(k), encoding), urlencode(&crlf(v.as_text()), encoding))).collect::<Vec<_>>().join("&")
}

/// The `text/plain` serialization: one `name=value` line each.
pub fn text_plain(list: &EntryList) -> String {
    list.iter().map(|(k, v)| format!("{}={}\r\n", crlf(k), crlf(v.as_text()))).collect()
}

/// A boundary for `multipart/form-data` that the body does not contain.
pub fn new_boundary() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
    format!("----SlopFormBoundary{:016x}", h.finish())
}

/// The `multipart/form-data` body (RFC 7578, HTML 4.10.21.8): names and
/// file names escape `"` and line breaks as `%22`, `%0D`, `%0A`.
pub fn multipart(list: &EntryList, boundary: &str, encoding: Encoding) -> Vec<u8> {
    let escape = |s: &str| s.replace('\n', "%0A").replace('\r', "%0D").replace('"', "%22");
    let mut body = Vec::new();
    for (k, v) in list {
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"").as_bytes());
        body.extend_from_slice(&encoding.encode(&escape(&crlf(k))));
        body.push(b'"');
        match v {
            EntryValue::Text(t) => {
                body.extend_from_slice(b"\r\n\r\n");
                body.extend_from_slice(&encoding.encode(&crlf(t)));
            }
            EntryValue::File { filename, content_type, data } => {
                let ct = if content_type.is_empty() { "application/octet-stream" } else { content_type };
                body.extend_from_slice(b"; filename=\"");
                body.extend_from_slice(&encoding.encode(&escape(filename)));
                body.extend_from_slice(format!("\"\r\nContent-Type: {ct}\r\n\r\n").as_bytes());
                body.extend_from_slice(data);
            }
        }
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
}

/// A POST body for `list` in encoding `enctype` (as the `enctype` attribute
/// spells it; unknown values mean urlencoded), its text in `encoding`:
/// (content type, bytes).
pub fn encode_body(list: &EntryList, enctype: &str, encoding: Encoding) -> (String, Vec<u8>) {
    match enctype.trim().to_ascii_lowercase().as_str() {
        "multipart/form-data" => {
            let boundary = new_boundary();
            (format!("multipart/form-data; boundary={boundary}"), multipart(list, &boundary, encoding))
        }
        "text/plain" => ("text/plain".into(), encoding.encode(&text_plain(list))),
        _ => ("application/x-www-form-urlencoded".into(), urlencoded(list, encoding).into_bytes()),
    }
}

/// Is `form` free of constraint violations, or exempt from interactive
/// validation (`novalidate` on the form, `formnovalidate` on the submitter)?
/// Returns the first invalid control otherwise.
pub fn first_invalid(dom: &Document, form: NodeId, submitter: Option<NodeId>) -> Option<NodeId> {
    if dom.attribute(form, "novalidate").is_some() || submitter.is_some_and(|s| dom.attribute(s, "formnovalidate").is_some()) {
        return None;
    }
    validity::form_controls(dom, form).into_iter().find(|&c| validity::will_validate(dom, c) && !validity::validity(dom, c).valid())
}

/// Enter in a field of `form` (HTML 4.10.21.2 "Implicit submission"):
/// `Some(Some(button))` to click the form's default button (its first
/// submit button), `Some(None)` to submit without one, `None` to do nothing
/// (the default button is disabled, or there is no button and more than one
/// field that blocks implicit submission).
pub fn implicit_submission(dom: &Document, form: NodeId) -> Option<Option<NodeId>> {
    let controls = validity::form_controls(dom, form);
    if let Some(&button) = controls.iter().find(|&&c| is_submit_button(dom, c)) {
        return (!disabled(dom, button)).then_some(Some(button));
    }
    let blocking = controls
        .iter()
        .filter(|&&c| {
            name(dom, c) == Some("input")
                && matches!(
                    validity::input_type(dom, c).as_str(),
                    "text" | "search" | "url" | "tel" | "email" | "password" | "date" | "month" | "week" | "time" | "datetime-local" | "number"
                )
        })
        .count();
    (blocking <= 1).then_some(None)
}

/// Matches a `pattern` attribute against a value the way HTML says
/// (4.10.5.3.6): the whole value, as a JavaScript regular expression with the `v` flag.
pub fn pattern_matches(pattern: &str, value: &str) -> Option<bool> {
    let flags = slop_js::regex::Flags { unicode_sets: true, ..Default::default() };
    // Validate `pattern` on its own first so unbalanced parens like `a)(b`
    // cannot escape the wrapping `(?:...)` group (HTML 4.10.5.3.6).
    let raw: Vec<u16> = pattern.encode_utf16().collect();
    slop_js::regex::Regex::new(&raw, flags).ok()?;
    let source: Vec<u16> = format!("^(?:{pattern})$").encode_utf16().collect();
    let re = slop_js::regex::Regex::new(&source, flags).ok()?;
    let input: Vec<u16> = value.encode_utf16().collect();
    Some(matches!(re.match_at(&input, 0), Ok(Some(_))))
}

/// Lets `:invalid` and validation see `pattern` attributes.
pub fn install_pattern_matcher() {
    validity::set_pattern_matcher(pattern_matches);
}

/// The request submitting `form` makes. `None` for actions we cannot follow
/// (`mailto:`, `javascript:`, dialogs).
pub fn submission(dom: &Document, base: &Url, page: &Url, form: NodeId, submitter: Option<NodeId>) -> Option<Submission> {
    let document = crate::encoding::of_document(dom);
    let list = entry_list_in(dom, form, submitter, form_encoding(dom, form, document));
    submission_with(dom, base, page, form, submitter, list, document)
}

/// The request submitting `form` with entry list `list` makes (after a
/// script's `formdata` event changed it, say), from a document in
/// encoding `document`.
pub fn submission_with(dom: &Document, base: &Url, page: &Url, form: NodeId, submitter: Option<NodeId>, list: EntryList, document: Encoding) -> Option<Submission> {
    let attr = |n: &str| submitter.and_then(|s| dom.attribute(s, &format!("form{n}"))).or_else(|| dom.attribute(form, n));
    let action = attr("action").map(str::trim).filter(|a| !a.is_empty());
    let url = match action {
        Some(a) => crate::encoding::join(base, a, document).ok()?,
        None => page.clone(),
    };
    let encoding = form_encoding(dom, form, document);
    // The browser's own pages (about:settings) send their forms to themselves.
    let internal = url.scheme() == "about" && page.scheme() == "about";
    if !matches!(url.scheme(), "http" | "https" | "file") && !internal {
        return None;
    }
    let method = attr("method").unwrap_or("get").trim().to_ascii_lowercase();
    match method.as_str() {
        "post" => Some(Submission { url, post: Some(encode_body(&list, attr("enctype").unwrap_or(""), encoding)) }),
        "dialog" => None,
        _ => {
            // GET replaces the action URL's query.
            let mut text = url.without_fragment().to_string();
            if let Some(q) = text.find('?') {
                text.truncate(q);
            }
            let fragment = url.fragment().map(|f| format!("#{f}")).unwrap_or_default();
            Some(Submission { url: Url::parse(&format!("{text}?{}{fragment}", urlencoded(&list, encoding))).ok()?, post: None })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(dom: &Document, want: &str) -> NodeId {
        by_id(dom, want).unwrap()
    }

    #[test]
    fn clicks_and_submission() {
        let mut dom = slop_html::parse(
            "<form id=f action='/search?old=1#x'>
               <input id=q name=q value='rust lang'>
               <label for=c>Cats</label><input type=checkbox id=c name=pets value=cats>
               <input type=radio name=size value=s id=s checked><input type=radio name=size value=l id=l>
               <select name=sort id=sel><option>Best<option value=new>Newest</select>
               <textarea name=t id=t>a
b</textarea>
               <input type=hidden name=h value='x&y'>
               <input type=submit name=go value=Go id=go><button id=b name=btn value=1>B</button>
             </form>",
        );
        let label = dom.descendants(Document::ROOT).find(|&n| name(&dom, n) == Some("label")).unwrap();
        let [q, c, s_radio, l, sel, form, go, b] = ["q", "c", "s", "l", "sel", "f", "go", "b"].map(|n| id(&dom, n));
        assert_eq!(click(&mut dom, q), Action::Focus(q));
        assert_eq!(click(&mut dom, label), Action::Changed(c));
        assert_eq!(click(&mut dom, l), Action::Changed(l));
        assert!(!dom.is_checked(s_radio) && dom.is_checked(l));
        assert_eq!(click(&mut dom, sel), Action::Select(sel));
        assert_eq!(select_options(&dom, sel), vec![(0, "Best".into(), true), (1, "Newest".into(), false)]);
        assert!(set_select_option(&mut dom, sel, 1));
        set_value(&mut dom, q, "räksmörgås & co");
        assert_eq!(click(&mut dom, go), Action::Submit { form, submitter: Some(go) });
        let base = Url::parse("https://example.test/dir/").unwrap();
        let s = submission(&dom, &base, &base, form, Some(go)).unwrap();
        assert_eq!(
            s.url.to_string(),
            "https://example.test/search?q=r%C3%A4ksm%C3%B6rg%C3%A5s+%26+co&pets=cats&size=l&sort=new&t=a%0D%0Ab&h=x%26y&go=Go#x"
        );
        assert_eq!(s.post, None);
        // A button submits with its own name; method=post goes in the body.
        dom.set_attribute(form, "method", "POST");
        let s = submission(&dom, &base, &base, form, Some(b)).unwrap();
        // POST keeps the action URL as it is, fragment included.
        assert_eq!(s.url.to_string(), "https://example.test/search?old=1#x");
        let (kind, body) = s.post.unwrap();
        assert_eq!(kind, "application/x-www-form-urlencoded");
        assert!(String::from_utf8(body).unwrap().ends_with("&h=x%26y&btn=1"));
    }

    #[test]
    fn submissions_use_the_document_or_accept_charset_encoding() {
        let mut dom = slop_html::parse(
            "<form id=f action='/a?x=ß'><input name=q value='ß☃'><input type=hidden name=_charset_></form>
             <form id=g accept-charset='bogus shift_jis utf-8' method=post><input name=q value='日'><input type=hidden name=_charset_></form>
             <form id=h accept-charset='utf-16' method=post enctype=text/plain><input name=q value='日'></form>",
        );
        dom.encoding = slop_html::encoding::Encoding::Windows1252;
        let base = Url::parse("https://example.test/").unwrap();
        let s = submission(&dom, &base, &base, id(&dom, "f"), None).unwrap();
        assert_eq!(s.url.to_string(), "https://example.test/a?q=%DF%26%239731%3B&_charset_=windows-1252");
        let s = submission(&dom, &base, &base, id(&dom, "g"), None).unwrap();
        assert_eq!(s.post.unwrap().1, b"q=%93%FA&_charset_=Shift_JIS");
        let s = submission(&dom, &base, &base, id(&dom, "h"), None).unwrap();
        assert_eq!(s.post.unwrap().1, "q=日\r\n".as_bytes());
        let list = vec![("n".to_string(), EntryValue::Text("日☃".into()))];
        let body = multipart(&list, "B", Encoding::ShiftJis);
        assert!(body.windows(9).any(|w| w == b"\x93\xfa&#9731;"));
        // FormData sees UTF-8.
        assert_eq!(entry_list(&dom, id(&dom, "g"), None)[1].1.as_text(), "UTF-8");
    }

    #[test]
    fn encodings_selects_and_validation() {
        let mut dom = slop_html::parse(
            "<form id=f method=post enctype=multipart/form-data action=/up>
               <input name='a\"b' value='x
y'><input type=file name=doc><input type=hidden name=_charset_>
               <select name=m multiple><option selected>one<optgroup label=g><option selected value=2>two</option><option>three</optgroup>
                 <optgroup disabled><option selected>off</optgroup></select>
               <select name=s><option selected>first<option selected>last</select>
               <input type=image id=img>
               <input name=need required id=need>
             </form>",
        );
        let form = id(&dom, "f");
        let img = id(&dom, "img");
        let list = entry_list(&dom, form, Some(img));
        let names: Vec<&str> = list.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(names, ["a\"b", "doc", "_charset_", "m", "m", "s", "x", "y", "need"]);
        assert_eq!(list[2].1.as_text(), "UTF-8");
        assert_eq!((list[3].1.as_text(), list[4].1.as_text(), list[5].1.as_text()), ("one", "2", "last"));
        let body = String::from_utf8(multipart(&list, "BB", Encoding::Utf8)).unwrap();
        assert!(body.starts_with("--BB\r\nContent-Disposition: form-data; name=\"a%22b\"\r\n\r\nx\r\ny\r\n--BB\r\n"), "{body}");
        assert!(body.contains("name=\"doc\"; filename=\"\"\r\nContent-Type: application/octet-stream\r\n\r\n\r\n"));
        assert!(body.ends_with("--BB--\r\n"));
        assert_eq!(text_plain(&list[..1].to_vec()), "a\"b=x\r\ny\r\n");
        // The required field stops the submission until it has a value.
        let need = id(&dom, "need");
        assert_eq!(first_invalid(&dom, form, None), Some(need));
        dom.set_attribute(need, "value", "ok");
        assert_eq!(first_invalid(&dom, form, None), None);
        let base = Url::parse("https://example.test/").unwrap();
        let s = submission(&dom, &base, &base, form, None).unwrap();
        let (kind, _) = s.post.unwrap();
        assert!(kind.starts_with("multipart/form-data; boundary="));
        // Patterns are JavaScript regular expressions matched against the whole value.
        assert_eq!(pattern_matches("[a-z]+", "abc"), Some(true));
        assert_eq!(pattern_matches("[a-z]+", "abc1"), Some(false));
        assert_eq!(pattern_matches("a|b", "ab"), Some(false));
        assert_eq!(pattern_matches("(", "x"), None);
        assert_eq!(pattern_matches("a)(b", "de"), None);
        assert_eq!(pattern_matches("[(]", "x"), None);
        assert_eq!(pattern_matches(".", "\n"), Some(false));
    }

    #[test]
    fn implicit_submission_uses_the_default_button() {
        let dom = slop_html::parse(
            "<form id=a><input name=q><button type=button>No</button><input type=submit id=s1><input type=submit id=s2></form>
             <form id=b><input name=q></form>
             <form id=c><input name=q><input type=email name=e></form>
             <form id=d><input name=q><button id=off disabled>Go</button></form>",
        );
        assert_eq!(implicit_submission(&dom, id(&dom, "a")), Some(Some(id(&dom, "s1"))));
        assert_eq!(implicit_submission(&dom, id(&dom, "b")), Some(None));
        assert_eq!(implicit_submission(&dom, id(&dom, "c")), None, "two fields and no button");
        assert_eq!(implicit_submission(&dom, id(&dom, "d")), None, "a disabled default button");
    }

    #[test]
    fn file_picker_and_contenteditable() {
        let mut dom = slop_html::parse("<form id=f method=post enctype=multipart/form-data action=/up><input type=file id=fi name=up></form><div id=ce contenteditable=true><span id=inner>Hej</span></div>");
        let form = id(&dom, "f");
        let fi = id(&dom, "fi");
        let ce = id(&dom, "ce");
        let inner = id(&dom, "inner");
        assert_eq!(click(&mut dom, fi), Action::FilePicker(fi));
        set_files(fi, vec![SelectedFile { name: "hello.txt".into(), content_type: "text/plain".into(), data: b"hej!".to_vec() }]);
        let list = entry_list(&dom, form, None);
        let body = String::from_utf8(multipart(&list, "B", Encoding::Utf8)).unwrap();
        assert!(body.contains("filename=\"hello.txt\"\r\nContent-Type: text/plain\r\n\r\nhej!\r\n"), "{body}");
        set_files(fi, Vec::new());

        assert_eq!(click(&mut dom, inner), Action::Focus(ce));
        assert!(is_text_field(&dom, ce));
        assert!(is_multiline(&dom, ce));
        assert_eq!(value(&dom, ce), "Hej");
        set_value(&mut dom, ce, "Hej världen");
        assert_eq!(value(&dom, ce), "Hej världen");
    }

    #[test]
    fn user_edits_update_dirty_input_value_and_checkedness() {
        let mut dom = slop_html::parse("<form id=f action=/search><input id=q name=search><input id=cb type=checkbox name=ok></form>");
        let form = id(&dom, "f");
        let q = id(&dom, "q");
        let cb = id(&dom, "cb");
        // Script sets `.value = ""` and `.checked = false` (setting the dirty flags).
        dom.input_values.insert(q, String::new());
        dom.input_checked.insert(cb, false);
        // Typing updates the dirty value without clobbering the content attribute.
        set_value(&mut dom, q, "Göteborg");
        assert_eq!(value(&dom, q), "Göteborg");
        assert_eq!(dom.attribute(q, "value"), None);
        // Clicking updates dirty checkedness without mutating the `checked` attribute.
        assert_eq!(click(&mut dom, cb), Action::Changed(cb));
        assert!(dom.is_checked(cb));
        assert_eq!(dom.attribute(cb, "checked"), None);
        let list = entry_list(&dom, form, None);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].1.as_text(), "Göteborg");
        assert_eq!(list[1].1.as_text(), "on");
    }

    #[test]
    fn detects_insecure_http_form_submissions() {
        assert!(is_insecure_submission(&Url::parse("http://example.com/login").unwrap()));
        assert!(!is_insecure_submission(&Url::parse("https://example.com/login").unwrap()));
        assert!(!is_insecure_submission(&Url::parse("http://localhost:8080/login").unwrap()));
        assert!(!is_insecure_submission(&Url::parse("http://127.0.0.1:8080/login").unwrap()));
        assert!(!is_insecure_submission(&Url::parse("about:settings").unwrap()));
    }

    #[test]
    fn sequential_tab_order_respects_tabindex_disabled_hidden_and_wraps() {
        let dom = slop_html::parse(
            r#"
            <a id="a1" href="/one">One</a>
            <a id="nohref">Plain</a>
            <input id="hid" type="hidden">
            <input id="inp" type="text">
            <button id="dis" disabled>Off</button>
            <button id="pos2" tabindex="2">Second</button>
            <div id="neg" tabindex="-1">Skip</div>
            <div id="pos1" tabindex="1">First</div>
            <div hidden><button id="in_hidden">Hidden</button></div>
            <div inert><button id="in_inert">Inert</button></div>
            <dialog><button id="in_closed_dialog">Closed</button></dialog>
            <select id="sel"><option>A</option></select>
            <textarea id="ta"></textarea>
            <span id="zero" tabindex="0">Zero</span>
            "#,
        );
        let order: Vec<&str> = focusable_elements(&dom)
            .into_iter()
            .filter_map(|n| dom.attribute(n, "id"))
            .collect();
        assert_eq!(order, vec!["pos1", "pos2", "a1", "inp", "sel", "ta", "zero"]);

        let pos1 = id(&dom, "pos1");
        let pos2 = id(&dom, "pos2");
        let zero = id(&dom, "zero");
        let neg = id(&dom, "neg");

        // Forward and wrap.
        assert_eq!(next_focusable(&dom, None, false), Some(pos1));
        assert_eq!(next_focusable(&dom, Some(pos1), false), Some(pos2));
        assert_eq!(next_focusable(&dom, Some(zero), false), Some(pos1));

        // Backward and wrap.
        assert_eq!(next_focusable(&dom, None, true), Some(zero));
        assert_eq!(next_focusable(&dom, Some(pos1), true), Some(zero));
        assert_eq!(next_focusable(&dom, Some(pos2), true), Some(pos1));

        // From a programmatically focused tabindex="-1" node, Tab continues in DOM order.
        assert_eq!(next_focusable(&dom, Some(neg), false), Some(pos1));
    }

    #[test]
    fn login_form_detection_extraction_and_autofill() {
        let mut dom = slop_html::parse(
            r#"<form id="login" method="post" action="/signin">
                <input id="search" type="search" name="q">
                <input id="user" type="email" name="email" autocomplete="username">
                <input id="pw" type="password" name="password">
                <button type="submit">Log in</button>
               </form>"#,
        );
        assert!(has_login_form(&dom));
        assert!(extract_login_credentials(&dom, Some(id(&dom, "login"))).is_none());

        // Autofill empty fields.
        let filled = fill_login_form(&mut dom, "alice@example.com", "hunter2", false);
        assert_eq!(filled, vec![id(&dom, "user"), id(&dom, "pw")]);
        assert_eq!(value(&dom, id(&dom, "user")), "alice@example.com");
        assert_eq!(value(&dom, id(&dom, "pw")), "hunter2");

        // Non-overwrite autofill must not clobber already-filled inputs.
        let skipped = fill_login_form(&mut dom, "other@example.com", "otherpw", false);
        assert!(skipped.is_empty());
        assert_eq!(value(&dom, id(&dom, "user")), "alice@example.com");

        // Explicit overwrite autofill replaces values (e.g. account cycling).
        let replaced = fill_login_form(&mut dom, "bob@example.com", "newpass", true);
        assert_eq!(replaced, vec![id(&dom, "user"), id(&dom, "pw")]);
        assert_eq!(
            extract_login_credentials(&dom, Some(id(&dom, "login"))),
            Some(LoginCredentials { username: "bob@example.com".into(), password: "newpass".into() })
        );
    }
}
