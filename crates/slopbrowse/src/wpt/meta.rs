//! What a WPT file says about itself: reftest references, fuzziness,
//! timeouts, variants, multi-global metadata, and which files are tests at
//! all (after `tools/manifest/sourcefile.py`). Pure functions, no I/O.

/// A start tag: its lowercased name and attributes (names lowercased).
#[derive(Debug, Clone, PartialEq)]
pub struct Tag {
    pub name: String,
    pub attrs: Vec<(String, String)>,
}

impl Tag {
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }

    /// The local name: `h:link` and `html:link` (SVG and XHTML tests) are `link`.
    pub fn local(&self) -> &str {
        self.name.rsplit(':').next().unwrap_or(&self.name)
    }
}

/// The start tags of an HTML, XHTML or SVG document, in order. Comments,
/// CDATA sections and the contents of `<script>`, `<style>` and
/// `<textarea>` are skipped, so markup in strings does not count.
pub fn tags(source: &str) -> Vec<Tag> {
    let s = source.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(off) = source[i..].find('<') {
        i += off + 1;
        if source[i..].starts_with("!--") {
            i = source[i..].find("-->").map_or(s.len(), |e| i + e + 3);
            continue;
        }
        if source[i..].starts_with("![CDATA[") {
            i = source[i..].find("]]>").map_or(s.len(), |e| i + e + 3);
            continue;
        }
        if i >= s.len() || !s[i].is_ascii_alphabetic() {
            continue;
        }
        let start = i;
        while i < s.len() && !s[i].is_ascii_whitespace() && s[i] != b'>' && s[i] != b'/' {
            i += 1;
        }
        let name = source[start..i].to_ascii_lowercase();
        let mut attrs = Vec::new();
        let mut self_closing = false;
        loop {
            while i < s.len() && s[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= s.len() {
                break;
            }
            if s[i] == b'>' {
                i += 1;
                break;
            }
            if s[i] == b'/' {
                self_closing = s.get(i + 1) == Some(&b'>');
                i += 1;
                continue;
            }
            let ns = i;
            while i < s.len() && !s[i].is_ascii_whitespace() && !matches!(s[i], b'=' | b'>') && !(s[i] == b'/' && s.get(i + 1) == Some(&b'>')) {
                i += 1;
            }
            let attr = source[ns..i].to_ascii_lowercase();
            while i < s.len() && s[i].is_ascii_whitespace() {
                i += 1;
            }
            let mut value = String::new();
            if i < s.len() && s[i] == b'=' {
                i += 1;
                while i < s.len() && s[i].is_ascii_whitespace() {
                    i += 1;
                }
                if i < s.len() && (s[i] == b'"' || s[i] == b'\'') {
                    let q = s[i] as char;
                    i += 1;
                    let end = source[i..].find(q).map_or(s.len(), |e| i + e);
                    value = source[i..end].to_string();
                    i = (end + 1).min(s.len());
                } else {
                    let vs = i;
                    while i < s.len() && !s[i].is_ascii_whitespace() && s[i] != b'>' {
                        i += 1;
                    }
                    value = source[vs..i].to_string();
                }
            }
            if !attr.is_empty() {
                attrs.push((attr, unescape(&value)));
            }
        }
        let tag = Tag { name, attrs };
        let raw = matches!(tag.local(), "script" | "style" | "textarea");
        out.push(tag);
        if raw && !self_closing {
            let close = format!("</{}", out.last().unwrap().name);
            let lower = source[i..].to_ascii_lowercase();
            i = lower.find(&close).map_or(s.len(), |e| i + e);
        }
    }
    out
}

/// The common character references in attribute values.
fn unescape(v: &str) -> String {
    if !v.contains('&') {
        return v.to_string();
    }
    v.replace("&quot;", "\"").replace("&apos;", "'").replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

/// Allowed differences between a test's rendering and a reference's.
/// Both are inclusive ranges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fuzzy {
    pub max_difference: (u32, u32),
    pub total_pixels: (u32, u32),
}

impl Fuzzy {
    pub const EXACT: Fuzzy = Fuzzy { max_difference: (0, 0), total_pixels: (0, 0) };

    /// Whether renderings that differ this much count as equal: identical
    /// ones always do; others when both measures are within range.
    pub fn allows(&self, max_difference: u32, pixels: u32) -> bool {
        (max_difference == 0 && pixels == 0)
            || ((self.max_difference.0..=self.max_difference.1).contains(&max_difference) && (self.total_pixels.0..=self.total_pixels.1).contains(&pixels))
    }

    /// As a command-line argument: `maxDifference=a-b;totalPixels=c-d`.
    pub fn to_arg(&self) -> String {
        format!("maxDifference={}-{};totalPixels={}-{}", self.max_difference.0, self.max_difference.1, self.total_pixels.0, self.total_pixels.1)
    }
}

/// Parse a `<meta name=fuzzy>` content value: `[ref-url:]a[-b];c[-d]`, the
/// values optionally named `maxDifference=` and `totalPixels=`. Returns the
/// reference it is for, if prefixed, and the fuzziness.
pub fn parse_fuzzy(content: &str) -> Option<(Option<String>, Fuzzy)> {
    let content = content.trim();
    let (reference, values) = match content.rsplit_once(':') {
        Some((r, v)) => (Some(r.trim().to_string()), v),
        None => (None, content),
    };
    fn range(v: &str) -> Option<(u32, u32)> {
        let v = v.trim();
        match v.split_once('-') {
            Some((a, b)) => {
                let (a, b) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
                (a <= b).then_some((a, b))
            }
            None => v.parse().ok().map(|n| (n, n)),
        }
    }
    let (mut max_difference, mut total_pixels) = (None, None);
    let parts: Vec<&str> = values.split(';').map(str::trim).filter(|p| !p.is_empty()).collect();
    if parts.len() != 2 {
        return None;
    }
    for (i, part) in parts.iter().enumerate() {
        match part.split_once('=') {
            Some((name, v)) => match name.trim() {
                "maxDifference" => max_difference = Some(range(v)?),
                "totalPixels" => total_pixels = Some(range(v)?),
                _ => return None,
            },
            None if i == 0 => max_difference = Some(range(part)?),
            None => total_pixels = Some(range(part)?),
        }
    }
    Some((reference.filter(|r| !r.is_empty()), Fuzzy { max_difference: max_difference?, total_pixels: total_pixels? }))
}

/// A `<link rel=match>` or `rel=mismatch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reference {
    pub href: String,
    /// `match`, not `mismatch`.
    pub matching: bool,
}

