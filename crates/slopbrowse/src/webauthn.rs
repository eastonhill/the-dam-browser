//! Platform-independent WebAuthn / Passkeys broker logic.
//!
//! Security boundary:
//! * Every WebAuthn operation executes exclusively in the privileged browser
//!   process — never in a sandboxed renderer.
//! * The browser validates `rpId` against the **browser-verified** document
//!   origin (enforcing Secure Contexts, Public Suffix rejection, IP-literal
//!   restrictions, and strict domain suffix matching).
//! * The browser itself builds `clientDataJSON` from the verified origin and
//!   raw challenge bytes; a renderer is never allowed to supply a pre-built
//!   `clientDataJSON` or forge an `origin`.
//!
//! On Windows this module delegates authenticator operations to
//! [`win`] (`webauthn_win.rs`), which dynamically loads `webauthn.dll` with
//! zero external crate dependencies.

#![allow(dead_code)]

use slop_url::Url;
use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::atomic::{AtomicIsize, Ordering};

#[allow(dead_code)]
static PARENT_WINDOW_HWND: AtomicIsize = AtomicIsize::new(0);

/// Record the main browser window's native handle (Windows `HWND`) so OS
/// WebAuthn / Windows Hello prompts parent cleanly to the browser window.
#[allow(dead_code)]
pub fn set_parent_window_hwnd(hwnd: isize) {
    PARENT_WINDOW_HWND.store(hwnd, Ordering::Relaxed);
}

/// Return the recorded browser window handle (or `0` when headless/unset).
#[allow(dead_code)]
pub fn parent_window_hwnd() -> isize {
    PARENT_WINDOW_HWND.load(Ordering::Relaxed)
}

#[cfg(windows)]
#[path = "webauthn_win.rs"]
pub mod win;

/// `CollectedClientData.type` for `navigator.credentials.create()`.
pub const CLIENT_DATA_TYPE_CREATE: &str = "webauthn.create";
/// `CollectedClientData.type` for `navigator.credentials.get()`.
pub const CLIENT_DATA_TYPE_GET: &str = "webauthn.get";

/// Maximum user handle length per WebAuthn Level 2/3 and Windows `WEBAUTHN_MAX_USER_ID_LENGTH`.
pub const MAX_USER_ID_LEN: usize = 64;
/// Upper bound on challenge size to prevent memory/IPC abuse from a compromised renderer.
pub const MAX_CHALLENGE_LEN: usize = 4096;
/// Upper bound on an individual credential ID length.
pub const MAX_CREDENTIAL_ID_LEN: usize = 1024;
/// Upper bound on `excludeCredentials` / `allowCredentials` list length.
pub const MAX_CREDENTIALS_LIST: usize = 256;
/// Upper bound on `pubKeyCredParams` list length.
pub const MAX_PUB_KEY_CRED_PARAMS: usize = 64;
/// Upper bound on RP / user display string lengths.
pub const MAX_ENTITY_STRING_LEN: usize = 1024;
/// Default ceremony timeout (60 seconds) when caller specifies `0`.
pub const DEFAULT_TIMEOUT_MS: u32 = 60_000;
/// Maximum ceremony timeout (10 minutes).
pub const MAX_TIMEOUT_MS: u32 = 600_000;

/// Standard COSE algorithm identifiers (IANA COSE Algorithms Registry).
pub const COSE_ALG_ES256: i32 = -7;
pub const COSE_ALG_EDDSA: i32 = -8;
pub const COSE_ALG_ES384: i32 = -35;
pub const COSE_ALG_ES512: i32 = -36;
pub const COSE_ALG_PS256: i32 = -37;
pub const COSE_ALG_PS384: i32 = -38;
pub const COSE_ALG_PS512: i32 = -39;
pub const COSE_ALG_RS256: i32 = -257;
pub const COSE_ALG_RS384: i32 = -258;
pub const COSE_ALG_RS512: i32 = -259;

