//! Mixed Content (W3C Mixed Content Level 2).
//!
//! A subresource that an https page asks for over plain http is either
//! upgraded to https (images, audio and video: §4.1) or refused (everything
//! else: scripts, style sheets, fonts, frames, `fetch`: §4.4). Each hop of a
//! redirect chain is checked again.
//!
//! Which pages restrict mixed content: those whose URL is `https:` or
//! `wss:`. The specification says any page with a potentially trustworthy
//! origin (§4.3), which would include `http://localhost`; Chromium restricts
//! only secure schemes, and so does this (see `docs/identity.md`).

use crate::{Destination, RequestOptions};
use slop_url::Url;

/// What to do with one request.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    /// Fetch this URL instead (§4.1).
    Upgrade(Url),
    Block,
}

/// Whether `url` is a potentially trustworthy URL (Secure Contexts §3.2):
/// a secure scheme, a local scheme, or a loopback host.
pub fn potentially_trustworthy(url: &Url) -> bool {
    match url.scheme() {
        "https" | "wss" | "file" | "data" | "blob" | "about" => true,
        "http" | "ws" => {
            let host = url.host().unwrap_or("").trim_end_matches('.').to_ascii_lowercase();
            host == "localhost"
                || host.ends_with(".localhost")
                || host == "[::1]"
                || host.parse::<std::net::Ipv4Addr>().is_ok_and(|ip| ip.is_loopback())
        }
        _ => false,
    }
}

/// Whether the page at `page` restricts mixed content (see the module).
fn prohibits_mixed_content(page: &Url) -> bool {
    matches!(page.scheme(), "https" | "wss")
}

/// Check a request about to be made to `url` (§4.1, §4.4).
pub fn check(url: &Url, options: &RequestOptions) -> Verdict {
    // A top-level navigation is not mixed content (§4.4, step 1.3).
    if options.navigation || potentially_trustworthy(url) {
        return Verdict::Allow;
    }
    let Some(page) = options.initiator.as_ref() else { return Verdict::Allow };
    if !prohibits_mixed_content(page) {
        return Verdict::Allow;
    }
    let host_is_ip = url.host().is_some_and(|h| h.starts_with('[') || h.parse::<std::net::Ipv4Addr>().is_ok());
    if matches!(options.destination, Destination::Image | Destination::Media)
        && !host_is_ip
        && let Some(upgraded) = crate::hsts::upgrade(url)
    {
        return Verdict::Upgrade(upgraded);
    }
    Verdict::Block
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(page: &str, destination: Destination) -> RequestOptions {
        RequestOptions::default().with_referrer(&Url::parse(page).unwrap()).with_destination(destination)
    }

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn https_pages_upgrade_images_and_media_and_block_the_rest() {
        let up = |s: &str| Verdict::Upgrade(url(s));
        assert_eq!(check(&url("http://cdn.test/a.png"), &opts("https://site.test/", Destination::Image)), up("https://cdn.test/a.png"));
        assert_eq!(check(&url("http://cdn.test/v.mp4"), &opts("https://site.test/", Destination::Media)), up("https://cdn.test/v.mp4"));
        for d in [Destination::Script, Destination::Style, Destination::Font, Destination::Frame, Destination::Fetch, Destination::Unknown] {
            assert_eq!(check(&url("http://cdn.test/x"), &opts("https://site.test/", d)), Verdict::Block, "{d:?}");
        }
        // An image on an IP address is not upgraded, so it is blocked.
        assert_eq!(check(&url("http://192.0.2.1/a.png"), &opts("https://site.test/", Destination::Image)), Verdict::Block);
    }

    #[test]
    fn what_is_not_mixed_content() {
        // Secure or local URLs.
        for u in ["https://cdn.test/x.js", "http://127.0.0.1:8000/x.js", "http://localhost/x.js", "http://a.localhost/x.js", "http://[::1]/x.js", "data:text/javascript,1"] {
            assert_eq!(check(&url(u), &opts("https://site.test/", Destination::Script)), Verdict::Allow, "{u}");
        }
        // Pages that are not https.
        for page in ["http://site.test/", "http://localhost/", "file:///C:/a.html"] {
            assert_eq!(check(&url("http://cdn.test/x.js"), &opts(page, Destination::Script)), Verdict::Allow, "{page}");
        }
        // A top-level navigation from an https page to an http one.
        let nav = RequestOptions::default().navigation_from(Some(&url("https://site.test/")));
        assert_eq!(check(&url("http://other.test/"), &nav), Verdict::Allow);
    }
}