/// What a test document declares about itself.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Meta {
    pub references: Vec<Reference>,
    /// `<meta name=fuzzy>`: the reference each is for (as written), if any.
    pub fuzzy: Vec<(Option<String>, Fuzzy)>,
    /// `<meta name=timeout content=long>`.
    pub long_timeout: bool,
    /// Loads `/resources/testharness.js`.
    pub testharness: bool,
    /// `<meta name=variant content="?...">`: query strings (or fragments)
    /// to run the test with, each a test of its own.
    pub variants: Vec<String>,
}

pub fn parse_meta(source: &str) -> Meta {
    let mut meta = Meta::default();
    for tag in tags(source) {
        match tag.local() {
            "link" => {
                let rel = tag.attr("rel").unwrap_or("").to_ascii_lowercase();
                let Some(href) = tag.attr("href").map(str::trim) else { continue };
                for r in rel.split_ascii_whitespace() {
                    if r == "match" || r == "mismatch" {
                        meta.references.push(Reference { href: href.to_string(), matching: r == "match" });
                    }
                }
            }
            "meta" => {
                let name = tag.attr("name").unwrap_or("").to_ascii_lowercase();
                let content = tag.attr("content").unwrap_or("");
                match name.as_str() {
                    "fuzzy" => meta.fuzzy.extend(parse_fuzzy(content)),
                    "timeout" => meta.long_timeout |= content.trim().eq_ignore_ascii_case("long"),
                    "variant" => {
                        let v = content.trim();
                        if v.starts_with('?') || v.starts_with('#') {
                            meta.variants.push(v.to_string());
                        }
                    }
                    _ => {}
                }
            }
            "script" => {
                if let Some(src) = tag.attr("src") {
                    let src = src.trim();
                    if src == "/resources/testharness.js" || src.ends_with("/resources/testharness.js") && !src.contains("://") {
                        meta.testharness = true;
                    }
                }
            }
            _ => {}
        }
    }
    meta
}