/// Well-known COSE public key signature algorithms used by WebAuthn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CoseAlgorithm {
    /// ECDSA w/ SHA-256 on P-256 (`-7`).
    Es256,
    /// EdDSA / Ed25519 (`-8`).
    EdDsa,
    /// ECDSA w/ SHA-384 on P-384 (`-35`).
    Es384,
    /// ECDSA w/ SHA-512 on P-521 (`-36`).
    Es512,
    /// RSASSA-PSS w/ SHA-256 (`-37`).
    Ps256,
    /// RSASSA-PSS w/ SHA-384 (`-38`).
    Ps384,
    /// RSASSA-PSS w/ SHA-512 (`-39`).
    Ps512,
    /// RSASSA-PKCS1-v1_5 w/ SHA-256 (`-257`).
    Rs256,
    /// RSASSA-PKCS1-v1_5 w/ SHA-384 (`-258`).
    Rs384,
    /// RSASSA-PKCS1-v1_5 w/ SHA-512 (`-259`).
    Rs512,
    /// Any other COSE algorithm identifier.
    Other(i32),
}

impl CoseAlgorithm {
    pub const fn from_i32(alg: i32) -> Self {
        match alg {
            COSE_ALG_ES256 => Self::Es256,
            COSE_ALG_EDDSA => Self::EdDsa,
            COSE_ALG_ES384 => Self::Es384,
            COSE_ALG_ES512 => Self::Es512,
            COSE_ALG_PS256 => Self::Ps256,
            COSE_ALG_PS384 => Self::Ps384,
            COSE_ALG_PS512 => Self::Ps512,
            COSE_ALG_RS256 => Self::Rs256,
            COSE_ALG_RS384 => Self::Rs384,
            COSE_ALG_RS512 => Self::Rs512,
            other => Self::Other(other),
        }
    }

    pub const fn to_i32(self) -> i32 {
        match self {
            Self::Es256 => COSE_ALG_ES256,
            Self::EdDsa => COSE_ALG_EDDSA,
            Self::Es384 => COSE_ALG_ES384,
            Self::Es512 => COSE_ALG_ES512,
            Self::Ps256 => COSE_ALG_PS256,
            Self::Ps384 => COSE_ALG_PS384,
            Self::Ps512 => COSE_ALG_PS512,
            Self::Rs256 => COSE_ALG_RS256,
            Self::Rs384 => COSE_ALG_RS384,
            Self::Rs512 => COSE_ALG_RS512,
            Self::Other(v) => v,
        }
    }
}

/// Standard W3C WebAuthn `DOMException` error categories.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WebAuthnErrorKind {
    SecurityError,
    NotAllowedError,
    InvalidStateError,
    NotSupportedError,
    ConstraintError,
    AbortError,
    TypeError,
    UnknownError,
}

impl WebAuthnErrorKind {
    /// Returns the exact W3C `DOMException` name for this error category.
    pub const fn dom_name(self) -> &'static str {
        match self {
            Self::SecurityError => "SecurityError",
            Self::NotAllowedError => "NotAllowedError",
            Self::InvalidStateError => "InvalidStateError",
            Self::NotSupportedError => "NotSupportedError",
            Self::ConstraintError => "ConstraintError",
            Self::AbortError => "AbortError",
            Self::TypeError => "TypeError",
            Self::UnknownError => "UnknownError",
        }
    }
}

/// Error returned by WebAuthn broker validation or platform authenticator calls.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebAuthnError {
    pub kind: WebAuthnErrorKind,
    pub message: String,
    pub os_code: Option<i32>,
}

impl WebAuthnError {
    pub fn new(kind: WebAuthnErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into(), os_code: None }
    }

    pub fn with_os_code(kind: WebAuthnErrorKind, message: impl Into<String>, os_code: i32) -> Self {
        Self { kind, message: message.into(), os_code: Some(os_code) }
    }

    pub fn security(message: impl Into<String>) -> Self {
        Self::new(WebAuthnErrorKind::SecurityError, message)
    }

    pub fn not_allowed(message: impl Into<String>) -> Self {
        Self::new(WebAuthnErrorKind::NotAllowedError, message)
    }

    pub fn invalid_state(message: impl Into<String>) -> Self {
        Self::new(WebAuthnErrorKind::InvalidStateError, message)
    }

    pub fn not_supported(message: impl Into<String>) -> Self {
        Self::new(WebAuthnErrorKind::NotSupportedError, message)
    }

    pub fn constraint(message: impl Into<String>) -> Self {
        Self::new(WebAuthnErrorKind::ConstraintError, message)
    }

    pub fn abort(message: impl Into<String>) -> Self {
        Self::new(WebAuthnErrorKind::AbortError, message)
    }

    pub fn type_error(message: impl Into<String>) -> Self {
        Self::new(WebAuthnErrorKind::TypeError, message)
    }

    pub fn unknown(message: impl Into<String>) -> Self {
        Self::new(WebAuthnErrorKind::UnknownError, message)
    }

    pub const fn dom_name(&self) -> &'static str {
        self.kind.dom_name()
    }
}

