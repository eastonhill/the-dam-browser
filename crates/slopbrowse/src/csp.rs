//! Content Security Policy (CSP), `X-Frame-Options`, and scheme boundary checks.
//!
//! Enforces:
//! - `file:` / internal `about:` URL isolation (web pages may never load or
//!   navigate to local `file:` URLs or browser-internal `about:` pages).
//! - `X-Frame-Options` (`DENY`, `SAMEORIGIN`) and CSP `frame-ancestors` for
//!   nested `<iframe>` documents.
//! - CSP fetch & document directives (`default-src`, `script-src`,
//!   `script-src-elem`, `script-src-attr`, `style-src`, `style-src-elem`,
//!   `style-src-attr`, `img-src`, `connect-src`, `font-src`, `frame-src`,
//!   `child-src`, `object-src`, `worker-src`, `base-uri`, `form-action`,
//!   `require-trusted-types-for`, `trusted-types`) and `upgrade-insecure-requests`.

use slop_html::Document;
use slop_net::Headers;
use slop_url::Url;

/// Whether a document at `document_url` is allowed to load or navigate to `target`
/// across scheme boundaries (independent of CSP).
///
/// - `file:` targets are only reachable from `file:` documents.
/// - Browser-internal `about:` pages (everything except `about:blank` and
///   `about:srcdoc`) are only reachable from `about:` documents or direct user
///   navigation.
pub fn may_request_url(document_url: &Url, target: &Url) -> bool {
    match target.scheme() {
        "file" => document_url.scheme() == "file",
        "about" => {
            if document_url.scheme() == "about" {
                return true;
            }
            let path = target.path().trim();
            path.eq_ignore_ascii_case("blank") || path.eq_ignore_ascii_case("srcdoc") || path.is_empty()
        }
        _ => true,
    }
}

/// Parsed `Cross-Origin-Opener-Policy` (COOP) header.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Coop {
    #[default]
    UnsafeNone,
    SameOriginAllowPopups,
    SameOrigin,
}

impl Coop {
    pub fn from_headers(headers: &Headers) -> Self {
        let mut policy = Self::UnsafeNone;
        for raw in headers.get_all("cross-origin-opener-policy") {
            let token = raw.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
            match token.as_str() {
                "same-origin" => policy = Self::SameOrigin,
                "same-origin-allow-popups" => policy = Self::SameOriginAllowPopups,
                "unsafe-none" => policy = Self::UnsafeNone,
                _ => {}
            }
        }
        policy
    }

    /// Whether navigating from `from_url` with `from_coop` to `to_url` with
    /// `to_coop` must isolate the browsing context group (severing `opener`).
    #[allow(dead_code)]
    pub fn requires_browsing_context_group_switch(from_coop: Self, from_url: &Url, to_coop: Self, to_url: &Url) -> bool {
        if from_coop == Self::UnsafeNone && to_coop == Self::UnsafeNone {
            return false;
        }
        if from_coop != to_coop {
            return true;
        }
        !same_origin(from_url, to_url)
    }
}

/// Parsed `Cross-Origin-Embedder-Policy` (COEP) header.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Coep {
    #[default]
    UnsafeNone,
    RequireCorp,
    Credentialless,
}

impl Coep {
    pub fn from_headers(headers: &Headers) -> Self {
        let mut policy = Self::UnsafeNone;
        for raw in headers.get_all("cross-origin-embedder-policy") {
            let token = raw.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
            match token.as_str() {
                "require-corp" => policy = Self::RequireCorp,
                "credentialless" => policy = Self::Credentialless,
                "unsafe-none" => policy = Self::UnsafeNone,
                _ => {}
            }
        }
        policy
    }

    /// Whether a subresource response `resp_headers` from `resource_url` is
    /// allowed to load inside a document at `document_url` under this COEP.
    ///
    /// Under `COEP: require-corp`, cross-origin responses must either opt in
    /// via `Cross-Origin-Resource-Policy: cross-origin` (or `same-site` when
    /// same-site) or carry a valid `Access-Control-Allow-Origin` header.
    pub fn allows_subresource(self, document_url: &Url, resource_url: &Url, resp_headers: &Headers) -> bool {
        if !Corp::from_headers(resp_headers).allows(document_url, resource_url) {
            return false;
        }
        if self != Self::RequireCorp || same_origin(document_url, resource_url) {
            return true;
        }
        if matches!(resource_url.scheme(), "data" | "blob") {
            return true;
        }
        match Corp::from_headers(resp_headers) {
            Corp::CrossOrigin => true,
            Corp::SameSite => same_site_urls(document_url, resource_url),
            Corp::SameOrigin => false,
            Corp::None => {
                // Allowed if CORS explicitly authorized the embedding origin.
                if let Some(acao) = resp_headers.get("access-control-allow-origin") {
                    let v = acao.trim();
                    v == "*" || v.eq_ignore_ascii_case(&document_url.origin())
                } else {
                    false
                }
            }
        }
    }
}

/// Parsed `Cross-Origin-Resource-Policy` (CORP) header.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Corp {
    #[default]
    None,
    SameOrigin,
    SameSite,
    CrossOrigin,
}

impl Corp {
    pub fn from_headers(headers: &Headers) -> Self {
        let mut policy = Self::None;
        for raw in headers.get_all("cross-origin-resource-policy") {
            match raw.trim().to_ascii_lowercase().as_str() {
                "same-origin" => policy = Self::SameOrigin,
                "same-site" => policy = Self::SameSite,
                "cross-origin" => policy = Self::CrossOrigin,
                _ => {}
            }
        }
        policy
    }

    pub fn allows(self, requester_url: &Url, resource_url: &Url) -> bool {
        match self {
            Self::None | Self::CrossOrigin => true,
            Self::SameOrigin => same_origin(requester_url, resource_url),
            Self::SameSite => same_site_urls(requester_url, resource_url),
        }
    }
}

fn same_site_urls(a: &Url, b: &Url) -> bool {
    if a.scheme() != b.scheme() {
        return false;
    }
    match (a.host(), b.host()) {
        (Some(ha), Some(hb)) => slop_net::site(ha) == slop_net::site(hb),
        _ => false,
    }
}

/// Parsed `<iframe sandbox="...">` attribute flags (HTML §4.8.5).
///
/// When `sandbox` attribute is absent, all capabilities are allowed (`unrestricted`).
/// When present (even empty: `<iframe sandbox>`), every capability starts
/// disabled and the document gets an opaque `"null"` origin unless
/// `allow-same-origin` is explicitly listed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IframeSandbox {
    pub sandboxed: bool,
    pub allow_scripts: bool,
    pub allow_same_origin: bool,
    pub allow_forms: bool,
    pub allow_popups: bool,
    pub allow_top_navigation: bool,
    pub allow_modals: bool,
    pub allow_downloads: bool,
}

impl Default for IframeSandbox {
    fn default() -> Self {
        Self::unrestricted()
    }
}

impl IframeSandbox {
    pub const fn unrestricted() -> Self {
        Self {
            sandboxed: false,
            allow_scripts: true,
            allow_same_origin: true,
            allow_forms: true,
            allow_popups: true,
            allow_top_navigation: true,
            allow_modals: true,
            allow_downloads: true,
        }
    }

    /// Parse the optional `sandbox` attribute value from an `<iframe>` element.
    pub fn from_attr(attr: Option<&str>) -> Self {
        let Some(raw) = attr else {
            return Self::unrestricted();
        };
        let mut s = Self {
            sandboxed: true,
            allow_scripts: false,
            allow_same_origin: false,
            allow_forms: false,
            allow_popups: false,
            allow_top_navigation: false,
            allow_modals: false,
            allow_downloads: false,
        };
        for token in raw.split_ascii_whitespace() {
            match token.to_ascii_lowercase().as_str() {
                "allow-scripts" => s.allow_scripts = true,
                "allow-same-origin" => s.allow_same_origin = true,
                "allow-forms" => s.allow_forms = true,
                "allow-popups" | "allow-popups-to-escape-sandbox" => s.allow_popups = true,
                "allow-top-navigation" | "allow-top-navigation-by-user-activation" => s.allow_top_navigation = true,
                "allow-modals" => s.allow_modals = true,
                "allow-downloads" => s.allow_downloads = true,
                _ => {}
            }
        }
        s
    }

    /// Whether this sandboxed iframe must have an opaque `"null"` origin.
    pub const fn is_opaque_origin(self) -> bool {
        self.sandboxed && !self.allow_same_origin
    }
}

/// Extract `<meta name="referrer" content="...">` policy from a parsed HTML DOM.
pub fn meta_referrer_policy(dom: &Document) -> Option<slop_net::ReferrerPolicy> {
    let mut chosen = None;
    for node in dom.descendants(Document::ROOT) {
        let Some(el) = dom.element(node) else { continue };
        if !el.is_html("meta") {
            continue;
        }
        if el.attr("name").is_some_and(|v| v.trim().eq_ignore_ascii_case("referrer"))
            && let Some(content) = el.attr("content")
            && let Some(p) = slop_net::ReferrerPolicy::parse_meta(content)
        {
            chosen = Some(p);
        }
    }
    chosen
}

/// Parsed `X-Frame-Options` policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XFrameOptions {
    Allow,
    SameOrigin,
    Deny,
}

impl XFrameOptions {
    pub fn from_headers(headers: &Headers) -> Self {
        let mut policy = XFrameOptions::Allow;
        for raw in headers.get_all("x-frame-options") {
            for part in raw.split(',') {
                let token = part.trim().to_ascii_uppercase();
                match token.as_str() {
                    "DENY" => return XFrameOptions::Deny,
                    "SAMEORIGIN" => policy = XFrameOptions::SameOrigin,
                    _ => {}
                }
            }
        }
        policy
    }

    pub fn allows(self, frame_url: &Url, ancestor_url: &Url) -> bool {
        match self {
            XFrameOptions::Allow => true,
            XFrameOptions::Deny => false,
            XFrameOptions::SameOrigin => same_origin(frame_url, ancestor_url),
        }
    }
}

/// CSP3 §2.2: Policy disposition (`enforce` vs `report`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Disposition {
    #[default]
    Enforce,
    Report,
}

impl Disposition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Enforce => "enforce",
            Self::Report => "report",
        }
    }
}

/// Structured CSP3 violation record (CSP3 §2.3 & §5.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CspViolation {
    pub document_uri: String,
    pub referrer: String,
    pub blocked_uri: String,
    pub effective_directive: String,
    pub violated_directive: String,
    pub original_policy: String,
    pub disposition: Disposition,
    pub status_code: u16,
    pub source_file: String,
    pub line_number: u32,
    pub column_number: u32,
    pub sample: String,
    pub report_uris: Vec<String>,
}