/// `// META: key=value` lines at the top of a `.any.js` / `.window.js` file.
pub fn script_metadata(source: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in source.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some(rest) = line.strip_prefix("//") else { break };
        let Some(rest) = rest.trim_start().strip_prefix("META:") else { continue };
        if let Some((k, v)) = rest.split_once('=') {
            out.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    out
}

/// Whether a multi-global test (`.any.js`) runs in a window, by its
/// `// META: global=` list (default: window and dedicated worker).
pub fn any_runs_in_window(metadata: &[(String, String)]) -> bool {
    let Some((_, globals)) = metadata.iter().find(|(k, _)| k == "global") else { return true };
    let mut window = false;
    for g in globals.split(',').map(str::trim) {
        match g {
            "window" | "default" => window = true,
            "!window" | "!default" => window = false,
            _ => {}
        }
    }
    window
}

/// Whether a multi-global test (`.any.js`) runs in a dedicated worker, by its
/// `// META: global=` list (default: window and dedicated worker).
pub fn any_runs_in_worker(metadata: &[(String, String)]) -> bool {
    let Some((_, globals)) = metadata.iter().find(|(k, _)| k == "global") else { return true };
    let mut worker = false;
    for g in globals.split(',').map(str::trim) {
        match g {
            "worker" | "dedicatedworker" | "default" => worker = true,
            "!worker" | "!dedicatedworker" | "!default" => worker = false,
            _ => {}
        }
    }
    worker
}

/// Whether a multi-global test (`.any.js`) runs in a shared worker, by its
/// `// META: global=` list (default is only window + dedicated worker; explicit
/// `worker` or `sharedworker` enables shared worker).
pub fn any_runs_in_sharedworker(metadata: &[(String, String)]) -> bool {
    let Some((_, globals)) = metadata.iter().find(|(k, _)| k == "global") else { return false };
    let mut shared = false;
    for g in globals.split(',').map(str::trim) {
        match g {
            "worker" | "sharedworker" => shared = true,
            "!worker" | "!sharedworker" => shared = false,
            _ => {}
        }
    }
    shared
}

/// The HTML page that runs a `.any.js` or `.window.js` test in a window,
/// as wptserve generates it. `script_url` is the test's own URL path.
pub fn wrapper_page(script_url: &str, metadata: &[(String, String)], any: bool) -> String {
    let esc = |v: &str| v.replace('&', "&amp;").replace('<', "&lt;").replace('"', "&quot;");
    let mut meta = String::new();
    let mut scripts = String::new();
    for (k, v) in metadata {
        match k.as_str() {
            "timeout" if v == "long" => meta.push_str("<meta name=\"timeout\" content=\"long\">\n"),
            "title" => meta.push_str(&format!("<title>{}</title>\n", esc(v))),
            "script" => scripts.push_str(&format!("<script src=\"{}\"></script>\n", esc(v))),
            _ => {}
        }
    }
    let global = if any {
        "<script>\nself.GLOBAL = {\n  isWindow: function() { return true; },\n  isWorker: function() { return false; },\n  isShadowRealm: function() { return false; },\n};\n</script>\n"
    } else {
        ""
    };
    format!(
        "<!doctype html>\n<meta charset=utf-8>\n{meta}{global}<script src=\"/resources/testharness.js\"></script>\n<script src=\"/resources/testharnessreport.js\"></script>\n{scripts}<div id=log></div>\n<script src=\"{}\"></script>\n",
        esc(script_url)
    )
}

/// The HTML page that runs a `.worker.js` or `.any.worker.js` test inside a
/// dedicated Worker via `fetch_tests_from_worker`, as wptserve generates it.
pub fn worker_wrapper_page(worker_script_url: &str, metadata: &[(String, String)]) -> String {
    let esc_html = |v: &str| v.replace('&', "&amp;").replace('<', "&lt;").replace('"', "&quot;");
    let esc_js = |v: &str| v.replace('\\', "\\\\").replace('"', "\\\"");
    let mut meta = String::new();
    for (k, v) in metadata {
        match k.as_str() {
            "timeout" if v == "long" => meta.push_str("<meta name=\"timeout\" content=\"long\">\n"),
            "title" => meta.push_str(&format!("<title>{}</title>\n", esc_html(v))),
            _ => {}
        }
    }
    format!(
        "<!doctype html>\n<meta charset=utf-8>\n{meta}<script src=\"/resources/testharness.js\"></script>\n<script src=\"/resources/testharnessreport.js\"></script>\n<div id=log></div>\n<script>\nfetch_tests_from_worker(new Worker(\"{}\" + location.search));\n</script>\n",
        esc_js(worker_script_url)
    )
}

/// The HTML page that runs a `.any.sharedworker.js` test inside a SharedWorker
/// via `fetch_tests_from_worker`, as wptserve generates it.
pub fn sharedworker_wrapper_page(worker_script_url: &str, metadata: &[(String, String)]) -> String {
    let esc_html = |v: &str| v.replace('&', "&amp;").replace('<', "&lt;").replace('"', "&quot;");
    let esc_js = |v: &str| v.replace('\\', "\\\\").replace('"', "\\\"");
    let mut meta = String::new();
    for (k, v) in metadata {
        match k.as_str() {
            "timeout" if v == "long" => meta.push_str("<meta name=\"timeout\" content=\"long\">\n"),
            "title" => meta.push_str(&format!("<title>{}</title>\n", esc_html(v))),
            _ => {}
        }
    }
    format!(
        "<!doctype html>\n<meta charset=utf-8>\n{meta}<script src=\"/resources/testharness.js\"></script>\n<script src=\"/resources/testharnessreport.js\"></script>\n<div id=log></div>\n<script>\nfetch_tests_from_worker(new SharedWorker(\"{}\" + location.search));\n</script>\n",
        esc_js(worker_script_url)
    )
}

/// The generated `.any.worker.js` bootstrap script for a `.any.js` test, as
/// wptserve serves it.
pub fn any_worker_script(script_url: &str, metadata: &[(String, String)]) -> String {
    let esc_js = |v: &str| v.replace('\\', "\\\\").replace('"', "\\\"");
    let mut out = String::from(
        "self.GLOBAL = {\n  isWindow: function() { return false; },\n  isWorker: function() { return true; },\n  isShadowRealm: function() { return false; },\n};\nimportScripts(\"/resources/testharness.js\");\n",
    );
    for (k, v) in metadata {
        if k == "script" {
            out.push_str(&format!("importScripts(\"{}\");\n", esc_js(v)));
        }
    }
    out.push_str(&format!("importScripts(\"{}\");\ndone();\n", esc_js(script_url)));
    out
}

/// The file name split as the WPT manifest does: the name without its
/// extension, the extension, the type flag (`foo-manual.html` → `manual`)
/// and the meta flags (`foo.https.any.js` → `https`, `any`).
pub struct NameParts<'a> {
    pub name: &'a str,
    pub ext: &'a str,
    pub type_flag: Option<&'a str>,
    pub meta_flags: Vec<&'a str>,
}