impl fmt::Display for WebAuthnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.os_code {
            Some(code) => write!(f, "{}: {} (0x{:08X})", self.dom_name(), self.message, code as u32),
            None => write!(f, "{}: {}", self.dom_name(), self.message),
        }
    }
}

impl std::error::Error for WebAuthnError {}

/// IPC-serializable credential descriptor (`PublicKeyCredentialDescriptor`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialDescriptor {
    pub id: Vec<u8>,
    pub transports: Vec<String>,
}

/// `UserVerificationRequirement` enum.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum UserVerification {
    Required,
    #[default]
    Preferred,
    Discouraged,
}

/// `ResidentKeyRequirement` enum.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ResidentKey {
    Required,
    Preferred,
    #[default]
    Discouraged,
}

/// `AttestationConveyancePreference` enum.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum AttestationPref {
    #[default]
    None,
    Indirect,
    Direct,
    Enterprise,
}

/// Opaque 16-byte cancellation identifier (Windows `GUID`) used to abort an
/// in-flight WebAuthn ceremony (e.g. on tab close, navigation, or `AbortSignal`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CancellationId(pub [u8; 16]);

/// Browser-side request for `navigator.credentials.create({ publicKey })`.
///
/// `origin` MUST come from the browser's committed document origin, never from
/// untrusted renderer input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MakeCredentialRequest {
    pub origin: String,
    pub rp_id: Option<String>,
    pub rp_name: String,
    pub user_id: Vec<u8>,
    pub user_name: String,
    pub user_display_name: String,
    pub challenge: Vec<u8>,
    pub pub_key_cred_params: Vec<i32>,
    pub exclude_credentials: Vec<CredentialDescriptor>,
    pub timeout_ms: u32,
    pub user_verification: UserVerification,
    pub resident_key: ResidentKey,
    pub attestation: AttestationPref,
    pub cross_origin: bool,
}

/// Browser-side response for `navigator.credentials.create({ publicKey })`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MakeCredentialResponse {
    pub credential_id: Vec<u8>,
    pub client_data_json: Vec<u8>,
    pub attestation_object: Vec<u8>,
    pub transports: Vec<String>,
}

/// Browser-side request for `navigator.credentials.get({ publicKey })`.
///
/// `origin` MUST come from the browser's committed document origin, never from
/// untrusted renderer input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GetAssertionRequest {
    pub origin: String,
    pub rp_id: Option<String>,
    pub challenge: Vec<u8>,
    pub allow_credentials: Vec<CredentialDescriptor>,
    pub timeout_ms: u32,
    pub user_verification: UserVerification,
    pub cross_origin: bool,
}

/// Browser-side response for `navigator.credentials.get({ publicKey })`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GetAssertionResponse {
    pub credential_id: Vec<u8>,
    pub client_data_json: Vec<u8>,
    pub authenticator_data: Vec<u8>,
    pub signature: Vec<u8>,
    pub user_handle: Option<Vec<u8>>,
}

/// Encode bytes using RFC 4648 §5 base64url without `=` padding.
pub fn base64url_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((input.len() * 4 + 2) / 3);
    let mut chunks = input.chunks_exact(3);
    for chunk in &mut chunks {
        let n = ((chunk[0] as u32) << 16) | ((chunk[1] as u32) << 8) | (chunk[2] as u32);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        out.push(TABLE[(n & 0x3F) as usize] as char);
    }
    let rem = chunks.remainder();
    match rem.len() {
        1 => {
            let n = (rem[0] as u32) << 16;
            out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        }
        2 => {
            let n = ((rem[0] as u32) << 16) | ((rem[1] as u32) << 8);
            out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        }
        _ => {}
    }
    out
}