impl CspViolation {
    /// Serialize this violation as a CSP3 `application/csp-report` JSON payload.
    pub fn to_report_json(&self) -> String {
        let esc = |s: &str| -> String {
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
                        use std::fmt::Write;
                        let _ = write!(out, "\\u{:04x}", c as u32);
                    }
                    c => out.push(c),
                }
            }
            out.push('"');
            out
        };
        format!(
            "{{\"csp-report\":{{\"document-uri\":{},\"referrer\":{},\"violated-directive\":{},\"effective-directive\":{},\"original-policy\":{},\"disposition\":{},\"blocked-uri\":{},\"status-code\":{},\"script-sample\":{},\"source-file\":{},\"line-number\":{},\"column-number\":{}}}}}",
            esc(&self.document_uri),
            esc(&self.referrer),
            esc(&self.violated_directive),
            esc(&self.effective_directive),
            esc(&self.original_policy),
            esc(self.disposition.as_str()),
            esc(&self.blocked_uri),
            self.status_code,
            esc(&self.sample),
            esc(&self.source_file),
            self.line_number,
            self.column_number,
        )
    }
}

/// Parsed Content-Security-Policy collection (multiple headers / meta tags are
/// intersected per CSP3: every policy must allow a request), along with
/// document-level `COOP` and `COEP` headers.
#[derive(Clone, Debug, Default)]
pub struct Csp {
    policies: Vec<Policy>,
    coop: Coop,
    coep: Coep,
    referrer_policy: slop_net::ReferrerPolicy,
}

#[derive(Clone, Debug, Default)]
struct Policy {
    disposition: Disposition,
    from_header: bool,
    raw: String,
    report_uris: Vec<String>,
    default_src: Option<Vec<Source>>,
    script_src: Option<Vec<Source>>,
    script_src_elem: Option<Vec<Source>>,
    script_src_attr: Option<Vec<Source>>,
    style_src: Option<Vec<Source>>,
    style_src_elem: Option<Vec<Source>>,
    style_src_attr: Option<Vec<Source>>,
    img_src: Option<Vec<Source>>,
    connect_src: Option<Vec<Source>>,
    font_src: Option<Vec<Source>>,
    media_src: Option<Vec<Source>>,
    frame_src: Option<Vec<Source>>,
    child_src: Option<Vec<Source>>,
    object_src: Option<Vec<Source>>,
    worker_src: Option<Vec<Source>>,
    base_uri: Option<Vec<Source>>,
    form_action: Option<Vec<Source>>,
    frame_ancestors: Option<Vec<Source>>,
    sandbox: Option<IframeSandbox>,
    require_trusted_types_for: Option<Vec<String>>,
    trusted_types: Option<TrustedTypesDirective>,
    upgrade_insecure_requests: bool,
}