pub fn name_parts(filename: &str) -> NameParts<'_> {
    let (name, ext) = match filename.rfind('.') {
        Some(0) | None => (filename, ""),
        Some(i) => (&filename[..i], &filename[i..]),
    };
    let type_flag = name.rsplit_once('-').map(|(_, t)| t.split('.').next().unwrap_or(""));
    let meta_flags = name.split('.').skip(1).collect();
    NameParts { name, ext, type_flag, meta_flags }
}

/// `(^|[-_])(not)?ref[0-9]*([-_]|$)`: reference files by name.
pub fn is_reference_name(name: &str) -> bool {
    let b = name.as_bytes();
    let mut from = 0;
    while let Some(off) = name[from..].find("ref") {
        let at = from + off;
        from = at + 1;
        let mut start = at;
        if at >= 3 && &name[at - 3..at] == "not" && (at == 3 || matches!(b[at - 4], b'-' | b'_')) {
            start = at - 3;
        }
        let before_ok = start == 0 || matches!(b[start - 1], b'-' | b'_');
        let mut end = at + 3;
        while end < b.len() && b[end].is_ascii_digit() {
            end += 1;
        }
        let after_ok = end == b.len() || matches!(b[end], b'-' | b'_');
        if before_ok && after_ok {
            return true;
        }
    }
    false
}

