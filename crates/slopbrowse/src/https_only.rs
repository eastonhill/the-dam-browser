//! HTTPS-Only mode: automatic HTTP→HTTPS upgrade with an interstitial warning
//! page and browser-authorized single-use proceed tokens.
//!
//! Policy summary:
//! - Non-`http:` schemes (`https:`, `about:`, `file:`, `data:`, `blob:`, …) and
//!   loopback hosts (`localhost`, `*.localhost`, `127.0.0.0/8`, `[::1]`) are
//!   always exempt (matching W3C Secure Contexts §3.2).
//! - Standard-port `GET` navigations to plain `http://` are first upgraded to
//!   `https://`. If the HTTPS load fails (connection refused, TLS/certificate
//!   error, timeout) or the server downgrades back to `http://`, the browser
//!   shows an `about:https-only` warning interstitial.
//! - Plain-HTTP `POST` requests and non-standard HTTP ports (e.g. `:8080`)
//!   trigger the interstitial immediately without transmitting plaintext data.
//! - Clicking "Continue to HTTP (once)" submits a 128-bit CSPRNG single-use
//!   token on `about:https-only?proceed=<token>` (unreachable from web pages
//!   due to `csp::may_request_url` + `from_itself` + unguessable nonce) which
//!   authorizes that single HTTP navigation (and same-host redirects within
//!   that load) without disabling HTTPS-Only mode globally.

use slop_url::Url;

/// Built-in interstitial page address.
pub const INTERSTITIAL_URL: &str = "about:https-only";

/// Normalized `(host, port)` key used to scope same-load HTTP redirects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostPort {
    pub host: String,
    pub port: u16,
}

impl HostPort {
    pub fn from_url(url: &Url) -> Option<Self> {
        let host = url.host()?.trim_end_matches('.').to_ascii_lowercase();
        if host.is_empty() {
            return None;
        }
        let default_port = match url.scheme() {
            "https" => 443,
            "http" => 80,
            _ => 0,
        };
        Some(HostPort { host, port: url.port().unwrap_or(default_port) })
    }
}

/// Why the HTTPS-Only interstitial is being shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WarnReason {
    /// Automatic upgrade to `https://` failed with the given network/TLS error.
    UpgradeFailed(String),
    /// The server redirected the upgraded `https://` request back to plain `http://`.
    DowngradedByServer,
    /// A form `POST` targeted an unencrypted `http://` URL.
    InsecurePost,
    /// Plain `http://` targeted a non-standard port that cannot be blindly upgraded.
    NonStandardPort(u16),
    /// Plain `http://` was requested directly.
    #[allow(dead_code)]
    PlainHttp,
}

impl WarnReason {
    /// Short Swedish explanation shown in the interstitial body.
    pub fn summary(&self) -> String {
        match self {
            WarnReason::UpgradeFailed(_) => {
                "Webbläsaren försökte uppgradera anslutningen till HTTPS automatiskt, men webbplatsen svarade inte med en giltig krypterad anslutning.".into()
            }
            WarnReason::DowngradedByServer => {
                "Webbläsaren försökte ansluta med HTTPS, men servern omdirigerade tillbaka till okrypterad HTTP.".into()
            }
            WarnReason::InsecurePost => {
                "Formuläret försöker skicka data över okrypterad HTTP. Ingenting har skickats ännu.".into()
            }
            WarnReason::NonStandardPort(port) => {
                format!("Adressen använder okrypterad HTTP på port {port}, som inte kan uppgraderas automatiskt till HTTPS.")
            }
            WarnReason::PlainHttp => {
                "Webbplatsen använder okrypterad HTTP, vilket innebär att andra på nätverket kan läsa eller ändra trafiken.".into()
            }
        }
    }

    /// Optional technical detail line shown in the monospace detail box.
    pub fn detail(&self) -> Option<&str> {
        match self {
            WarnReason::UpgradeFailed(err) if !err.trim().is_empty() => Some(err.as_str()),
            _ => None,
        }
    }
}

/// Active HTTP→HTTPS auto-upgrade attempt tracked until the navigation finishes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingUpgrade {
    pub navigation: u64,
    pub http_url: Url,
    pub https_url: Url,
}

/// Active interstitial warning shown in a tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingInterstitial {
    pub token: String,
    pub http_url: Url,
    pub reason: WarnReason,
    pub post: Option<(String, Vec<u8>)>,
    pub previous: Option<Url>,
}

/// Single-use HTTP navigation authorization minted when the user clicks Proceed.
#[derive(Clone, Debug, PartialEq, Eq)]
struct BypassGrant {
    url_without_fragment: Url,
    host_port: HostPort,
}