#[derive(Clone, Debug, Default)]
struct TrustedTypesDirective {
    allow_none: bool,
    allow_all: bool,
    allow_duplicates: bool,
    names: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Source {
    None,
    SelfOrigin,
    UnsafeInline,
    UnsafeEval,
    WasmUnsafeEval,
    UnsafeHashes,
    StrictDynamic,
    TrustedTypesEval,
    ReportSample,
    Wildcard,
    Nonce(String),
    Hash { algo: HashAlgo, b64: String },
    Scheme(String),
    Host {
        scheme: Option<String>,
        host: String,
        wildcard_subdomains: bool,
        port: Option<PortMatch>,
        path: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HashAlgo {
    Sha256,
    Sha384,
    Sha512,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PortMatch {
    Any,
    Exact(u16),
}

impl Csp {
    /// Parse all `Content-Security-Policy`, `Content-Security-Policy-Report-Only`,
    /// `COOP`, `COEP`, and `Referrer-Policy` headers from an HTTP response.
    pub fn from_headers(headers: &Headers) -> Self {
        let mut csp = Csp {
            policies: Vec::new(),
            coop: Coop::from_headers(headers),
            coep: Coep::from_headers(headers),
            referrer_policy: slop_net::ReferrerPolicy::from_headers(headers).unwrap_or_default(),
        };
        for header in headers.get_all("content-security-policy") {
            for raw_policy in header.split(',') {
                if let Some(p) = parse_policy(raw_policy, true, Disposition::Enforce) {
                    csp.policies.push(p);
                }
            }
        }
        for header in headers.get_all("content-security-policy-report-only") {
            for raw_policy in header.split(',') {
                if let Some(p) = parse_policy(raw_policy, true, Disposition::Report) {
                    csp.policies.push(p);
                }
            }
        }
        csp
    }

    #[allow(dead_code)]
    pub fn coop(&self) -> Coop {
        self.coop
    }

    pub fn coep(&self) -> Coep {
        self.coep
    }

    pub fn referrer_policy(&self) -> slop_net::ReferrerPolicy {
        self.referrer_policy
    }

    pub fn set_referrer_policy(&mut self, policy: slop_net::ReferrerPolicy) {
        self.referrer_policy = policy;
    }

    /// Parse raw `Content-Security-Policy` and `Content-Security-Policy-Report-Only`
    /// header strings (e.g. for same-origin subdocuments).
    pub fn from_raw_headers(enforced: &str, report_only: &str) -> Self {
        let mut csp = Csp::default();
        if !enforced.is_empty() {
            for raw_policy in enforced.split(',') {
                if let Some(p) = parse_policy(raw_policy, true, Disposition::Enforce) {
                    csp.policies.push(p);
                }
            }
        }
        if !report_only.is_empty() {
            for raw_policy in report_only.split(',') {
                if let Some(p) = parse_policy(raw_policy, true, Disposition::Report) {
                    csp.policies.push(p);
                }
            }
        }
        csp
    }

    /// True if any policy (enforced or report-only) is present.
    pub fn has_any_policy(&self) -> bool {
        !self.policies.is_empty()
    }

    /// True if at least one policy was delivered via HTTP response headers
    /// (HTML §4.12.1.3 / CSP3 nonce hiding only applies to header-delivered policies).
    pub fn has_header_policy(&self) -> bool {
        self.policies.iter().any(|p| p.from_header)
    }

    /// Merged `sandbox` directive from enforced header policies, if any.
    #[allow(dead_code)]
    pub fn sandbox(&self) -> Option<IframeSandbox> {
        let mut merged: Option<IframeSandbox> = None;
        for p in &self.policies {
            if p.disposition != Disposition::Enforce {
                continue;
            }
            if let Some(sb) = p.sandbox {
                merged = Some(match merged {
                    None => sb,
                    Some(prev) => IframeSandbox {
                        sandboxed: prev.sandboxed || sb.sandboxed,
                        allow_scripts: prev.allow_scripts && sb.allow_scripts,
                        allow_same_origin: prev.allow_same_origin && sb.allow_same_origin,
                        allow_forms: prev.allow_forms && sb.allow_forms,
                        allow_popups: prev.allow_popups && sb.allow_popups,
                        allow_top_navigation: prev.allow_top_navigation && sb.allow_top_navigation,
                        allow_modals: prev.allow_modals && sb.allow_modals,
                        allow_downloads: prev.allow_downloads && sb.allow_downloads,
                    },
                });
            }
        }
        merged
    }

    /// Parse a `<meta http-equiv="Content-Security-Policy" content="...">` value
    /// and append its enforced policies. Per CSP3 §3.1, `frame-ancestors`,
    /// `report-uri`, and `sandbox` are ignored in `<meta>` tags.
    pub fn add_meta_policy(&mut self, content: &str) {
        for raw_policy in content.split(',') {
            if let Some(p) = parse_policy(raw_policy, false, Disposition::Enforce) {
                self.policies.push(p);
            }
        }
    }

    /// Parse `<meta http-equiv="Content-Security-Policy" content="...">` and
    /// `<meta name="referrer" content="...">` policies.
    /// Per CSP3 §3.1, `Content-Security-Policy-Report-Only`, `frame-ancestors`,
    /// `report-uri`, and `sandbox` are ignored in `<meta>` tags, and CSP `<meta>`
    /// elements outside `<head>` are ignored.
    pub fn add_meta_policies(&mut self, dom: &Document) {
        if let Some(rp) = meta_referrer_policy(dom) {
            self.referrer_policy = rp;
        }
        for node in dom.descendants(Document::ROOT) {
            let Some(el) = dom.element(node) else { continue };
            if !el.is_html("meta") {
                continue;
            }
            let is_csp = el
                .attr("http-equiv")
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("content-security-policy"));
            if !is_csp {
                continue;
            }
            if !is_in_head(dom, node) {
                continue;
            }
            if let Some(content) = el.attr("content") {
                self.add_meta_policy(content);
            }
        }
    }

    /// True if any enforced policy enables `upgrade-insecure-requests`.
    pub fn upgrades_insecure(&self) -> bool {
        self.policies
            .iter()
            .any(|p| p.disposition == Disposition::Enforce && p.upgrade_insecure_requests)
    }

    /// Upgrade `http:` -> `https:` and `ws:` -> `wss:` when `upgrade-insecure-requests` is active.
    pub fn upgrade_url(&self, url: &Url) -> Url {
        if !self.upgrades_insecure() {
            return url.clone();
        }
        let s = url.to_string();
        if let Some(rest) = s.strip_prefix("http://") {
            if let Ok(u) = Url::parse(&format!("https://{rest}")) {
                return u;
            }
        } else if let Some(rest) = s.strip_prefix("ws://") {
            if let Ok(u) = Url::parse(&format!("wss://{rest}")) {
                return u;
            }
        }
        url.clone()
    }

    /// Whether a document with `headers` at `frame_url` may be framed by `ancestor_url`.
    /// Checks enforced CSP `frame-ancestors` (if present, superseding `X-Frame-Options`)
    /// and falls back to `X-Frame-Options`.
    pub fn allows_framing(headers: &Headers, frame_url: &Url, ancestor_url: &Url) -> bool {
        let csp = Csp::from_headers(headers);
        let has_enforced_frame_ancestors = csp
            .policies
            .iter()
            .any(|p| p.disposition == Disposition::Enforce && p.frame_ancestors.is_some());
        if has_enforced_frame_ancestors {
            return csp.allows_frame_ancestor(frame_url, ancestor_url);
        }
        XFrameOptions::from_headers(headers).allows(frame_url, ancestor_url)
    }

    pub fn allows_frame_ancestor(&self, frame_url: &Url, ancestor_url: &Url) -> bool {
        self.policies.iter().all(|p| {
            if p.disposition != Disposition::Enforce {
                return true;
            }
            let Some(list) = &p.frame_ancestors else { return true };
            matches_url_list(list, frame_url, ancestor_url)
        })
    }

    pub fn allows_script_url(&self, doc_url: &Url, target: &Url, nonce: Option<&str>) -> bool {
        self.check_script_url(doc_url, target, nonce, true).0
    }

    /// CSP3 §6.6.1.1: non-parser-inserted scripts created dynamically by an
    /// already-trusted script are allowed when `'strict-dynamic'` is present.
    pub fn allows_dynamic_script_url(&self, doc_url: &Url, target: &Url, nonce: Option<&str>) -> bool {
        self.check_script_url(doc_url, target, nonce, false).0
    }

    pub fn check_script_url(
        &self,
        doc_url: &Url,
        target: &Url,
        nonce: Option<&str>,
        parser_inserted: bool,
    ) -> (bool, Vec<CspViolation>) {
        if !may_request_url(doc_url, target) {
            return (false, Vec::new());
        }
        let mut allowed = true;
        let mut violations = Vec::new();
        for p in &self.policies {
            let Some(list) = p.effective_script_elem() else { continue };
            let ok = if nonce.is_some_and(|n| !n.is_empty() && list_has_nonce(list, n)) {
                true
            } else if list.contains(&Source::StrictDynamic) {
                !parser_inserted
            } else {
                matches_url_list(list, doc_url, target)
            };
            if !ok {
                if p.disposition == Disposition::Enforce {
                    allowed = false;
                }
                violations.push(make_violation(
                    p,
                    doc_url,
                    strip_blocked_uri(target),
                    "script-src-elem",
                    String::new(),
                ));
            }
        }
        (allowed, violations)
    }

    pub fn allows_inline_script(&self, nonce: Option<&str>, source: &str) -> bool {
        self.policies.iter().all(|p| {
            if p.disposition != Disposition::Enforce {
                return true;
            }
            let Some(list) = p.effective_script_elem() else { return true };
            allows_inline(list, nonce, Some(source))
        })
    }

    pub fn check_inline_script(
        &self,
        doc_url: &Url,
        nonce: Option<&str>,
        source: &str,
    ) -> (bool, Vec<CspViolation>) {
        let mut allowed = true;
        let mut violations = Vec::new();
        for p in &self.policies {
            let Some(list) = p.effective_script_elem() else { continue };
            if !allows_inline(list, nonce, Some(source)) {
                if p.disposition == Disposition::Enforce {
                    allowed = false;
                }
                let sample = if list.contains(&Source::ReportSample) {
                    clip_sample(source, 40)
                } else {
                    String::new()
                };
                violations.push(make_violation(p, doc_url, "inline".into(), "script-src-elem", sample));
            }
        }
        (allowed, violations)
    }

    pub fn allows_style_url(&self, doc_url: &Url, target: &Url, nonce: Option<&str>) -> bool {
        self.check_style_url(doc_url, target, nonce).0
    }

    pub fn check_style_url(
        &self,
        doc_url: &Url,
        target: &Url,
        nonce: Option<&str>,
    ) -> (bool, Vec<CspViolation>) {
        if !may_request_url(doc_url, target) {
            return (false, Vec::new());
        }
        let mut allowed = true;
        let mut violations = Vec::new();
        for p in &self.policies {
            let Some(list) = p.effective_style_elem() else { continue };
            let ok = nonce.is_some_and(|n| !n.is_empty() && list_has_nonce(list, n))
                || matches_url_list(list, doc_url, target);
            if !ok {
                if p.disposition == Disposition::Enforce {
                    allowed = false;
                }
                violations.push(make_violation(
                    p,
                    doc_url,
                    strip_blocked_uri(target),
                    "style-src-elem",
                    String::new(),
                ));
            }
        }
        (allowed, violations)
    }

    pub fn allows_inline_style(&self, nonce: Option<&str>, source: Option<&str>) -> bool {
        self.policies.iter().all(|p| {
            if p.disposition != Disposition::Enforce {
                return true;
            }
            let Some(list) = p.effective_style_elem() else { return true };
            allows_inline(list, nonce, source)
        })
    }

    pub fn check_inline_style(
        &self,
        doc_url: &Url,
        nonce: Option<&str>,
        source: Option<&str>,
    ) -> (bool, Vec<CspViolation>) {
        let mut allowed = true;
        let mut violations = Vec::new();
        for p in &self.policies {
            let Some(list) = p.effective_style_elem() else { continue };
            if !allows_inline(list, nonce, source) {
                if p.disposition == Disposition::Enforce {
                    allowed = false;
                }
                let sample = if list.contains(&Source::ReportSample) {
                    source.map(|s| clip_sample(s, 40)).unwrap_or_default()
                } else {
                    String::new()
                };
                violations.push(make_violation(p, doc_url, "inline".into(), "style-src-elem", sample));
            }
        }
        (allowed, violations)
    }

    pub fn allows_image(&self, doc_url: &Url, target: &Url) -> bool {
        self.check_image(doc_url, target).0
    }

    pub fn check_image(&self, doc_url: &Url, target: &Url) -> (bool, Vec<CspViolation>) {
        if !may_request_url(doc_url, target) {
            return (false, Vec::new());
        }
        let mut allowed = true;
        let mut violations = Vec::new();
        for p in &self.policies {
            let Some(list) = p.img_src.as_deref().or(p.default_src.as_deref()) else { continue };
            if !matches_url_list(list, doc_url, target) {
                if p.disposition == Disposition::Enforce {
                    allowed = false;
                }
                violations.push(make_violation(
                    p,
                    doc_url,
                    strip_blocked_uri(target),
                    "img-src",
                    String::new(),
                ));
            }
        }
        (allowed, violations)
    }

    pub fn allows_connect(&self, doc_url: &Url, target: &Url) -> bool {
        self.check_connect(doc_url, target).0
    }

    pub fn check_connect(&self, doc_url: &Url, target: &Url) -> (bool, Vec<CspViolation>) {
        if !may_request_url(doc_url, target) {
            return (false, Vec::new());
        }
        let mut allowed = true;
        let mut violations = Vec::new();
        for p in &self.policies {
            let Some(list) = p.connect_src.as_deref().or(p.default_src.as_deref()) else { continue };
            if !matches_url_list(list, doc_url, target) {
                if p.disposition == Disposition::Enforce {
                    allowed = false;
                }
                violations.push(make_violation(
                    p,
                    doc_url,
                    strip_blocked_uri(target),
                    "connect-src",
                    String::new(),
                ));
            }
        }
        (allowed, violations)
    }

    pub fn allows_font(&self, doc_url: &Url, target: &Url) -> bool {
        self.check_font(doc_url, target).0
    }

    pub fn check_font(&self, doc_url: &Url, target: &Url) -> (bool, Vec<CspViolation>) {
        if !may_request_url(doc_url, target) {
            return (false, Vec::new());
        }
        let mut allowed = true;
        let mut violations = Vec::new();
        for p in &self.policies {
            let Some(list) = p.font_src.as_deref().or(p.default_src.as_deref()) else { continue };
            if !matches_url_list(list, doc_url, target) {
                if p.disposition == Disposition::Enforce {
                    allowed = false;
                }
                violations.push(make_violation(
                    p,
                    doc_url,
                    strip_blocked_uri(target),
                    "font-src",
                    String::new(),
                ));
            }
        }
        (allowed, violations)
    }

    pub fn allows_media(&self, doc_url: &Url, target: &Url) -> bool {
        self.check_media(doc_url, target).0
    }

    pub fn check_media(&self, doc_url: &Url, target: &Url) -> (bool, Vec<CspViolation>) {
        if !may_request_url(doc_url, target) {
            return (false, Vec::new());
        }
        let mut allowed = true;
        let mut violations = Vec::new();
        for p in &self.policies {
            let Some(list) = p.media_src.as_deref().or(p.default_src.as_deref()) else { continue };
            if !matches_url_list(list, doc_url, target) {
                if p.disposition == Disposition::Enforce {
                    allowed = false;
                }
                violations.push(make_violation(
                    p,
                    doc_url,
                    strip_blocked_uri(target),
                    "media-src",
                    String::new(),
                ));
            }
        }
        (allowed, violations)
    }

    pub fn allows_frame(&self, doc_url: &Url, target: &Url) -> bool {
        self.check_frame(doc_url, target).0
    }

    pub fn check_frame(&self, doc_url: &Url, target: &Url) -> (bool, Vec<CspViolation>) {
        if !may_request_url(doc_url, target) {
            return (false, Vec::new());
        }
        let mut allowed = true;
        let mut violations = Vec::new();
        for p in &self.policies {
            let Some(list) = p
                .frame_src
                .as_deref()
                .or(p.child_src.as_deref())
                .or(p.default_src.as_deref())
            else {
                continue;
            };
            if !matches_url_list(list, doc_url, target) {
                if p.disposition == Disposition::Enforce {
                    allowed = false;
                }
                violations.push(make_violation(
                    p,
                    doc_url,
                    strip_blocked_uri(target),
                    "frame-src",
                    String::new(),
                ));
            }
        }
        (allowed, violations)
    }

    /// CSP3 §6.4.1 (`base-uri`): restricts URLs allowed in `<base href="...">`.
    /// Does not fall back to `default-src`.
    pub fn allows_base_uri(&self, doc_url: &Url, target: &Url) -> bool {
        self.check_base_uri(doc_url, target).0
    }

    pub fn check_base_uri(&self, doc_url: &Url, target: &Url) -> (bool, Vec<CspViolation>) {
        if !may_request_url(doc_url, target) {
            return (false, Vec::new());
        }
        let mut allowed = true;
        let mut violations = Vec::new();
        for p in &self.policies {
            let Some(list) = p.base_uri.as_deref() else { continue };
            if !matches_url_list(list, doc_url, target) {
                if p.disposition == Disposition::Enforce {
                    allowed = false;
                }
                violations.push(make_violation(
                    p,
                    doc_url,
                    strip_blocked_uri(target),
                    "base-uri",
                    String::new(),
                ));
            }
        }
        (allowed, violations)
    }

    /// CSP3 §6.4.2 (`form-action`): restricts URLs usable as form submission targets.
    /// Does not fall back to `default-src`.
    pub fn allows_form_action(&self, doc_url: &Url, target: &Url) -> bool {
        self.check_form_action(doc_url, target).0
    }

    pub fn check_form_action(&self, doc_url: &Url, target: &Url) -> (bool, Vec<CspViolation>) {
        if !may_request_url(doc_url, target) {
            return (false, Vec::new());
        }
        let mut allowed = true;
        let mut violations = Vec::new();
        for p in &self.policies {
            let Some(list) = p.form_action.as_deref() else { continue };
            if !matches_url_list(list, doc_url, target) {
                if p.disposition == Disposition::Enforce {
                    allowed = false;
                }
                violations.push(make_violation(
                    p,
                    doc_url,
                    strip_blocked_uri(target),
                    "form-action",
                    String::new(),
                ));
            }
        }
        (allowed, violations)
    }

    /// CSP3 §6.1.10 (`object-src`): restricts `<object>`/`<embed>` sources,
    /// falling back to `default-src`.
    pub fn allows_object(&self, doc_url: &Url, target: &Url) -> bool {
        self.check_object(doc_url, target).0
    }

    pub fn check_object(&self, doc_url: &Url, target: &Url) -> (bool, Vec<CspViolation>) {
        if !may_request_url(doc_url, target) {
            return (false, Vec::new());
        }
        let mut allowed = true;
        let mut violations = Vec::new();
        for p in &self.policies {
            let Some(list) = p.object_src.as_deref().or(p.default_src.as_deref()) else { continue };
            if !matches_url_list(list, doc_url, target) {
                if p.disposition == Disposition::Enforce {
                    allowed = false;
                }
                violations.push(make_violation(
                    p,
                    doc_url,
                    strip_blocked_uri(target),
                    "object-src",
                    String::new(),
                ));
            }
        }
        (allowed, violations)
    }

    /// CSP3 §6.1.13 (`worker-src`): restricts `Worker`/`SharedWorker` script URLs,
    /// falling back to `child-src` -> `script-src` -> `default-src`.
    pub fn allows_worker(&self, doc_url: &Url, target: &Url) -> bool {
        self.check_worker(doc_url, target).0
    }

    pub fn check_worker(&self, doc_url: &Url, target: &Url) -> (bool, Vec<CspViolation>) {
        if !may_request_url(doc_url, target) {
            return (false, Vec::new());
        }
        let mut allowed = true;
        let mut violations = Vec::new();
        for p in &self.policies {
            let Some(list) = p.effective_worker() else { continue };
            if !matches_url_list(list, doc_url, target) {
                if p.disposition == Disposition::Enforce {
                    allowed = false;
                }
                violations.push(make_violation(
                    p,
                    doc_url,
                    strip_blocked_uri(target),
                    "worker-src",
                    String::new(),
                ));
            }
        }
        (allowed, violations)
    }

    /// CSP3 §6.1.11.2 (`script-src-attr`): restricts inline event handlers (`onclick="..."`),
    /// falling back to `script-src` -> `default-src`.
    pub fn allows_inline_event_handler(&self, source: &str) -> bool {
        self.policies.iter().all(|p| {
            if p.disposition != Disposition::Enforce {
                return true;
            }
            let Some(list) = p.effective_script_attr() else { return true };
            allows_inline_attr(list, source)
        })
    }

    pub fn check_inline_event_handler(
        &self,
        doc_url: &Url,
        source: &str,
    ) -> (bool, Vec<CspViolation>) {
        let mut allowed = true;
        let mut violations = Vec::new();
        for p in &self.policies {
            let Some(list) = p.effective_script_attr() else { continue };
            if !allows_inline_attr(list, source) {
                if p.disposition == Disposition::Enforce {
                    allowed = false;
                }
                let sample = if list.contains(&Source::ReportSample) {
                    clip_sample(source, 40)
                } else {
                    String::new()
                };
                violations.push(make_violation(p, doc_url, "inline".into(), "script-src-attr", sample));
            }
        }
        (allowed, violations)
    }

    /// CSP3 §6.1.12.2 (`style-src-attr`): restricts inline `style="..."` attributes,
    /// falling back to `style-src` -> `default-src`.
    pub fn allows_inline_style_attr(&self, source: &str) -> bool {
        self.policies.iter().all(|p| {
            if p.disposition != Disposition::Enforce {
                return true;
            }
            let Some(list) = p.effective_style_attr() else { return true };
            allows_inline_attr(list, source)
        })
    }

    pub fn check_inline_style_attr(
        &self,
        doc_url: &Url,
        source: &str,
    ) -> (bool, Vec<CspViolation>) {
        let mut allowed = true;
        let mut violations = Vec::new();
        for p in &self.policies {
            let Some(list) = p.effective_style_attr() else { continue };
            if !allows_inline_attr(list, source) {
                if p.disposition == Disposition::Enforce {
                    allowed = false;
                }
                let sample = if list.contains(&Source::ReportSample) {
                    clip_sample(source, 40)
                } else {
                    String::new()
                };
                violations.push(make_violation(p, doc_url, "inline".into(), "style-src-attr", sample));
            }
        }
        (allowed, violations)
    }

    /// CSP3 §6.1.11: `eval()` / `new Function()` / string `setTimeout()` require
    /// `'unsafe-eval'` (or `'trusted-types-eval'` when Trusted Types are enforced)
    /// whenever a policy defines `script-src` or `default-src`.
    pub fn allows_eval(&self) -> bool {
        let tt_enforced = self.requires_trusted_types_for_script();
        self.policies.iter().all(|p| {
            if p.disposition != Disposition::Enforce {
                return true;
            }
            let Some(list) = p.script_src.as_deref().or(p.default_src.as_deref()) else {
                return true;
            };
            !list.contains(&Source::None)
                && (list.contains(&Source::UnsafeEval)
                    || (tt_enforced && list.contains(&Source::TrustedTypesEval)))
        })
    }

    /// Check `eval()` / `new Function()` / string `setTimeout()` against all
    /// enforced and report-only policies, returning `(allowed, violations)`.
    pub fn check_eval(
        &self,
        doc_url: &Url,
        source: &str,
        trusted_types_satisfied: bool,
    ) -> (bool, Vec<CspViolation>) {
        let mut allowed = true;
        let mut violations = Vec::new();
        for p in &self.policies {
            let Some(list) = p.script_src.as_deref().or(p.default_src.as_deref()) else {
                continue;
            };
            let ok = !list.contains(&Source::None)
                && (list.contains(&Source::UnsafeEval)
                    || (trusted_types_satisfied && list.contains(&Source::TrustedTypesEval)));
            if !ok {
                if p.disposition == Disposition::Enforce {
                    allowed = false;
                }
                let sample = if list.contains(&Source::ReportSample) {
                    clip_sample(source, 40)
                } else {
                    String::new()
                };
                violations.push(make_violation(p, doc_url, "eval".into(), "script-src", sample));
            }
        }
        (allowed, violations)
    }

    /// CSP3 §6.1.11.1 / §6.7.3.1 (inline type `"navigation"`): `javascript:` URLs
    /// use `script-src-elem` -> `script-src` -> `default-src` and match hashes on
    /// the full `javascript:...` URL string only when `'unsafe-hashes'` is present.
    #[allow(dead_code)]
    pub fn allows_javascript_url(&self, url_str: &str) -> bool {
        self.policies.iter().all(|p| {
            if p.disposition != Disposition::Enforce {
                return true;
            }
            let Some(list) = p.effective_script_elem() else { return true };
            allows_inline_attr(list, url_str)
        })
    }

    pub fn check_javascript_url(
        &self,
        doc_url: &Url,
        url_str: &str,
    ) -> (bool, Vec<CspViolation>) {
        let mut allowed = true;
        let mut violations = Vec::new();
        for p in &self.policies {
            let Some(list) = p.effective_script_elem() else { continue };
            if !allows_inline_attr(list, url_str) {
                if p.disposition == Disposition::Enforce {
                    allowed = false;
                }
                let sample = if list.contains(&Source::ReportSample) {
                    clip_sample(url_str, 40)
                } else {
                    String::new()
                };
                violations.push(make_violation(p, doc_url, "inline".into(), "script-src-elem", sample));
            }
        }
        (allowed, violations)
    }

    /// CSP3 / WebAssembly CSP (`'wasm-unsafe-eval'` or `'unsafe-eval'`):
    /// whether WebAssembly compilation/instantiation is allowed by all enforced policies.
    #[allow(dead_code)]
    pub fn allows_wasm_eval(&self) -> bool {
        self.policies.iter().all(|p| {
            if p.disposition != Disposition::Enforce {
                return true;
            }
            let Some(list) = p.script_src.as_deref().or(p.default_src.as_deref()) else {
                return true;
            };
            !list.contains(&Source::None)
                && (list.contains(&Source::UnsafeEval) || list.contains(&Source::WasmUnsafeEval))
        })
    }

    /// Check WebAssembly compilation against all enforced and report-only policies,
    /// returning `(allowed, violations)` with `blocked_uri: "wasm-eval"` and
    /// `effective_directive: "script-src"`.
    pub fn check_wasm_eval(&self, doc_url: &Url) -> (bool, Vec<CspViolation>) {
        let mut allowed = true;
        let mut violations = Vec::new();
        for p in &self.policies {
            let Some(list) = p.script_src.as_deref().or(p.default_src.as_deref()) else {
                continue;
            };
            let ok = !list.contains(&Source::None)
                && (list.contains(&Source::UnsafeEval) || list.contains(&Source::WasmUnsafeEval));
            if !ok {
                if p.disposition == Disposition::Enforce {
                    allowed = false;
                }
                violations.push(make_violation(
                    p,
                    doc_url,
                    "wasm-eval".into(),
                    "script-src",
                    String::new(),
                ));
            }
        }
        (allowed, violations)
    }

    /// True if any policy (enforced or report-only) restricts `eval()`.
    pub fn has_eval_restriction(&self) -> bool {
        self.policies.iter().any(|p| {
            let Some(list) = p.script_src.as_deref().or(p.default_src.as_deref()) else {
                return false;
            };
            list.contains(&Source::None) || !list.contains(&Source::UnsafeEval)
        })
    }

    /// W3C Trusted Types §3.1 (`require-trusted-types-for 'script'`): true if any
    /// ENFORCED policy requires Trusted Types for `'script'`.
    pub fn requires_trusted_types_for_script(&self) -> bool {
        self.policies.iter().any(|p| {
            p.disposition == Disposition::Enforce && p.requires_trusted_types_for_script()
        })
    }

    /// W3C Trusted Types §3.1: true if ANY policy (enforced OR report-only) has
    /// `require-trusted-types-for 'script'`.
    pub fn has_trusted_types_for_script(&self) -> bool {
        self.policies.iter().any(Policy::requires_trusted_types_for_script)
    }

    /// Evaluate a Trusted Types sink violation (called when a non-trusted value
    /// could not be converted by the default policy). Returns `(should_block, violations)`:
    /// `should_block` is true if any enforced policy requires Trusted Types for `'script'`.
    pub fn check_trusted_types_sink(
        &self,
        doc_url: &Url,
        sink: &str,
        input: &str,
    ) -> (bool, Vec<CspViolation>) {
        let mut should_block = false;
        let mut violations = Vec::new();
        let sample = format!("{sink}|{}", clip_sample(input, 40));
        for p in &self.policies {
            if !p.requires_trusted_types_for_script() {
                continue;
            }
            if p.disposition == Disposition::Enforce {
                should_block = true;
            }
            violations.push(make_violation(
                p,
                doc_url,
                "trusted-types-sink".into(),
                "require-trusted-types-for",
                sample.clone(),
            ));
        }
        (should_block, violations)
    }

    /// W3C Trusted Types §3.2 (`trusted-types`): whether creating a policy with
    /// `name` is permitted by every enforced policy's `trusted-types` directive.
    pub fn allows_trusted_type_policy(&self, name: &str) -> bool {
        self.policies.iter().all(|p| {
            if p.disposition != Disposition::Enforce {
                return true;
            }
            p.allows_trusted_type_policy_name(name)
        })
    }

    /// W3C Trusted Types §3.2: whether creating a duplicate policy name is
    /// permitted by every enforced policy.
    pub fn allows_trusted_type_duplicates(&self) -> bool {
        self.policies.iter().all(|p| {
            if p.disposition != Disposition::Enforce {
                return true;
            }
            let Some(tt) = &p.trusted_types else { return true };
            tt.allow_duplicates
        })
    }

    /// Evaluate `trustedTypes.createPolicy(name, ...)` against all enforced and
    /// report-only policies, returning `(allowed, violations)`.
    pub fn check_trusted_type_policy(
        &self,
        doc_url: &Url,
        name: &str,
        is_duplicate: bool,
    ) -> (bool, Vec<CspViolation>) {
        let mut allowed = true;
        let mut violations = Vec::new();
        let sample = clip_sample(name, 40);
        for p in &self.policies {
            let Some(tt) = &p.trusted_types else { continue };
            let name_ok = p.allows_trusted_type_policy_name(name);
            let dup_ok = !is_duplicate || tt.allow_duplicates;
            if !name_ok || !dup_ok {
                if p.disposition == Disposition::Enforce {
                    allowed = false;
                }
                violations.push(make_violation(
                    p,
                    doc_url,
                    "trusted-types-policy".into(),
                    "trusted-types",
                    sample.clone(),
                ));
            }
        }
        (allowed, violations)
    }
}

fn strip_document_uri(url: &Url) -> String {
    let s = url.to_string();
    match s.find('#') {
        Some(idx) => s[..idx].to_string(),
        None => s,
    }
}

fn strip_blocked_uri(url: &Url) -> String {
    match url.scheme() {
        "data" | "blob" | "filesystem" | "about" => url.scheme().to_string(),
        _ => strip_document_uri(url),
    }
}

fn clip_sample(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn make_violation(
    policy: &Policy,
    doc_url: &Url,
    blocked_uri: String,
    effective_directive: &str,
    sample: String,
) -> CspViolation {
    CspViolation {
        document_uri: strip_document_uri(doc_url),
        referrer: String::new(),
        blocked_uri,
        effective_directive: effective_directive.to_string(),
        violated_directive: effective_directive.to_string(),
        original_policy: policy.raw.clone(),
        disposition: policy.disposition,
        status_code: 200,
        source_file: String::new(),
        line_number: 0,
        column_number: 0,
        sample,
        report_uris: policy.report_uris.clone(),
    }
}

impl Policy {
    fn requires_trusted_types_for_script(&self) -> bool {
        self.require_trusted_types_for
            .as_ref()
            .is_some_and(|groups| groups.iter().any(|g| g.eq_ignore_ascii_case("'script'")))
    }

    fn allows_trusted_type_policy_name(&self, name: &str) -> bool {
        let Some(tt) = &self.trusted_types else { return true };
        if tt.allow_none {
            return false;
        }
        if tt.allow_all {
            return true;
        }
        tt.names.iter().any(|allowed| allowed == name)
    }

    fn effective_script_elem(&self) -> Option<&[Source]> {
        self.script_src_elem
            .as_deref()
            .or(self.script_src.as_deref())
            .or(self.default_src.as_deref())
    }

    fn effective_script_attr(&self) -> Option<&[Source]> {
        self.script_src_attr
            .as_deref()
            .or(self.script_src.as_deref())
            .or(self.default_src.as_deref())
    }

    fn effective_style_elem(&self) -> Option<&[Source]> {
        self.style_src_elem
            .as_deref()
            .or(self.style_src.as_deref())
            .or(self.default_src.as_deref())
    }

    fn effective_style_attr(&self) -> Option<&[Source]> {
        self.style_src_attr
            .as_deref()
            .or(self.style_src.as_deref())
            .or(self.default_src.as_deref())
    }

    fn effective_worker(&self) -> Option<&[Source]> {
        self.worker_src
            .as_deref()
            .or(self.child_src.as_deref())
            .or(self.script_src.as_deref())
            .or(self.default_src.as_deref())
    }
}

fn is_in_head(dom: &Document, mut node: slop_html::NodeId) -> bool {
    while let Some(parent) = dom.parent(node) {
        if let Some(el) = dom.element(parent)
            && el.is_html("head")
        {
            return true;
        }
        node = parent;
    }
    false
}

fn parse_policy(raw: &str, allow_header_only: bool, disposition: Disposition) -> Option<Policy> {
    let mut policy = Policy {
        disposition,
        from_header: allow_header_only,
        raw: raw.trim().to_string(),
        ..Policy::default()
    };
    let mut any = false;
    for directive in raw.split(';') {
        let mut parts = directive.split_ascii_whitespace();
        let Some(name) = parts.next() else { continue };
        let name = name.to_ascii_lowercase();
        let tokens: Vec<&str> = parts.collect();
        // Per CSP3 §2.2.1: ignore duplicate directive names within a single policy.
        match name.as_str() {
            "report-uri" if allow_header_only && policy.report_uris.is_empty() => {
                policy.report_uris = tokens.iter().map(|t| (*t).to_string()).collect();
                any = true;
                continue;
            }
            "require-trusted-types-for" if policy.require_trusted_types_for.is_none() => {
                policy.require_trusted_types_for = Some(tokens.iter().map(|t| (*t).to_string()).collect());
                any = true;
                continue;
            }
            "trusted-types" if policy.trusted_types.is_none() => {
                let mut tt = TrustedTypesDirective::default();
                if tokens.is_empty() {
                    tt.allow_none = true;
                } else {
                    for tok in &tokens {
                        if *tok == "*" {
                            tt.allow_all = true;
                        } else if tok.eq_ignore_ascii_case("'allow-duplicates'") {
                            tt.allow_duplicates = true;
                        } else if tok.eq_ignore_ascii_case("'none'") {
                            tt.allow_none = true;
                        } else if !tok.starts_with('\'') {
                            tt.names.push((*tok).to_string());
                        }
                    }
                }
                policy.trusted_types = Some(tt);
                any = true;
                continue;
            }
            "upgrade-insecure-requests" => {
                policy.upgrade_insecure_requests = true;
                any = true;
                continue;
            }
            "sandbox" if allow_header_only && policy.sandbox.is_none() => {
                policy.sandbox = Some(IframeSandbox::from_attr(Some(&tokens.join(" "))));
                any = true;
                continue;
            }
            _ => {}
        }
        let sources: Vec<Source> = tokens.into_iter().filter_map(parse_source).collect();
        match name.as_str() {
            "default-src" if policy.default_src.is_none() => {
                policy.default_src = Some(sources);
                any = true;
            }
            "script-src" if policy.script_src.is_none() => {
                policy.script_src = Some(sources);
                any = true;
            }
            "script-src-elem" if policy.script_src_elem.is_none() => {
                policy.script_src_elem = Some(sources);
                any = true;
            }
            "script-src-attr" if policy.script_src_attr.is_none() => {
                policy.script_src_attr = Some(sources);
                any = true;
            }
            "style-src" if policy.style_src.is_none() => {
                policy.style_src = Some(sources);
                any = true;
            }
            "style-src-elem" if policy.style_src_elem.is_none() => {
                policy.style_src_elem = Some(sources);
                any = true;
            }
            "style-src-attr" if policy.style_src_attr.is_none() => {
                policy.style_src_attr = Some(sources);
                any = true;
            }
            "img-src" if policy.img_src.is_none() => {
                policy.img_src = Some(sources);
                any = true;
            }
            "connect-src" if policy.connect_src.is_none() => {
                policy.connect_src = Some(sources);
                any = true;
            }
            "font-src" if policy.font_src.is_none() => {
                policy.font_src = Some(sources);
                any = true;
            }
            "media-src" if policy.media_src.is_none() => {
                policy.media_src = Some(sources);
                any = true;
            }
            "frame-src" if policy.frame_src.is_none() => {
                policy.frame_src = Some(sources);
                any = true;
            }
            "child-src" if policy.child_src.is_none() => {
                policy.child_src = Some(sources);
                any = true;
            }
            "object-src" if policy.object_src.is_none() => {
                policy.object_src = Some(sources);
                any = true;
            }
            "worker-src" if policy.worker_src.is_none() => {
                policy.worker_src = Some(sources);
                any = true;
            }
            "base-uri" if policy.base_uri.is_none() => {
                policy.base_uri = Some(sources);
                any = true;
            }
            "form-action" if policy.form_action.is_none() => {
                policy.form_action = Some(sources);
                any = true;
            }
            "frame-ancestors" if allow_header_only && policy.frame_ancestors.is_none() => {
                policy.frame_ancestors = Some(sources);
                any = true;
            }
            _ => {}
        }
    }
    any.then_some(policy)
}

fn parse_source(token: &str) -> Option<Source> {
    let t = token.trim();
    if t.is_empty() {
        return None;
    }
    if t == "*" {
        return Some(Source::Wildcard);
    }
    if t.starts_with('\'') && t.ends_with('\'') && t.len() >= 2 {
        let inner = &t[1..t.len() - 1];
        let lower = inner.to_ascii_lowercase();
        return match lower.as_str() {
            "none" => Some(Source::None),
            "self" => Some(Source::SelfOrigin),
            "unsafe-inline" => Some(Source::UnsafeInline),
            "unsafe-eval" => Some(Source::UnsafeEval),
            "wasm-unsafe-eval" => Some(Source::WasmUnsafeEval),
            "unsafe-hashes" => Some(Source::UnsafeHashes),
            "strict-dynamic" => Some(Source::StrictDynamic),
            "trusted-types-eval" => Some(Source::TrustedTypesEval),
            "report-sample" => Some(Source::ReportSample),
            _ => {
                if let Some(rest) = strip_prefix_ignore_case(inner, "nonce-") {
                    Some(Source::Nonce(rest.to_string()))
                } else if let Some(rest) = strip_prefix_ignore_case(inner, "sha256-") {
                    Some(Source::Hash { algo: HashAlgo::Sha256, b64: rest.to_string() })
                } else if let Some(rest) = strip_prefix_ignore_case(inner, "sha384-") {
                    Some(Source::Hash { algo: HashAlgo::Sha384, b64: rest.to_string() })
                } else if let Some(rest) = strip_prefix_ignore_case(inner, "sha512-") {
                    Some(Source::Hash { algo: HashAlgo::Sha512, b64: rest.to_string() })
                } else {
                    None
                }
            }
        };
    }
    if t.contains('\'') {
        return None;
    }
    // Scheme source: e.g. `https:`, `data:`, `blob:`
    if t.ends_with(':') && !t.contains('/') {
        let scheme = &t[..t.len() - 1];
        if !scheme.is_empty() && scheme.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')) {
            return Some(Source::Scheme(scheme.to_ascii_lowercase()));
        }
    }
    // Host source: [scheme://][*.]host[:port][/path]
    let (scheme, rest) = if let Some((s, r)) = t.split_once("://") {
        (Some(s.to_ascii_lowercase()), r)
    } else {
        (None, t)
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], Some(rest[i..].to_string())),
        None => (rest, None),
    };
    if authority.is_empty() {
        return None;
    }
    let (host_part, port) = if let Some(colon) = authority.rfind(':') {
        let after = &authority[colon + 1..];
        if after == "*" {
            (&authority[..colon], Some(PortMatch::Any))
        } else if let Ok(p) = after.parse::<u16>() {
            (&authority[..colon], Some(PortMatch::Exact(p)))
        } else {
            (authority, None)
        }
    } else {
        (authority, None)
    };
    let (wildcard_subdomains, host) = if let Some(sub) = host_part.strip_prefix("*.") {
        (true, sub.to_ascii_lowercase())
    } else {
        (false, host_part.to_ascii_lowercase())
    };
    if host.is_empty() {
        return None;
    }
    Some(Source::Host { scheme, host, wildcard_subdomains, port, path })
}

fn strip_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn list_has_nonce(list: &[Source], nonce: &str) -> bool {
    list.iter().any(|s| matches!(s, Source::Nonce(n) if n == nonce))
}

fn source_matches_hash(list: &[Source], src: &str) -> bool {
    for item in list {
        if let Source::Hash { algo, b64 } = item {
            let name = match algo {
                HashAlgo::Sha256 => "SHA-256",
                HashAlgo::Sha384 => "SHA-384",
                HashAlgo::Sha512 => "SHA-512",
            };
            if let Some(digest) = slop_net::sha::digest(name, src.as_bytes()) {
                let encoded = encode_base64(&digest);
                // CSP3 §6.7.3: accept both standard base64 (+, /) and base64url (-, _).
                let norm = b64.replace('-', "+").replace('_', "/");
                if encoded == norm {
                    return true;
                }
            }
        }
    }
    false
}

fn allows_inline(list: &[Source], nonce: Option<&str>, source: Option<&str>) -> bool {
    if list.is_empty() || list.contains(&Source::None) {
        return false;
    }
    if nonce.is_some_and(|n| !n.is_empty() && list_has_nonce(list, n)) {
        return true;
    }
    if let Some(src) = source {
        if source_matches_hash(list, src) {
            return true;
        }
    }
    // Per CSP3: `'unsafe-inline'` is ignored if a nonce or hash is also present,
    // or if `'strict-dynamic'` is present.
    let has_nonce_or_hash = list
        .iter()
        .any(|s| matches!(s, Source::Nonce(_) | Source::Hash { .. } | Source::StrictDynamic));
    !has_nonce_or_hash && list.contains(&Source::UnsafeInline)
}

/// CSP3 §6.1.11.2 / §6.1.12.2: inline attributes (`onclick="..."`, `style="..."`)
/// only match hashes when `'unsafe-hashes'` is also present.
fn allows_inline_attr(list: &[Source], source: &str) -> bool {
    if list.is_empty() || list.contains(&Source::None) {
        return false;
    }
    if list.contains(&Source::UnsafeHashes) && source_matches_hash(list, source) {
        return true;
    }
    let has_nonce_or_hash = list
        .iter()
        .any(|s| matches!(s, Source::Nonce(_) | Source::Hash { .. } | Source::StrictDynamic));
    !has_nonce_or_hash && list.contains(&Source::UnsafeInline)
}

fn matches_url_list(list: &[Source], doc_url: &Url, target: &Url) -> bool {
    if list.is_empty() || list.contains(&Source::None) {
        return false;
    }
    list.iter().any(|src| matches_source(src, doc_url, target))
}

fn matches_source(source: &Source, doc_url: &Url, target: &Url) -> bool {
    match source {
        Source::None
        | Source::UnsafeInline
        | Source::UnsafeEval
        | Source::WasmUnsafeEval
        | Source::UnsafeHashes
        | Source::StrictDynamic
        | Source::TrustedTypesEval
        | Source::ReportSample
        | Source::Nonce(_)
        | Source::Hash { .. } => false,
        Source::Wildcard => matches!(target.scheme(), "http" | "https" | "ws" | "wss"),
        Source::SelfOrigin => same_origin_for_csp(doc_url, target),
        Source::Scheme(s) => scheme_matches(s, target.scheme()),
        Source::Host { scheme, host, wildcard_subdomains, port, path } => {
            let target_scheme = target.scheme();
            let scheme_ok = match scheme {
                Some(s) => scheme_matches(s, target_scheme),
                None => scheme_matches(doc_url.scheme(), target_scheme),
            };
            if !scheme_ok {
                return false;
            }
            let Some(target_host) = target.host() else { return false };
            let target_host = target_host.to_ascii_lowercase();
            let host_ok = if *wildcard_subdomains {
                target_host.ends_with(&format!(".{host}"))
            } else {
                target_host == *host
            };
            if !host_ok {
                return false;
            }
            let port_ok = match port {
                Some(PortMatch::Any) => true,
                Some(PortMatch::Exact(p)) => effective_port(target) == Some(*p),
                None => effective_port(target) == default_port(target_scheme),
            };
            if !port_ok {
                return false;
            }
            if let Some(p) = path {
                let target_path = target.path();
                if p.ends_with('/') {
                    if !target_path.starts_with(p.as_str()) {
                        return false;
                    }
                } else if target_path != p {
                    return false;
                }
            }
            true
        }
    }
}

/// CSP3 §6.7.2.1: `http:` also matches `https:` (and `ws:` matches `wss:`).
fn scheme_matches(allowed: &str, target: &str) -> bool {
    if allowed == target {
        return true;
    }
    matches!((allowed, target), ("http", "https") | ("ws", "wss"))
}

fn default_port(scheme: &str) -> Option<u16> {
    match scheme {
        "http" | "ws" => Some(80),
        "https" | "wss" => Some(443),
        _ => None,
    }
}

fn effective_port(url: &Url) -> Option<u16> {
    url.port().or_else(|| default_port(url.scheme()))
}

pub fn same_origin(a: &Url, b: &Url) -> bool {
    if a.scheme() != b.scheme() {
        return false;
    }
    match (a.host(), b.host()) {
        (Some(ha), Some(hb)) => ha.eq_ignore_ascii_case(hb) && effective_port(a) == effective_port(b),
        _ => false,
    }
}

/// `'self'` in CSP also allows `ws:`/`wss:` on the same host & port for `connect-src`,
/// and upgrading `http:` -> `https:` on the same host.
fn same_origin_for_csp(doc_url: &Url, target: &Url) -> bool {
    let scheme_ok = same_scheme_family(doc_url.scheme(), target.scheme());
    if !scheme_ok {
        return false;
    }
    match (doc_url.host(), target.host()) {
        (Some(ha), Some(hb)) => {
            if !ha.eq_ignore_ascii_case(hb) {
                return false;
            }
            let default_pair = effective_port(doc_url) == default_port(doc_url.scheme())
                && effective_port(target) == default_port(target.scheme());
            default_pair || effective_port(doc_url) == effective_port(target)
        }
        _ => false,
    }
}

fn same_scheme_family(doc: &str, target: &str) -> bool {
    doc == target || matches!((doc, target), ("http", "https" | "ws" | "wss") | ("https", "wss"))
}

fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn file_and_about_isolation() {
        let web = url("https://example.test/page");
        let local = url("file:///tmp/a.html");
        assert!(!may_request_url(&web, &url("file:///etc/passwd")));
        assert!(may_request_url(&local, &url("file:///tmp/b.png")));
        assert!(may_request_url(&web, &url("about:blank")));
        assert!(!may_request_url(&web, &url("about:settings")));
        assert!(may_request_url(&url("about:settings"), &url("about:history")));
    }