/// Files that are never tests by where they are: `resources`, `support`
/// and `tools` directories, `reference` directories, the top-level
/// `common`, and the CSS archives. `rel` is relative to the WPT root,
/// with `/` separators.
pub fn in_non_test_dir(rel: &str) -> bool {
    let parts: Vec<&str> = rel.split('/').collect();
    let dirs = &parts[..parts.len().saturating_sub(1)];
    dirs.is_empty()
        || dirs[0] == "common"
        || dirs.iter().any(|d| matches!(*d, "resources" | "support" | "tools" | "reference"))
        || dirs.starts_with(&["css", "common"])
        || dirs.starts_with(&["css", "CSS2", "archive"])
        || dirs.starts_with(&["css21", "archive"])
}

/// What a file is, by its path alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileKind {
    /// A document to classify by its contents (`.html`, `.xhtml`, `.svg`…).
    Document,
    /// `.any.js`: runs in a window and/or dedicated worker through generated `.any.html` / `.any.worker.html`.
    AnyJs,
    /// `.window.js`: through a generated `.window.html`.
    WindowJs,
    /// `.worker.js`: runs in a dedicated worker through a generated `.worker.html`.
    WorkerJs,
    /// A test this runner cannot run, and why.
    Unsupported(&'static str),
    /// Not a test.
    NotATest,
}

pub fn file_kind(rel: &str) -> FileKind {
    if in_non_test_dir(rel) {
        return FileKind::NotATest;
    }
    let filename = rel.rsplit('/').next().unwrap_or(rel);
    let parts = name_parts(filename);
    if is_reference_name(parts.name) || filename.starts_with('.') {
        return FileKind::NotATest;
    }
    let flags = &parts.meta_flags;
    let js = parts.ext == ".js";
    let document = matches!(parts.ext, ".html" | ".htm" | ".xhtml" | ".xht" | ".svg");
    if !js && !document {
        return FileKind::NotATest;
    }
    if js && !flags.iter().any(|f| matches!(*f, "any" | "window" | "worker" | "serviceworker" | "sharedworker" | "extension")) {
        return FileKind::NotATest;
    }
    if parts.type_flag == Some("manual") {
        return FileKind::Unsupported("manual test");
    }
    if parts.type_flag == Some("print") || flags.contains(&"print") {
        return FileKind::Unsupported("print reftest");
    }
    // With SLOP_WPT_HTTPS_LOCAL set, `.https.` tests run over the loopback
    // server's plain HTTP: 127.0.0.1 is a potentially trustworthy origin
    // (Secure Contexts §3.2), so the page is a secure context all the same.
    let https_local = std::env::var_os("SLOP_WPT_HTTPS_LOCAL").is_some();
    if flags.iter().any(|f| matches!(*f, "h2" | "www") || (*f == "https" && !https_local)) {
        return FileKind::Unsupported("needs https or another host");
    }
    if js {
        return if flags.contains(&"any") {
            FileKind::AnyJs
        } else if flags.contains(&"window") {
            FileKind::WindowJs
        } else if flags.contains(&"worker") {
            FileKind::WorkerJs
        } else {
            FileKind::Unsupported("worker test")
        };
    }
    FileKind::Document
}