/// Decode RFC 4648 §5 base64url (unpadded, or optionally padded).
pub fn base64url_decode(input: &str) -> Result<Vec<u8>, WebAuthnError> {
    let bytes = input.as_bytes();
    let trimmed = bytes.strip_suffix(b"==").or_else(|| bytes.strip_suffix(b"=")).unwrap_or(bytes);
    if trimmed.len() % 4 == 1 {
        return Err(WebAuthnError::type_error("invalid base64url length"));
    }
    let decode_val = |b: u8| -> Result<u8, WebAuthnError> {
        match b {
            b'A'..=b'Z' => Ok(b - b'A'),
            b'a'..=b'z' => Ok(b - b'a' + 26),
            b'0'..=b'9' => Ok(b - b'0' + 52),
            b'-' => Ok(62),
            b'_' => Ok(63),
            _ => Err(WebAuthnError::type_error("invalid base64url character")),
        }
    };
    let mut out = Vec::with_capacity((trimmed.len() * 3) / 4);
    let mut chunks = trimmed.chunks_exact(4);
    for chunk in &mut chunks {
        let a = decode_val(chunk[0])? as u32;
        let b = decode_val(chunk[1])? as u32;
        let c = decode_val(chunk[2])? as u32;
        let d = decode_val(chunk[3])? as u32;
        let n = (a << 18) | (b << 12) | (c << 6) | d;
        out.push(((n >> 16) & 0xFF) as u8);
        out.push(((n >> 8) & 0xFF) as u8);
        out.push((n & 0xFF) as u8);
    }
    let rem = chunks.remainder();
    match rem.len() {
        2 => {
            let a = decode_val(rem[0])? as u32;
            let b = decode_val(rem[1])? as u32;
            let n = (a << 18) | (b << 12);
            out.push(((n >> 16) & 0xFF) as u8);
        }
        3 => {
            let a = decode_val(rem[0])? as u32;
            let b = decode_val(rem[1])? as u32;
            let c = decode_val(rem[2])? as u32;
            let n = (a << 18) | (b << 12) | (c << 6);
            out.push(((n >> 16) & 0xFF) as u8);
            out.push(((n >> 8) & 0xFF) as u8);
        }
        _ => {}
    }
    Ok(out)
}

/// Append a JSON-escaped string (without surrounding quotes) per RFC 8259 §7.
fn json_escape_into(out: &mut String, s: &str) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let b = c as u8;
                out.push_str("\\u00");
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0F) as usize] as char);
            }
            c => out.push(c),
        }
    }
}

/// Build browser-owned UTF-8 `clientDataJSON` per W3C WebAuthn §5.8.1.1.
///
/// Format:
/// `{"type":"webauthn.create"|"webauthn.get","challenge":"<base64url>","origin":"<origin>","crossOrigin":<bool>}`
pub fn build_client_data_json(kind: &str, challenge: &[u8], origin: &str, cross_origin: bool) -> Vec<u8> {
    let challenge_b64 = base64url_encode(challenge);
    let mut json = String::with_capacity(64 + kind.len() + challenge_b64.len() + origin.len());
    json.push_str("{\"type\":\"");
    json_escape_into(&mut json, kind);
    json.push_str("\",\"challenge\":\"");
    json.push_str(&challenge_b64);
    json.push_str("\",\"origin\":\"");
    json_escape_into(&mut json, origin);
    json.push_str("\",\"crossOrigin\":");
    json.push_str(if cross_origin { "true" } else { "false" });
    json.push('}');
    json.into_bytes()
}

/// Returns `true` if `host` is a loopback host (`localhost`, `*.localhost`,
/// `127.0.0.0/8`, or `[::1]` / `::1`).
fn is_loopback_host(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".localhost") {
        return true;
    }
    if lower == "[::1]" || lower == "::1" {
        return true;
    }
    if let Ok(v4) = lower.parse::<Ipv4Addr>() {
        return v4.is_loopback();
    }
    if let Some(inner) = lower.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        if let Ok(v6) = inner.parse::<Ipv6Addr>() {
            return v6.is_loopback();
        }
    }
    false
}

/// Returns `true` if `host` is an IPv4 or IPv6 literal (with or without `[...]`).
fn is_ip_literal(host: &str) -> bool {
    if host.parse::<Ipv4Addr>().is_ok() {
        return true;
    }
    let stripped = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(host);
    if stripped.parse::<Ipv6Addr>().is_ok() {
        return true;
    }
    false
}