    #[test]
    fn x_frame_options_and_frame_ancestors() {
        let frame = url("https://bank.test/login");
        let same = url("https://bank.test/app");
        let other = url("https://evil.test/clickjack");

        let mut deny = Headers::new();
        deny.push("X-Frame-Options", "DENY");
        assert!(!Csp::allows_framing(&deny, &frame, &same));
        assert!(!Csp::allows_framing(&deny, &frame, &other));

        let mut same_origin = Headers::new();
        same_origin.push("X-Frame-Options", "SAMEORIGIN");
        assert!(Csp::allows_framing(&same_origin, &frame, &same));
        assert!(!Csp::allows_framing(&same_origin, &frame, &other));

        // CSP frame-ancestors overrides X-Frame-Options per CSP3.
        let mut override_h = Headers::new();
        override_h.push("X-Frame-Options", "DENY");
        override_h.push("Content-Security-Policy", "frame-ancestors 'self' https://partner.test");
        assert!(Csp::allows_framing(&override_h, &frame, &same));
        assert!(Csp::allows_framing(&override_h, &frame, &url("https://partner.test/embed")));
        assert!(!Csp::allows_framing(&override_h, &frame, &other));
    }

    #[test]
    fn script_style_img_connect_and_nonces_and_hashes() {
        let doc = url("https://app.test/index.html");
        let mut h = Headers::new();
        let inline_src = "window.ok = 1;";
        let digest = slop_net::sha::digest("SHA-256", inline_src.as_bytes()).unwrap();
        let hash_b64 = encode_base64(&digest);
        h.push(
            "Content-Security-Policy",
            format!(
                "default-src 'self'; script-src 'self' 'nonce-abc123' 'sha256-{hash_b64}' https://cdn.app.test; img-src 'self' data: *.images.test; connect-src 'self' https://api.app.test; upgrade-insecure-requests"
            ),
        );
        let csp = Csp::from_headers(&h);

        // Scripts
        assert!(csp.allows_script_url(&doc, &url("https://app.test/main.js"), None));
        assert!(csp.allows_script_url(&doc, &url("https://cdn.app.test/lib.js"), None));
        assert!(!csp.allows_script_url(&doc, &url("https://evil.test/xss.js"), None));
        assert!(csp.allows_script_url(&doc, &url("https://evil.test/with-nonce.js"), Some("abc123")));

        // Inline scripts: nonce or sha256 match, bare inline blocked
        assert!(!csp.allows_inline_script(None, "alert(1)"));
        assert!(csp.allows_inline_script(Some("abc123"), "alert(1)"));
        assert!(csp.allows_inline_script(None, inline_src));

        // Images
        assert!(csp.allows_image(&doc, &url("data:image/png;base64,AAAA")));
        assert!(csp.allows_image(&doc, &url("https://s1.images.test/cat.png")));
        assert!(!csp.allows_image(&doc, &url("https://images.test/cat.png")));
        assert!(!csp.allows_image(&doc, &url("https://tracker.test/p.gif")));

        // Connect (fetch / WS)
        assert!(csp.allows_connect(&doc, &url("https://api.app.test/v1")));
        assert!(csp.allows_connect(&doc, &url("wss://app.test/live")));
        assert!(!csp.allows_connect(&doc, &url("https://exfil.test/steal")));

        // Upgrade insecure requests
        assert_eq!(csp.upgrade_url(&url("http://app.test/a.js")).to_string(), "https://app.test/a.js");
        assert_eq!(csp.upgrade_url(&url("ws://app.test/s")).to_string(), "wss://app.test/s");
    }