/// Whether a document is a crash test: `-crash` in its name, or in a
/// `crashtests` directory.
pub fn is_crashtest(rel: &str) -> bool {
    let filename = rel.rsplit('/').next().unwrap_or(rel);
    name_parts(filename).type_flag == Some("crash") || rel.split('/').any(|d| d == "crashtests")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_references_and_metadata() {
        let src = r#"<!DOCTYPE html>
            <link rel="help" href="https://drafts.csswg.org/">
            <link rel=match href="reference/green-ref.html">
            <LINK REL='mismatch' href='red-notref.html'>
            <meta name="fuzzy" content="maxDifference=0-2;totalPixels=0-100">
            <meta name=fuzzy content="red-notref.html:3;4-5">
            <meta name=timeout content=long>
            <meta name="variant" content="?1-10">
            <!-- <link rel=match href=commented.html> -->
            <script>document.write('<link rel=match href=scripted.html>')</script>
            <script src="/resources/testharness.js"></script>"#;
        let m = parse_meta(src);
        assert_eq!(
            m.references,
            vec![Reference { href: "reference/green-ref.html".into(), matching: true }, Reference { href: "red-notref.html".into(), matching: false }]
        );
        assert_eq!(m.fuzzy[0], (None, Fuzzy { max_difference: (0, 2), total_pixels: (0, 100) }));
        assert_eq!(m.fuzzy[1], (Some("red-notref.html".into()), Fuzzy { max_difference: (3, 3), total_pixels: (4, 5) }));
        assert!(m.long_timeout);
        assert!(m.testharness);
        assert_eq!(m.variants, vec!["?1-10".to_string()]);
    }

    #[test]
    fn svg_and_xhtml_references() {
        let src = r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:h="http://www.w3.org/1999/xhtml">
            <h:link rel="match" href="ref.svg"/><rect width="10" height="10"/></svg>"#;
        assert_eq!(parse_meta(src).references, vec![Reference { href: "ref.svg".into(), matching: true }]);
        assert!(!parse_meta(src).testharness);
    }

    #[test]
    fn fuzzy_forms() {
        let f = |s| parse_fuzzy(s).map(|(_, f)| f);
        assert_eq!(f("15;300"), Some(Fuzzy { max_difference: (15, 15), total_pixels: (300, 300) }));
        assert_eq!(f("maxDifference=10-15;totalPixels=200-300"), Some(Fuzzy { max_difference: (10, 15), total_pixels: (200, 300) }));
        assert_eq!(f("totalPixels=0-5; maxDifference=1"), Some(Fuzzy { max_difference: (1, 1), total_pixels: (0, 5) }));
        assert_eq!(parse_fuzzy("option1-ref.html:10-15;200-300").unwrap().0.as_deref(), Some("option1-ref.html"));
        assert_eq!(f("15"), None);
        assert_eq!(f("a;b"), None);
        assert_eq!(f("5-2;1"), None);
        let fz = f("1-3;10-20").unwrap();
        assert!(fz.allows(0, 0), "identical always matches");
        assert!(fz.allows(2, 15));
        assert!(!fz.allows(4, 15));
        assert!(!fz.allows(2, 5));
        assert!(Fuzzy::EXACT.allows(0, 0) && !Fuzzy::EXACT.allows(1, 1));
        assert_eq!(parse_fuzzy(&fz.to_arg()).unwrap().1, fz);
    }

    #[test]
    fn script_metadata_and_wrappers() {
        let src = "// META: title=Blob <ctor>\n// META: global=window,worker\n// META: script=support.js\n// META: timeout=long\n\n'use strict';\n// META: script=late.js\n";
        let m = script_metadata(src);
        assert_eq!(m.len(), 4);
        assert!(any_runs_in_window(&m));
        assert!(!any_runs_in_window(&[("global".into(), "worker,jsshell".into())]));
        assert!(!any_runs_in_window(&[("global".into(), "default,!window".into())]));
        assert!(any_runs_in_window(&[]));
        let page = wrapper_page("/x/a.any.js", &m, true);
        assert!(page.contains("<title>Blob &lt;ctor></title>"));
        assert!(page.contains("<script src=\"support.js\"></script>"));
        assert!(page.contains("<meta name=\"timeout\" content=\"long\">"));
        assert!(page.contains("self.GLOBAL"));
        assert!(page.ends_with("<script src=\"/x/a.any.js\"></script>\n"));
        assert!(!wrapper_page("/x/a.window.js", &m, false).contains("GLOBAL"));
    }

    #[test]
    fn which_files_are_tests() {
        assert_eq!(file_kind("css/css-flexbox/align-content-001.htm"), FileKind::Document);
        assert_eq!(file_kind("dom/nodes/Node-cloneNode.html"), FileKind::Document);
        assert_eq!(file_kind("css/css-flexbox/reference/align-content-001-ref.htm"), FileKind::NotATest);
        assert_eq!(file_kind("css/css-flexbox/align-content-001-ref.html"), FileKind::NotATest);
        assert_eq!(file_kind("css/x/notref-1.html"), FileKind::NotATest);
        assert_eq!(file_kind("css/x/ref_2.html"), FileKind::NotATest);
        assert_eq!(file_kind("css/x/refined.html"), FileKind::Document);
        assert_eq!(file_kind("css/x/preference.html"), FileKind::Document);
        assert_eq!(file_kind("dom/nodes/resources/helper.html"), FileKind::NotATest);
        assert_eq!(file_kind("html/x/support/frame.html"), FileKind::NotATest);
        assert_eq!(file_kind("common/blank.html"), FileKind::NotATest);
        assert_eq!(file_kind("index.html"), FileKind::NotATest);
        assert_eq!(file_kind("dom/x/y.any.js"), FileKind::AnyJs);
        assert_eq!(file_kind("dom/x/y.window.js"), FileKind::WindowJs);
        assert_eq!(file_kind("dom/x/y.worker.js"), FileKind::WorkerJs);
        assert!(matches!(file_kind("dom/x/y.serviceworker.js"), FileKind::Unsupported(_)));
        assert_eq!(file_kind("dom/x/helper.js"), FileKind::NotATest);
        assert!(matches!(file_kind("dom/x/y.https.html"), FileKind::Unsupported(_)));
        assert!(matches!(file_kind("dom/x/y-manual.html"), FileKind::Unsupported(_)));
        assert_eq!(file_kind("dom/x/y.css"), FileKind::NotATest);
        assert!(is_crashtest("css/x/crashtests/a.html"));
        assert!(is_crashtest("css/x/a-crash.html"));
        assert!(!is_crashtest("css/x/a.html"));
    }

    #[test]
    fn name_flags() {
        let p = name_parts("foo-manual.https.any.js");
        assert_eq!((p.name, p.ext, p.type_flag), ("foo-manual.https.any", ".js", Some("manual")));
        assert_eq!(p.meta_flags, vec!["https", "any"]);
    }
}