impl BypassGrant {
    fn for_url(url: &Url) -> Option<Self> {
        Some(Self {
            url_without_fragment: url.without_fragment(),
            host_port: HostPort::from_url(url)?,
        })
    }

    fn matches(&self, url: &Url) -> bool {
        url.scheme() == "http" && url.without_fragment() == self.url_without_fragment
    }
}

/// Policy decision for a top-level navigation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Proceed normally (mode disabled, already HTTPS/safe scheme, or loopback).
    Allow,
    /// Proceed over plain HTTP because the user just clicked one-time Proceed.
    AllowOnce(HostPort),
    /// Proceed over plain HTTP for a same-host redirect within an already-authorized load.
    AllowRedirect(HostPort),
    /// Automatically upgrade `http_url` to `https_url` first.
    Upgrade { http_url: Url, https_url: Url },
    /// Block plain HTTP and show the interstitial warning page.
    Warn { http_url: Url, reason: WarnReason },
}

/// Whether `url` is exempt from HTTPS-Only enforcement: any non-`http` scheme,
/// missing host, or loopback host (`localhost`, `*.localhost`, `127.0.0.0/8`, `[::1]`).
pub fn is_exempt(url: &Url) -> bool {
    if url.scheme() != "http" {
        return true;
    }
    if url.host().is_none() {
        return true;
    }
    slop_net::mixed::potentially_trustworthy(url)
}

/// Compute the auto-upgraded `https://` URL for a plain `http://` URL on the
/// standard HTTP port (implicit or `:80`), stripping deprecated `userinfo@`
/// credentials (RFC 9110 §4.2.4). Returns `None` for exempt URLs or
/// non-standard ports (e.g. `:8080`).
pub fn upgrade_url(url: &Url) -> Option<Url> {
    if is_exempt(url) {
        return None;
    }
    if !matches!(url.port(), None | Some(80)) {
        return None;
    }
    let mut upgraded = slop_net::hsts::upgrade(url)?;
    if !upgraded.username().is_empty() {
        upgraded.set_username("");
    }
    if !upgraded.password().is_empty() {
        upgraded.set_password("");
    }
    Some(upgraded)
}

/// Whether restoring `url` from BFCache must be skipped because HTTPS-Only mode
/// applies to it.
pub fn blocks_bfcache_restore(enabled: bool, url: &Url) -> bool {
    enabled && !is_exempt(url)
}

/// Only allow safe "Back to safety" targets (`https:` or non-interstitial `about:`).
pub fn safe_previous_url(previous: Option<&Url>) -> Option<Url> {
    let u = previous?;
    match u.scheme() {
        "https" => Some(u.clone()),
        "about" if u.without_fragment().to_string() != INTERSTITIAL_URL => Some(u.clone()),
        _ => None,
    }
}