    #[test]
    fn meta_csp_adds_policy_but_ignores_frame_ancestors() {
        let dom = slop_html::parse(
            "<head><meta http-equiv='Content-Security-Policy' content=\"default-src 'none'; frame-ancestors 'none'\"></head>",
        );
        let mut csp = Csp::default();
        csp.add_meta_policies(&dom);
        let doc = url("https://site.test/");
        assert!(!csp.allows_image(&doc, &url("https://site.test/a.png")));
        // frame-ancestors in <meta> must be ignored per spec.
        assert!(csp.allows_frame_ancestor(&doc, &url("https://other.test/")));
    }

    #[test]
    fn strict_dynamic_blocks_parser_scripts_but_allows_dynamic_scripts() {
        let mut h = slop_net::Headers::new();
        h.push("content-security-policy", "script-src 'nonce-xyz' 'strict-dynamic' https:;");
        let csp = Csp::from_headers(&h);
        let doc = url("https://www.youtube.com/");
        let target = url("https://www.youtube.com/s/player/base.js");
        assert!(!csp.allows_script_url(&doc, &target, None));
        assert!(csp.allows_script_url(&doc, &target, Some("xyz")));
        assert!(csp.allows_dynamic_script_url(&doc, &target, None));
    }

    #[test]
    fn coop_coep_corp_and_iframe_sandbox_policies() {
        let doc = url("https://app.example/index.html");
        let sub = url("https://cdn.other.test/pic.png");
        let same_site = url("https://static.app.example/pic.png");

        let mut h_coop = Headers::new();
        h_coop.push("Cross-Origin-Opener-Policy", "same-origin");
        assert_eq!(Coop::from_headers(&h_coop), Coop::SameOrigin);
        assert!(Coop::requires_browsing_context_group_switch(Coop::SameOrigin, &doc, Coop::SameOrigin, &sub));
        assert!(!Coop::requires_browsing_context_group_switch(Coop::SameOrigin, &doc, Coop::SameOrigin, &url("https://app.example/next")));

        // COEP: require-corp blocks cross-origin subresources without CORP or CORS
        let empty = Headers::new();
        assert!(!Coep::RequireCorp.allows_subresource(&doc, &sub, &empty));
        assert!(Coep::RequireCorp.allows_subresource(&doc, &url("https://app.example/a.png"), &empty));

        let mut corp_cross = Headers::new();
        corp_cross.push("Cross-Origin-Resource-Policy", "cross-origin");
        assert!(Coep::RequireCorp.allows_subresource(&doc, &sub, &corp_cross));

        let mut corp_same_site = Headers::new();
        corp_same_site.push("Cross-Origin-Resource-Policy", "same-site");
        assert!(Coep::RequireCorp.allows_subresource(&doc, &same_site, &corp_same_site));
        assert!(!Coep::RequireCorp.allows_subresource(&doc, &sub, &corp_same_site));

        let mut corp_same_origin = Headers::new();
        corp_same_origin.push("Cross-Origin-Resource-Policy", "same-origin");
        assert!(!Coep::UnsafeNone.allows_subresource(&doc, &sub, &corp_same_origin));

        // <iframe sandbox> flag parsing
        let none = IframeSandbox::from_attr(None);
        assert!(!none.sandboxed && none.allow_scripts && none.allow_same_origin && !none.is_opaque_origin());

        let strict = IframeSandbox::from_attr(Some(""));
        assert!(strict.sandboxed && !strict.allow_scripts && !strict.allow_forms && !strict.allow_top_navigation && strict.is_opaque_origin());

        let partial = IframeSandbox::from_attr(Some("allow-scripts allow-forms"));
        assert!(partial.sandboxed && partial.allow_scripts && partial.allow_forms && !partial.allow_same_origin && partial.is_opaque_origin() && !partial.allow_top_navigation);

        let dom = slop_html::parse("<head><meta name='referrer' content='no-referrer'></head>");
        assert_eq!(meta_referrer_policy(&dom), Some(slop_net::ReferrerPolicy::NoReferrer));
    }