/// Returns `true` if `origin` qualifies as a WebAuthn Secure Context
/// (`https://` with a non-empty host, or loopback `http://`).
pub fn is_secure_context(origin: &Url) -> bool {
    if origin.origin() == "null" {
        return false;
    }
    let Some(host) = origin.host() else {
        return false;
    };
    if host.is_empty() {
        return false;
    }
    match origin.scheme() {
        "https" => true,
        "http" => is_loopback_host(host),
        _ => false,
    }
}

/// Supplemental list of high-risk multi-label public suffixes (both ICANN and
/// private-section cloud/hosting domains) checked in addition to `slop_net::site`.
///
/// This guarantees WebAuthn rejects dangerous shared-hosting suffixes such as
/// `googleusercontent.com` and `appspot.com` even before a full Mozilla PSL
/// table is wired into `slop_net`.
const SUPPLEMENTAL_PUBLIC_SUFFIXES: &[&str] = &[
    // Google-owned multi-tenant / user-content suffixes
    "googleusercontent.com",
    "appspot.com",
    "firebaseapp.com",
    "web.app",
    "run.app",
    "a.run.app",
    "cloudfunctions.net",
    "googleapis.com",
    "storage.googleapis.com",
    "withgoogle.com",
    "cloud.goog",
    "googlezip.net",
    "blogspot.com",
    // Major multi-tenant developer & cloud hosting suffixes
    "github.io",
    "gitlab.io",
    "githubusercontent.com",
    "pages.dev",
    "workers.dev",
    "herokuapp.com",
    "netlify.app",
    "vercel.app",
    "now.sh",
    "amazonaws.com",
    "s3.amazonaws.com",
    "cloudfront.net",
    "azurewebsites.net",
    "wordpress.com",
    "fly.dev",
    "onrender.com",
    "glitch.me",
    "neocities.org",
    "tumblr.com",
    "eu.org",
    "uk.com",
    "pp.se",
    // Multi-level national public suffixes
    "co.uk",
    "org.uk",
    "ac.uk",
    "gov.uk",
    "me.uk",
    "ltd.uk",
    "plc.uk",
    "sch.uk",
    "com.au",
    "net.au",
    "org.au",
    "gov.au",
    "edu.au",
    "co.jp",
    "ne.jp",
    "or.jp",
    "ac.jp",
    "go.jp",
    "com.br",
    "net.br",
    "org.br",
    "gov.br",
    "com.cn",
    "net.cn",
    "org.cn",
    "gov.cn",
    "co.in",
    "co.nz",
    "co.za",
    "co.kr",
    "com.mx",
    "com.tr",
    "com.tw",
    "com.hk",
    "com.sg",
];

/// Returns `true` if `domain` (already lowercased, without leading/trailing dots)
/// is a Public Suffix and therefore MUST NOT be accepted as a WebAuthn `rpId`.
///
/// `localhost` is explicitly excluded because RFC 6761 / Secure Contexts allow
/// `rpId = "localhost"` on loopback origins.
pub fn is_public_suffix(domain: &str) -> bool {
    let lower = domain.trim_end_matches('.').to_ascii_lowercase();
    if lower.is_empty() {
        return true;
    }
    if lower == "localhost" {
        return false;
    }
    // Single-label domains (TLDs like "com", "org", "uk", "io", etc.) are always public suffixes.
    if !lower.contains('.') {
        return true;
    }
    if SUPPLEMENTAL_PUBLIC_SUFFIXES.contains(&lower.as_str()) {
        return true;
    }
    if slop_net::is_public_suffix(&lower) {
        return true;
    }
    // Probe `slop_net::site`: if prepending a synthetic label `x.` yields
    // `x.<domain>` as the registrable site, then `<domain>` itself is a public
    // suffix according to `slop_net`'s Public Suffix List.
    let probe = format!("x.{lower}");
    slop_net::site(&probe) == probe
}

/// Validate that `domain` is a syntactically well-formed ASCII/punycode DNS name
/// (RFC 1034/1123 LDH labels, no empty labels, no leading/trailing dots).
fn is_valid_domain_syntax(domain: &str) -> bool {
    if domain.is_empty() || domain.len() > 253 {
        return false;
    }
    if domain.starts_with('.') || domain.ends_with('.') {
        return false;
    }
    for label in domain.split('.') {
        if label.is_empty() || label.len() > 63 {
            return false;
        }
        if label.starts_with('-') || label.ends_with('-') {
            return false;
        }
        if !label.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
            return false;
        }
    }
    true
}