/// Generate a 128-bit cryptographic random hex token for one-time proceed links.
fn mint_token() -> String {
    let mut bytes = [0u8; 16];
    if !slop_net::fill_secure_random(&mut bytes) {
        // Fallback entropy if OS CSPRNG ever failed: mix pointer, time, and counter.
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        let c = COUNTER.fetch_add(1, Ordering::Relaxed);
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let mix_a = c.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ t;
        let mix_b = t.rotate_left(27).wrapping_mul(0xBF58_476D_1CE4_E5B9) ^ (&bytes as *const _ as u64);
        bytes[..8].copy_from_slice(&mix_a.to_le_bytes());
        bytes[8..].copy_from_slice(&mix_b.to_le_bytes());
    }
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Constant-time equality for ASCII hex tokens.
fn ct_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() || a.is_empty() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.as_bytes().iter().zip(b.as_bytes().iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Per-tab HTTPS-Only state (swapped alongside `Tab` in `App::swap_tab`).
#[derive(Clone, Debug, Default)]
pub struct TabState {
    pending_upgrade: Option<PendingUpgrade>,
    interstitial: Option<PendingInterstitial>,
    next_bypass: Option<BypassGrant>,
    allowed_nav: Option<(u64, HostPort)>,
}

impl TabState {
    /// Decide how a top-level navigation to `url` should be handled.
    pub fn decide(
        &mut self,
        enabled: bool,
        url: &Url,
        has_post: bool,
        from_redirect: bool,
        current_navigation: u64,
    ) -> Decision {
        if !enabled || is_exempt(url) {
            return Decision::Allow;
        }
        // 1. Single-use proceed token just redeemed for this exact URL.
        if let Some(grant) = self.next_bypass.as_ref()
            && grant.matches(url)
        {
            let grant = self.next_bypass.take().unwrap();
            return Decision::AllowOnce(grant.host_port);
        }
        // 2. Same-host redirect during an already-authorized one-time HTTP load.
        if from_redirect
            && let Some((nav, allowed_hp)) = &self.allowed_nav
            && *nav == current_navigation
            && HostPort::from_url(url).as_ref() == Some(allowed_hp)
        {
            return Decision::AllowRedirect(allowed_hp.clone());
        }
        // 3. Server redirected our auto-upgraded HTTPS request right back to HTTP.
        if from_redirect
            && let Some(up) = &self.pending_upgrade
            && up.navigation == current_navigation
            && same_host(&up.http_url, url)
        {
            return Decision::Warn {
                http_url: url.clone(),
                reason: WarnReason::DowngradedByServer,
            };
        }
        // 4. Never silently submit or rewrite an unencrypted HTTP POST.
        if has_post {
            return Decision::Warn {
                http_url: url.clone(),
                reason: WarnReason::InsecurePost,
            };
        }
        // 5. Standard-port HTTP GET: attempt transparent HTTPS upgrade first.
        if let Some(https_url) = upgrade_url(url) {
            return Decision::Upgrade { http_url: url.clone(), https_url };
        }
        // 6. Non-standard HTTP port (e.g. :8080): warn immediately.
        let port = url.port().unwrap_or(80);
        Decision::Warn {
            http_url: url.clone(),
            reason: WarnReason::NonStandardPort(port),
        }
    }

    /// Record that `navigation` is attempting an automatic HTTP→HTTPS upgrade.
    pub fn arm_upgrade(&mut self, navigation: u64, http_url: Url, https_url: Url) {
        self.pending_upgrade = Some(PendingUpgrade { navigation, http_url, https_url });
        self.interstitial = None;
        self.allowed_nav = None;
    }

    /// Record that `navigation` was explicitly authorized for one-time HTTP on `hp`.
    pub fn arm_allowed_nav(&mut self, navigation: u64, hp: HostPort) {
        self.pending_upgrade = None;
        self.interstitial = None;
        self.allowed_nav = Some((navigation, hp));
    }

    /// Clear transient state when starting a normal (non-interstitial, non-upgrade) load.
    pub fn clear_for_navigation(&mut self) {
        self.pending_upgrade = None;
        self.interstitial = None;
        self.allowed_nav = None;
        self.next_bypass = None;
    }

    /// Clear all HTTPS-Only state (e.g. when the user disables HTTPS-Only mode).
    pub fn clear_all(&mut self) {
        self.clear_for_navigation();
    }

    /// Check whether a completed load on `navigation` downgraded to plain HTTP
    /// (e.g. in-process `slop_net` followed an `https://` → `http://` redirect).
    /// Returns `Some((http_url, reason))` if the page must be blocked with the interstitial.
    pub fn check_loaded_url(&mut self, enabled: bool, navigation: u64, loaded_url: &Url) -> Option<(Url, WarnReason)> {
        let was_upgrade = self
            .pending_upgrade
            .as_ref()
            .is_some_and(|u| u.navigation == navigation);
        if was_upgrade {
            self.pending_upgrade = None;
        }
        if !enabled || is_exempt(loaded_url) {
            return None;
        }
        if self.is_allowed_nav(navigation, loaded_url) {
            return None;
        }
        Some((loaded_url.clone(), WarnReason::DowngradedByServer))
    }

    /// If `navigation` was an auto-upgrade attempt that failed to load, consume
    /// the pending upgrade and return the original `http://` URL + reason so
    /// the browser can present the HTTPS-Only interstitial instead of a generic error.
    pub fn take_failed_upgrade(&mut self, navigation: u64, error: String) -> Option<(Url, WarnReason)> {
        if self.pending_upgrade.as_ref().is_some_and(|u| u.navigation == navigation) {
            let up = self.pending_upgrade.take()?;
            Some((up.http_url, WarnReason::UpgradeFailed(error)))
        } else {
            None
        }
    }

    /// Open a new interstitial in this tab, minting a fresh single-use proceed token.
    pub fn open_interstitial(
        &mut self,
        http_url: Url,
        reason: WarnReason,
        post: Option<(String, Vec<u8>)>,
        previous: Option<&Url>,
    ) -> &PendingInterstitial {
        self.pending_upgrade = None;
        self.next_bypass = None;
        self.allowed_nav = None;
        self.interstitial = Some(PendingInterstitial {
            token: mint_token(),
            http_url,
            reason,
            post,
            previous: safe_previous_url(previous),
        });
        self.interstitial.as_ref().unwrap()
    }

    /// Currently active interstitial in this tab, if any.
    pub fn active_interstitial(&self) -> Option<&PendingInterstitial> {
        self.interstitial.as_ref()
    }

    /// Validate and consume a one-time proceed token from `about:https-only?proceed=<token>`.
    /// On success, arms a single-use bypass for that exact HTTP URL and returns
    /// `(http_url, optional_post_payload)`.
    pub fn consume_proceed(&mut self, token: &str) -> Option<(Url, Option<(String, Vec<u8>)>)> {
        let pending = self.interstitial.as_ref()?;
        if !ct_eq(token, &pending.token) {
            return None;
        }
        let pending = self.interstitial.take()?;
        self.next_bypass = BypassGrant::for_url(&pending.http_url);
        Some((pending.http_url, pending.post))
    }

    /// Whether an in-process preview should be suppressed because it downgraded
    /// to an unauthorized plain `http://` URL under HTTPS-Only mode.
    pub fn should_suppress_preview(&self, enabled: bool, navigation: u64, url: &Url) -> bool {
        enabled && !is_exempt(url) && !self.is_allowed_nav(navigation, url)
    }

    fn is_allowed_nav(&self, navigation: u64, url: &Url) -> bool {
        self.allowed_nav
            .as_ref()
            .is_some_and(|(nav, hp)| *nav == navigation && HostPort::from_url(url).as_ref() == Some(hp))
    }
}

fn same_host(a: &Url, b: &Url) -> bool {
    let ha = a.host().unwrap_or("").trim_end_matches('.').to_ascii_lowercase();
    let hb = b.host().unwrap_or("").trim_end_matches('.').to_ascii_lowercase();
    !ha.is_empty() && ha == hb
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn exemptions_cover_non_http_and_loopback() {
        for safe in [
            "https://example.com/",
            "about:settings",
            "file:///tmp/test.html",
            "data:text/html,hi",
            "http://localhost/",
            "http://localhost:8080/api",
            "http://app.localhost:3000/",
            "http://127.0.0.1:9333/state",
            "http://127.0.0.2/",
            "http://[::1]:8000/",
        ] {
            assert!(is_exempt(&u(safe)), "{safe} must be exempt");
            assert_eq!(upgrade_url(&u(safe)), None, "{safe} must not upgrade");
        }
        for plain in [
            "http://example.com/",
            "http://example.com:80/path?q=1#frag",
            "http://example.com:8080/admin",
            "http://192.168.0.1/",
            "http://neverssl.com/",
        ] {
            assert!(!is_exempt(&u(plain)), "{plain} must not be exempt");
        }
    }

    #[test]
    fn upgrade_url_rewrites_default_port_and_skips_custom_ports() {
        assert_eq!(
            upgrade_url(&u("http://example.com/a?b=1#c")),
            Some(u("https://example.com/a?b=1#c"))
        );
        assert_eq!(
            upgrade_url(&u("http://example.com:80/a")),
            Some(u("https://example.com/a"))
        );
        assert_eq!(upgrade_url(&u("http://example.com:8080/a")), None);
    }

    #[test]
    fn decide_upgrades_standard_http_and_warns_on_post_or_custom_port() {
        let mut st = TabState::default();
        assert_eq!(st.decide(false, &u("http://example.com/"), false, false, 1), Decision::Allow);
        assert_eq!(
            st.decide(true, &u("http://example.com/foo"), false, false, 1),
            Decision::Upgrade {
                http_url: u("http://example.com/foo"),
                https_url: u("https://example.com/foo"),
            }
        );
        assert_eq!(
            st.decide(true, &u("http://example.com/login"), true, false, 1),
            Decision::Warn {
                http_url: u("http://example.com/login"),
                reason: WarnReason::InsecurePost,
            }
        );
        assert_eq!(
            st.decide(true, &u("http://192.168.0.1:8080/"), false, false, 1),
            Decision::Warn {
                http_url: u("http://192.168.0.1:8080/"),
                reason: WarnReason::NonStandardPort(8080),
            }
        );
    }

    #[test]
    fn upgrade_failure_and_server_downgrade_trigger_interstitial() {
        let mut st = TabState::default();
        let http = u("http://legacy.example/page");
        let https = u("https://legacy.example/page");
        st.arm_upgrade(42, http.clone(), https.clone());

        // Mismatched navigation ID is ignored.
        assert_eq!(st.take_failed_upgrade(41, "connection refused".into()), None);
        // Matching navigation ID consumes the pending upgrade and returns original HTTP URL.
        assert_eq!(
            st.take_failed_upgrade(42, "connection refused".into()),
            Some((http.clone(), WarnReason::UpgradeFailed("connection refused".into())))
        );
        // Second call returns None (consumed).
        assert_eq!(st.take_failed_upgrade(42, "again".into()), None);

        // Downgrade redirect back to http:// on same host triggers Warn instead of looping.
        st.arm_upgrade(43, http.clone(), https);
        assert_eq!(
            st.decide(true, &u("http://legacy.example/other"), false, true, 43),
            Decision::Warn {
                http_url: u("http://legacy.example/other"),
                reason: WarnReason::DowngradedByServer,
            }
        );

        // In-process loaded URL downgrade check catches transparent HTTP redirect.
        assert_eq!(
            st.check_loaded_url(true, 43, &u("http://legacy.example/downgraded")),
            Some((u("http://legacy.example/downgraded"), WarnReason::DowngradedByServer))
        );
    }

    #[test]
    fn proceed_token_is_single_use_and_rejects_wrong_tokens() {
        let mut st = TabState::default();
        let http = u("http://neverssl.com/online");
        let prev = u("https://safe.example/");
        let token = st
            .open_interstitial(http.clone(), WarnReason::DowngradedByServer, None, Some(&prev))
            .token
            .clone();
        assert_eq!(token.len(), 32);
        assert_eq!(st.active_interstitial().unwrap().previous, Some(prev));

        // Wrong or empty tokens must be rejected without consuming the interstitial.
        assert_eq!(st.consume_proceed(""), None);
        assert_eq!(st.consume_proceed("00000000000000000000000000000000"), None);
        assert!(st.active_interstitial().is_some());

        // Correct token is accepted once and arms a single-use bypass.
        let (target, post) = st.consume_proceed(&token).expect("valid token must succeed");
        assert_eq!(target, http);
        assert!(post.is_none());
        assert!(st.active_interstitial().is_none());
        // Replay of the same token fails.
        assert_eq!(st.consume_proceed(&token), None);

        // Other HTTP URLs are NOT bypassed by the grant.
        assert!(matches!(
            st.decide(true, &u("http://other.example/"), false, false, 10),
            Decision::Upgrade { .. }
        ));

        // The authorized URL gets AllowOnce, then subsequent navigations upgrade again.
        let hp = match st.decide(true, &http, false, false, 10) {
            Decision::AllowOnce(hp) => hp,
            other => panic!("expected AllowOnce, got {other:?}"),
        };
        st.arm_allowed_nav(11, hp.clone());
        // Same-host redirect within nav 11 is allowed.
        assert_eq!(
            st.decide(true, &u("http://neverssl.com/index.html"), false, true, 11),
            Decision::AllowRedirect(hp)
        );
        // Cross-host HTTP redirect within nav 11 is NOT bypassed — upgraded instead.
        assert!(matches!(
            st.decide(true, &u("http://tracker.example/"), false, true, 11),
            Decision::Upgrade { .. }
        ));
        // Next fresh navigation (not a redirect) to neverssl.com upgrades again (true one-time proceed).
        assert!(matches!(
            st.decide(true, &http, false, false, 12),
            Decision::Upgrade { .. }
        ));
    }

    #[test]
    fn safe_previous_url_filters_insecure_targets() {
        assert_eq!(safe_previous_url(Some(&u("https://a.se/"))), Some(u("https://a.se/")));
        assert_eq!(safe_previous_url(Some(&u("about:newtab"))), Some(u("about:newtab")));
        assert_eq!(safe_previous_url(Some(&u("about:https-only"))), None);
        assert_eq!(safe_previous_url(Some(&u("http://plain.example/"))), None);
        assert_eq!(safe_previous_url(Some(&u("javascript:alert(1)"))), None);
    }

    #[test]
    fn upgrade_url_strips_userinfo_and_bfcache_blocks_plain_http() {
        assert_eq!(
            upgrade_url(&u("http://bank.se:secret@evil.example/login?a=1")).map(|x| x.to_string()),
            Some("https://evil.example/login?a=1".to_string())
        );
        assert!(!blocks_bfcache_restore(false, &u("http://example.com/")));
        assert!(blocks_bfcache_restore(true, &u("http://example.com/")));
        assert!(!blocks_bfcache_restore(true, &u("https://example.com/")));
        assert!(!blocks_bfcache_restore(true, &u("http://127.0.0.1:8080/")));
        assert!(!blocks_bfcache_restore(true, &u("http://localhost/")));
    }
}