    #[test]
    fn csp3_base_uri_form_action_and_object_src() {
        let doc = url("https://accounts.google.com/v3/signin");
        let same = url("https://accounts.google.com/v3/next");
        let evil = url("https://evil.test/phish");

        // base-uri and form-action do NOT fall back to default-src.
        let mut h_default = Headers::new();
        h_default.push("Content-Security-Policy", "default-src 'none'");
        let csp_default = Csp::from_headers(&h_default);
        assert!(csp_default.allows_base_uri(&doc, &evil));
        assert!(csp_default.allows_form_action(&doc, &evil));
        // object-src DOES fall back to default-src.
        assert!(!csp_default.allows_object(&doc, &same));

        // Explicit base-uri, form-action, object-src.
        let mut h = Headers::new();
        h.push(
            "Content-Security-Policy",
            "base-uri 'self'; form-action 'self' https://login.partner.test; object-src 'none'",
        );
        let csp = Csp::from_headers(&h);
        assert!(csp.allows_base_uri(&doc, &same));
        assert!(!csp.allows_base_uri(&doc, &evil));
        assert!(csp.allows_form_action(&doc, &same));
        assert!(csp.allows_form_action(&doc, &url("https://login.partner.test/auth")));
        assert!(!csp.allows_form_action(&doc, &evil));
        assert!(!csp.allows_object(&doc, &same));
        assert!(!csp.allows_object(&doc, &evil));
    }