/// Strictly validate and resolve the effective Relying Party ID (`rpId`) for
/// a WebAuthn ceremony against the browser-verified `origin`.
///
/// Security invariants enforced:
/// 1. `origin` MUST be a Secure Context (`https://` or loopback `http://`).
/// 2. `origin` MUST NOT be opaque or contain embedded userinfo credentials.
/// 3. `rpId` MUST NOT contain ports, paths, control chars, whitespace, or
///    invalid domain syntax.
/// 4. IP literals are rejected as `rpId` unless `rpId` is an exact match with
///    `origin.host()`; suffix matching is NEVER performed on IP literals.
/// 5. Public suffixes (`com`, `co.uk`, `github.io`, `googleusercontent.com`,
///    `appspot.com`, etc.) are ALWAYS rejected as `rpId`.
/// 6. `origin_host == rp_id || origin_host.ends_with(&format!(".{rp_id}"))`.
pub fn validate_rp_id(origin: &Url, requested_rp_id: Option<&str>) -> Result<String, WebAuthnError> {
    if !is_secure_context(origin) {
        return Err(WebAuthnError::security(
            "WebAuthn is only permitted in secure contexts (https:// or loopback http://)",
        ));
    }
    if !origin.username().is_empty() || !origin.password().is_empty() {
        return Err(WebAuthnError::security("WebAuthn origin must not contain credentials"));
    }

    let origin_host = origin
        .host()
        .ok_or_else(|| WebAuthnError::security("WebAuthn origin is missing a host"))?
        .to_ascii_lowercase();

    let origin_is_ip = is_ip_literal(&origin_host);

    let effective_rp_id = match requested_rp_id {
        None => origin_host.clone(),
        Some(raw) => {
            if raw.is_empty() || raw.len() > 253 {
                return Err(WebAuthnError::security("invalid rpId: empty or exceeds 253 bytes"));
            }
            if raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
                return Err(WebAuthnError::security("invalid rpId: contains control characters or whitespace"));
            }

            // Allow exact IP-literal match only when the origin itself is that IP literal.
            let raw_lower = raw.to_ascii_lowercase();
            if origin_is_ip {
                if raw_lower == origin_host {
                    return Ok(origin_host);
                }
                return Err(WebAuthnError::security(
                    "invalid rpId: IP literal origin only permits exact host match",
                ));
            }

            // Reject anything resembling a URL, port, path, query, fragment, userinfo, or IPv6 bracket.
            if raw.bytes().any(|b| matches!(b, b':' | b'/' | b'\\' | b'?' | b'#' | b'@' | b'%' | b'[' | b']')) {
                return Err(WebAuthnError::security("invalid rpId: must be a bare domain name without port or path"));
            }

            // Reject leading/trailing/consecutive dots before URL host canonicalisation.
            if raw.starts_with('.') || raw.ends_with('.') || raw.contains("..") {
                return Err(WebAuthnError::security("invalid rpId: malformed domain dots"));
            }

            // Canonicalise via WHATWG URL host parser (handles IDNA / Punycode and catches
            // obfuscated IPv4 encodings like decimal `2130706433` or hex `0x7f000001`).
            let parsed = Url::parse(&format!("https://{raw}/"))
                .map_err(|_| WebAuthnError::security("invalid rpId: not a valid domain string"))?;
            if parsed.port().is_some()
                || !parsed.username().is_empty()
                || !parsed.password().is_empty()
                || parsed.path() != "/"
                || parsed.query().is_some()
                || parsed.fragment().is_some()
            {
                return Err(WebAuthnError::security("invalid rpId: must be a bare domain string"));
            }
            let host = parsed
                .host()
                .ok_or_else(|| WebAuthnError::security("invalid rpId: missing host"))?
                .to_ascii_lowercase();

            if is_ip_literal(&host) {
                return Err(WebAuthnError::security("invalid rpId: IP literals are not valid domain rpIds"));
            }
            if !is_valid_domain_syntax(&host) {
                return Err(WebAuthnError::security("invalid rpId: invalid domain label syntax"));
            }
            host
        }
    };

    // Exact match on an IP-literal loopback/HTTPS origin when `requested_rp_id` was `None`.
    if origin_is_ip {
        return Ok(effective_rp_id);
    }

    if !is_valid_domain_syntax(&effective_rp_id) {
        return Err(WebAuthnError::security("invalid rpId: invalid domain syntax"));
    }

    // Reject Public Suffixes (e.g., `com`, `co.uk`, `github.io`, `googleusercontent.com`).
    if is_public_suffix(&effective_rp_id) {
        return Err(WebAuthnError::security(format!(
            "invalid rpId '{effective_rp_id}': public suffixes are forbidden"
        )));
    }

    // Strict domain suffix match: exact host or proper subdomain boundary (`.rpId`).
    let matches_origin = origin_host == effective_rp_id
        || (origin_host.len() > effective_rp_id.len()
            && origin_host.ends_with(&effective_rp_id)
            && origin_host.as_bytes()[origin_host.len() - effective_rp_id.len() - 1] == b'.');

    if !matches_origin {
        return Err(WebAuthnError::security(format!(
            "rpId '{effective_rp_id}' is not a registrable domain suffix of origin host '{origin_host}'"
        )));
    }

    Ok(effective_rp_id)
}