    #[test]
    fn csp3_worker_src_fallback_chain() {
        let doc = url("https://app.test/index.html");
        let same = url("https://app.test/worker.js");
        let cdn = url("https://cdn.test/worker.js");
        let blob = url("blob:https://app.test/1234");

        // 1. worker-src takes precedence over child-src/script-src/default-src.
        let mut h1 = Headers::new();
        h1.push("Content-Security-Policy", "default-src *; worker-src 'self' blob:");
        let csp1 = Csp::from_headers(&h1);
        assert!(csp1.allows_worker(&doc, &same));
        assert!(csp1.allows_worker(&doc, &blob));
        assert!(!csp1.allows_worker(&doc, &cdn));

        // 2. Falls back to child-src when worker-src is absent.
        let mut h2 = Headers::new();
        h2.push("Content-Security-Policy", "default-src *; child-src 'self'; script-src https://cdn.test");
        let csp2 = Csp::from_headers(&h2);
        assert!(csp2.allows_worker(&doc, &same));
        assert!(!csp2.allows_worker(&doc, &cdn));

        // 3. Falls back to script-src when worker-src and child-src are absent.
        let mut h3 = Headers::new();
        h3.push("Content-Security-Policy", "default-src 'none'; script-src https://cdn.test");
        let csp3 = Csp::from_headers(&h3);
        assert!(csp3.allows_worker(&doc, &cdn));
        assert!(!csp3.allows_worker(&doc, &same));

        // 4. Falls back to default-src when worker-src, child-src, script-src are absent.
        let mut h4 = Headers::new();
        h4.push("Content-Security-Policy", "default-src 'self'");
        let csp4 = Csp::from_headers(&h4);
        assert!(csp4.allows_worker(&doc, &same));
        assert!(!csp4.allows_worker(&doc, &cdn));
        assert!(!csp4.allows_worker(&doc, &blob));
    }

    #[test]
    fn csp3_script_src_attr_style_src_attr_and_allows_eval() {
        // script-src-attr overrides script-src for inline event handlers.
        let mut h = Headers::new();
        h.push(
            "Content-Security-Policy",
            "script-src 'nonce-abc' 'unsafe-inline'; script-src-attr 'none'; style-src 'unsafe-inline'; style-src-attr 'none'",
        );
        let csp = Csp::from_headers(&h);
        assert!(!csp.allows_inline_event_handler("alert(1)"));
        assert!(!csp.allows_inline_style_attr("color:red"));
        assert!(!csp.allows_eval());

        // Fallback to script-src / style-src / default-src.
        let mut h_fb = Headers::new();
        h_fb.push("Content-Security-Policy", "script-src 'unsafe-inline' 'unsafe-eval'; style-src 'unsafe-inline'");
        let csp_fb = Csp::from_headers(&h_fb);
        assert!(csp_fb.allows_inline_event_handler("doWork()"));
        assert!(csp_fb.allows_inline_style_attr("display:none"));
        assert!(csp_fb.allows_eval());

        // Nonce in script-src disables 'unsafe-inline' for fallback inline event handlers.
        let mut h_nonce = Headers::new();
        h_nonce.push("Content-Security-Policy", "script-src 'nonce-xyz' 'unsafe-inline'");
        let csp_nonce = Csp::from_headers(&h_nonce);
        assert!(!csp_nonce.allows_inline_event_handler("doWork()"));
        assert!(!csp_nonce.allows_eval());

        // No script-src or default-src -> eval is allowed.
        let mut h_img = Headers::new();
        h_img.push("Content-Security-Policy", "img-src 'none'");
        let csp_img = Csp::from_headers(&h_img);
        assert!(csp_img.allows_eval());

        // Multiple policies: both must allow eval.
        let mut h_multi = Headers::new();
        h_multi.push("Content-Security-Policy", "script-src 'unsafe-eval'");
        h_multi.push("Content-Security-Policy", "default-src 'self'");
        let csp_multi = Csp::from_headers(&h_multi);
        assert!(!csp_multi.allows_eval());
    }

    #[test]
    fn csp3_trusted_types_directives_and_google_headers() {
        // Default (no CSP): TT not required, any policy allowed, duplicates allowed.
        let empty = Csp::default();
        assert!(!empty.requires_trusted_types_for_script());
        assert!(empty.allows_trusted_type_policy("anything"));
        assert!(empty.allows_trusted_type_duplicates());

        // Google accounts.google.com real dual-header policy:
        let mut h_google = Headers::new();
        h_google.push(
            "Content-Security-Policy",
            "script-src 'report-sample' 'nonce-testNonce123' 'unsafe-inline'; object-src 'none'; base-uri 'self'; worker-src 'self'",
        );
        h_google.push("Content-Security-Policy", "require-trusted-types-for 'script'");
        let csp_google = Csp::from_headers(&h_google);
        let doc = url("https://accounts.google.com/v3/signin");
        assert!(csp_google.requires_trusted_types_for_script());
        assert!(csp_google.allows_trusted_type_policy("goog#html"));
        assert!(!csp_google.allows_eval());
        assert!(!csp_google.allows_object(&doc, &url("https://accounts.google.com/plugin.swf")));
        assert!(csp_google.allows_base_uri(&doc, &url("https://accounts.google.com/other")));
        assert!(!csp_google.allows_base_uri(&doc, &url("https://evil.test/")));
        assert!(csp_google.allows_worker(&doc, &url("https://accounts.google.com/sw.js")));
        assert!(!csp_google.allows_worker(&doc, &url("https://evil.test/sw.js")));

        // Policy allowlist without 'allow-duplicates'.
        let mut h_list = Headers::new();
        h_list.push("Content-Security-Policy", "require-trusted-types-for 'script'; trusted-types goog#html default");
        let csp_list = Csp::from_headers(&h_list);
        assert!(csp_list.requires_trusted_types_for_script());
        assert!(csp_list.allows_trusted_type_policy("goog#html"));
        assert!(csp_list.allows_trusted_type_policy("default"));
        assert!(!csp_list.allows_trusted_type_policy("evil"));
        assert!(!csp_list.allows_trusted_type_duplicates());

        // Wildcard + 'allow-duplicates'.
        let mut h_star = Headers::new();
        h_star.push("Content-Security-Policy", "trusted-types * 'allow-duplicates'");
        let csp_star = Csp::from_headers(&h_star);
        assert!(csp_star.allows_trusted_type_policy("any-policy"));
        assert!(csp_star.allows_trusted_type_duplicates());

        // 'none' and empty directive reject all policy names.
        let mut h_none = Headers::new();
        h_none.push("Content-Security-Policy", "trusted-types 'none'");
        let csp_none = Csp::from_headers(&h_none);
        assert!(!csp_none.allows_trusted_type_policy("default"));
        assert!(!csp_none.allows_trusted_type_policy("foo"));

        let mut h_empty_tt = Headers::new();
        h_empty_tt.push("Content-Security-Policy", "trusted-types");
        let csp_empty_tt = Csp::from_headers(&h_empty_tt);
        assert!(!csp_empty_tt.allows_trusted_type_policy("foo"));

        // Multiple headers intersect allowed policy names.
        let mut h_inter = Headers::new();
        h_inter.push("Content-Security-Policy", "trusted-types a b");
        h_inter.push("Content-Security-Policy", "trusted-types b c");
        let csp_inter = Csp::from_headers(&h_inter);
        assert!(!csp_inter.allows_trusted_type_policy("a"));
        assert!(csp_inter.allows_trusted_type_policy("b"));
        assert!(!csp_inter.allows_trusted_type_policy("c"));
    }