fn validate_entity_str(name: &str, value: &str) -> Result<(), WebAuthnError> {
    if value.len() > MAX_ENTITY_STRING_LEN {
        return Err(WebAuthnError::type_error(format!("{name} exceeds maximum length")));
    }
    if value.contains('\0') {
        return Err(WebAuthnError::type_error(format!("{name} must not contain NUL bytes")));
    }
    Ok(())
}

fn validate_challenge(challenge: &[u8]) -> Result<(), WebAuthnError> {
    if challenge.is_empty() {
        return Err(WebAuthnError::type_error("challenge must not be empty"));
    }
    if challenge.len() > MAX_CHALLENGE_LEN {
        return Err(WebAuthnError::type_error("challenge exceeds maximum length"));
    }
    Ok(())
}

fn validate_credential_list(list: &[CredentialDescriptor]) -> Result<(), WebAuthnError> {
    if list.len() > MAX_CREDENTIALS_LIST {
        return Err(WebAuthnError::type_error("credential descriptor list exceeds maximum length"));
    }
    for desc in list {
        if desc.id.is_empty() || desc.id.len() > MAX_CREDENTIAL_ID_LEN {
            return Err(WebAuthnError::type_error("credential descriptor id has invalid length"));
        }
    }
    Ok(())
}

/// Clamp timeout into a safe range (`DEFAULT_TIMEOUT_MS` if 0, at most `MAX_TIMEOUT_MS`).
pub fn clamp_timeout_ms(timeout_ms: u32) -> u32 {
    if timeout_ms == 0 {
        DEFAULT_TIMEOUT_MS
    } else {
        timeout_ms.min(MAX_TIMEOUT_MS)
    }
}

/// Validate a [`MakeCredentialRequest`] and construct the browser-owned
/// `(canonical_origin, effective_rp_id, client_data_json)`.
pub fn prepare_make_credential(req: &MakeCredentialRequest) -> Result<(String, String, Vec<u8>), WebAuthnError> {
    let origin_url = Url::parse(&req.origin)
        .map_err(|_| WebAuthnError::security("invalid WebAuthn origin URL"))?;
    let effective_rp_id = validate_rp_id(&origin_url, req.rp_id.as_deref())?;
    let canonical_origin = origin_url.origin();

    validate_challenge(&req.challenge)?;
    if req.user_id.is_empty() || req.user_id.len() > MAX_USER_ID_LEN {
        return Err(WebAuthnError::type_error(format!(
            "user.id must be between 1 and {MAX_USER_ID_LEN} bytes"
        )));
    }
    validate_entity_str("rp.name", &req.rp_name)?;
    validate_entity_str("user.name", &req.user_name)?;
    validate_entity_str("user.displayName", &req.user_display_name)?;
    if req.pub_key_cred_params.len() > MAX_PUB_KEY_CRED_PARAMS {
        return Err(WebAuthnError::type_error("pubKeyCredParams exceeds maximum length"));
    }
    validate_credential_list(&req.exclude_credentials)?;

    let client_data_json =
        build_client_data_json(CLIENT_DATA_TYPE_CREATE, &req.challenge, &canonical_origin, req.cross_origin);

    Ok((canonical_origin, effective_rp_id, client_data_json))
}