    #[test]
    fn report_only_violations_and_report_json() {
        let doc = url("https://app.test/page.html#frag");
        let mut h = Headers::new();
        h.push("Content-Security-Policy", "img-src 'none'; style-src *");
        h.push(
            "Content-Security-Policy-Report-Only",
            "img-src *; style-src 'none'; report-uri /csp-report",
        );
        let csp = Csp::from_headers(&h);

        // Enforced img-src 'none' blocks and reports violation with Disposition::Enforce.
        let (img_ok, img_v) = csp.check_image(&doc, &url("https://app.test/a.png"));
        assert!(!img_ok);
        assert_eq!(img_v.len(), 1);
        assert_eq!(img_v[0].disposition, Disposition::Enforce);
        assert_eq!(img_v[0].effective_directive, "img-src");
        assert_eq!(img_v[0].document_uri, "https://app.test/page.html");
        assert!(img_v[0].report_uris.is_empty());

        // Report-only style-src 'none' allows load but emits Disposition::Report with report-uri.
        let (style_ok, style_v) = csp.check_style_url(&doc, &url("https://app.test/s.css"), None);
        assert!(style_ok);
        assert_eq!(style_v.len(), 1);
        assert_eq!(style_v[0].disposition, Disposition::Report);
        assert_eq!(style_v[0].effective_directive, "style-src-elem");
        assert_eq!(style_v[0].report_uris, vec!["/csp-report"]);
        let json = style_v[0].to_report_json();
        assert!(json.contains("\"csp-report\""));
        assert!(json.contains("\"disposition\":\"report\""));
        assert!(json.contains("\"effective-directive\":\"style-src-elem\""));
        assert!(json.contains("\"blocked-uri\":\"https://app.test/s.css\""));

        // <meta> ignores report-uri and Content-Security-Policy-Report-Only.
        let dom = slop_html::parse(
            "<head><meta http-equiv='Content-Security-Policy' content=\"connect-src 'none'; report-uri /bad\"><meta http-equiv='Content-Security-Policy-Report-Only' content=\"img-src 'none'\"></head>",
        );
        let mut meta_csp = Csp::default();
        meta_csp.add_meta_policies(&dom);
        let (conn_ok, conn_v) = meta_csp.check_connect(&doc, &url("https://app.test/api"));
        assert!(!conn_ok);
        assert_eq!(conn_v.len(), 1);
        assert!(conn_v[0].report_uris.is_empty());
        let (m_img_ok, m_img_v) = meta_csp.check_image(&doc, &url("https://app.test/a.png"));
        assert!(m_img_ok);
        assert!(m_img_v.is_empty());
    }

    #[test]
    fn trusted_types_report_only_and_eval_trusted_types_eval() {
        let doc = url("https://app.test/tt.html");
        let mut h = Headers::new();
        h.push(
            "Content-Security-Policy-Report-Only",
            "require-trusted-types-for 'script'; trusted-types safe; report-uri /tt-report",
        );
        let csp = Csp::from_headers(&h);
        assert!(!csp.requires_trusted_types_for_script());
        assert!(csp.has_trusted_types_for_script());

        let (should_block, sink_v) = csp.check_trusted_types_sink(&doc, "Element innerHTML", "<b>hi</b>");
        assert!(!should_block);
        assert_eq!(sink_v.len(), 1);
        assert_eq!(sink_v[0].disposition, Disposition::Report);
        assert_eq!(sink_v[0].blocked_uri, "trusted-types-sink");
        assert_eq!(sink_v[0].effective_directive, "require-trusted-types-for");
        assert_eq!(sink_v[0].sample, "Element innerHTML|<b>hi</b>");
        assert_eq!(sink_v[0].report_uris, vec!["/tt-report"]);

        let (pol_ok, pol_v) = csp.check_trusted_type_policy(&doc, "evil", false);
        assert!(pol_ok);
        assert_eq!(pol_v.len(), 1);
        assert_eq!(pol_v[0].blocked_uri, "trusted-types-policy");
        assert_eq!(pol_v[0].effective_directive, "trusted-types");
        assert_eq!(pol_v[0].sample, "evil");

        // 'trusted-types-eval' allows eval when Trusted Types satisfied, blocks otherwise.
        let mut h_eval = Headers::new();
        h_eval.push(
            "Content-Security-Policy",
            "script-src 'trusted-types-eval' 'report-sample'; require-trusted-types-for 'script'",
        );
        let csp_eval = Csp::from_headers(&h_eval);
        let (ok_tt, v_tt) = csp_eval.check_eval(&doc, "1+1", true);
        assert!(ok_tt && v_tt.is_empty());
        let (ok_no_tt, v_no_tt) = csp_eval.check_eval(&doc, "1+1", false);
        assert!(!ok_no_tt && v_no_tt.len() == 1 && v_no_tt[0].sample == "1+1");

        // 'unsafe-hashes' allows inline style attr matching hash.
        let attr_src = "color:red";
        let digest = slop_net::sha::digest("SHA-256", attr_src.as_bytes()).unwrap();
        let hash_b64 = encode_base64(&digest);
        let mut h_uh = Headers::new();
        h_uh.push("Content-Security-Policy", format!("style-src-attr 'unsafe-hashes' 'sha256-{hash_b64}'"));
        let csp_uh = Csp::from_headers(&h_uh);
        assert!(csp_uh.allows_inline_style_attr(attr_src));
        assert!(!csp_uh.allows_inline_style_attr("color:blue"));
    }

    #[test]
    fn wasm_unsafe_eval_javascript_url_media_font_and_meta_rules() {
        let doc = url("https://app.test/index.html");

        // 1. wasm-unsafe-eval
        let mut h_default = Headers::new();
        h_default.push("Content-Security-Policy", "default-src 'self' 'unsafe-inline'");
        let csp_def = Csp::from_headers(&h_default);
        assert!(!csp_def.allows_wasm_eval());
        let (w_ok, w_v) = csp_def.check_wasm_eval(&doc);
        assert!(!w_ok);
        assert_eq!(w_v.len(), 1);
        assert_eq!(w_v[0].blocked_uri, "wasm-eval");
        assert_eq!(w_v[0].effective_directive, "script-src");
        assert_eq!(w_v[0].violated_directive, "script-src");

        let mut h_wasm = Headers::new();
        h_wasm.push("Content-Security-Policy", "script-src 'self' 'wasm-unsafe-eval'");
        let csp_wasm = Csp::from_headers(&h_wasm);
        assert!(csp_wasm.allows_wasm_eval());
        assert!(!csp_wasm.allows_eval());

        let mut h_eval = Headers::new();
        h_eval.push("Content-Security-Policy", "script-src 'self' 'unsafe-eval'");
        let csp_eval = Csp::from_headers(&h_eval);
        assert!(csp_eval.allows_wasm_eval());
        assert!(csp_eval.allows_eval());

        // 2. javascript: URL with 'unsafe-hashes' uses script-src-elem
        let js_url = "javascript:navigated();";
        let digest = slop_net::sha::digest("SHA-256", js_url.as_bytes()).unwrap();
        let b64 = encode_base64(&digest);
        let mut h_js = Headers::new();
        h_js.push("Content-Security-Policy", format!("script-src 'unsafe-hashes' 'sha256-{b64}'"));
        let csp_js = Csp::from_headers(&h_js);
        assert!(csp_js.allows_javascript_url(js_url));
        let (bad_ok, bad_v) = csp_js.check_javascript_url(&doc, "javascript:evil();");
        assert!(!bad_ok);
        assert_eq!(bad_v[0].blocked_uri, "inline");
        assert_eq!(bad_v[0].effective_directive, "script-src-elem");

        // Missing 'unsafe-hashes' blocks javascript: URL even with matching hash
        let mut h_no_uh = Headers::new();
        h_no_uh.push("Content-Security-Policy", format!("script-src 'sha256-{b64}'"));
        let csp_no_uh = Csp::from_headers(&h_no_uh);
        assert!(!csp_no_uh.allows_javascript_url(js_url));

        // 3. media-src and font-src emit violations
        let mut h_mf = Headers::new();
        h_mf.push("Content-Security-Policy", "media-src 'none'; font-src 'self'");
        let csp_mf = Csp::from_headers(&h_mf);
        let (m_ok, m_v) = csp_mf.check_media(&doc, &url("https://app.test/v.webm"));
        assert!(!m_ok && m_v[0].effective_directive == "media-src");
        let (f_ok, f_v) = csp_mf.check_font(&doc, &url("https://cdn.test/a.woff2"));
        assert!(!f_ok && f_v[0].effective_directive == "font-src");

        // 4. <meta> outside <head> and `sandbox` in <meta> are ignored, and has_header_policy() is false
        let dom = slop_html::parse(
            "<head><meta http-equiv='Content-Security-Policy' content=\"sandbox; img-src 'self'\"></head><body><meta http-equiv='Content-Security-Policy' content=\"script-src 'none'\"></body>",
        );
        let mut meta_csp = Csp::default();
        meta_csp.add_meta_policies(&dom);
        assert!(!meta_csp.has_header_policy());
        assert!(meta_csp.sandbox().is_none());
        assert!(meta_csp.allows_inline_script(None, "ok()"));
        assert!(!meta_csp.allows_image(&doc, &url("https://other.test/a.png")));
    }
}