/// Validate a [`GetAssertionRequest`] and construct the browser-owned
/// `(canonical_origin, effective_rp_id, client_data_json)`.
pub fn prepare_get_assertion(req: &GetAssertionRequest) -> Result<(String, String, Vec<u8>), WebAuthnError> {
    let origin_url = Url::parse(&req.origin)
        .map_err(|_| WebAuthnError::security("invalid WebAuthn origin URL"))?;
    let effective_rp_id = validate_rp_id(&origin_url, req.rp_id.as_deref())?;
    let canonical_origin = origin_url.origin();

    validate_challenge(&req.challenge)?;
    validate_credential_list(&req.allow_credentials)?;

    let client_data_json =
        build_client_data_json(CLIENT_DATA_TYPE_GET, &req.challenge, &canonical_origin, req.cross_origin);

    Ok((canonical_origin, effective_rp_id, client_data_json))
}

/// Returns the host platform WebAuthn API version (0 if unavailable).
pub fn api_version() -> u32 {
    #[cfg(windows)]
    {
        win::api_version()
    }
    #[cfg(not(windows))]
    {
        0
    }
}

/// Corresponds to `PublicKeyCredential.isUserVerifyingPlatformAuthenticatorAvailable()`.
pub fn is_uvpaa() -> bool {
    #[cfg(windows)]
    {
        win::is_uvpaa()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Allocate a platform cancellation handle that can be passed to
/// [`make_credential_cancellable`] / [`get_assertion_cancellable`] and later
/// cancelled with [`cancel_operation`].
pub fn new_cancellation_id() -> Result<CancellationId, WebAuthnError> {
    #[cfg(windows)]
    {
        win::get_cancellation_id()
    }
    #[cfg(not(windows))]
    {
        Err(WebAuthnError::not_supported("WebAuthn is not supported on this platform"))
    }
}

/// Cancel an in-flight WebAuthn ceremony associated with `id`.
pub fn cancel_operation(id: &CancellationId) -> Result<(), WebAuthnError> {
    #[cfg(windows)]
    {
        win::cancel_current_operation(id)
    }
    #[cfg(not(windows))]
    {
        let _ = id;
        Err(WebAuthnError::not_supported("WebAuthn is not supported on this platform"))
    }
}

/// Perform `navigator.credentials.create({ publicKey })` via the OS authenticator.
pub fn make_credential(hwnd: isize, req: &MakeCredentialRequest) -> Result<MakeCredentialResponse, WebAuthnError> {
    make_credential_cancellable(hwnd, req, None)
}

/// Perform `navigator.credentials.create({ publicKey })` with an optional cancellation handle.
pub fn make_credential_cancellable(
    hwnd: isize,
    req: &MakeCredentialRequest,
    cancel_id: Option<&CancellationId>,
) -> Result<MakeCredentialResponse, WebAuthnError> {
    let (_canonical_origin, effective_rp_id, client_data_json) = prepare_make_credential(req)?;
    #[cfg(windows)]
    {
        win::make_credential(hwnd, &effective_rp_id, client_data_json, req, cancel_id)
    }
    #[cfg(not(windows))]
    {
        let _ = (hwnd, effective_rp_id, client_data_json, cancel_id);
        Err(WebAuthnError::not_supported("WebAuthn is not supported on this platform"))
    }
}

/// Perform `navigator.credentials.get({ publicKey })` via the OS authenticator.
pub fn get_assertion(hwnd: isize, req: &GetAssertionRequest) -> Result<GetAssertionResponse, WebAuthnError> {
    get_assertion_cancellable(hwnd, req, None)
}

/// Perform `navigator.credentials.get({ publicKey })` with an optional cancellation handle.
pub fn get_assertion_cancellable(
    hwnd: isize,
    req: &GetAssertionRequest,
    cancel_id: Option<&CancellationId>,
) -> Result<GetAssertionResponse, WebAuthnError> {
    let (_canonical_origin, effective_rp_id, client_data_json) = prepare_get_assertion(req)?;
    #[cfg(windows)]
    {
        win::get_assertion(hwnd, &effective_rp_id, client_data_json, req, cancel_id)
    }
    #[cfg(not(windows))]
    {
        let _ = (hwnd, effective_rp_id, client_data_json, cancel_id);
        Err(WebAuthnError::not_supported("WebAuthn is not supported on this platform"))
    }
}
