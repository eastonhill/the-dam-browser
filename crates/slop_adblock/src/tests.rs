use super::*;

fn engine(rules: &str) -> Engine {
    let mut e = Engine::new();
    e.add_list(rules);
    e
}

fn req<'a>(url: &'a str, page_host: &'a str, third_party: bool) -> Request<'a> {
    Request { url, page_host, third_party, kind: None }
}

fn blocks(e: &Engine, url: &str) -> bool {
    e.should_block(&req(url, "news.example", true))
}

#[test]
fn host_anchored_rules() {
    let e = engine("||ads.example.com^\n||tracker.net^$third-party\n");
    assert!(blocks(&e, "https://ads.example.com/banner.js"));
    assert!(blocks(&e, "https://sub.ads.example.com/x"));
    assert!(blocks(&e, "http://ads.example.com"));
    assert!(blocks(&e, "https://ads.example.com:8443/x"));
    assert!(!blocks(&e, "https://bads.example.com/x"), "a label is matched whole");
    assert!(!blocks(&e, "https://ads.example.com.evil.org/x"), "^ does not fit a dot");
    assert!(!blocks(&e, "https://other.org/?u=https://ads.example.com/"), "|| is for the host name only");
    assert!(blocks(&e, "https://cdn.tracker.net/t.gif"));
    assert!(!e.should_block(&req("https://cdn.tracker.net/t.gif", "tracker.net", false)));
}

#[test]
fn plain_wildcard_and_anchored_patterns() {
    let e = engine("/adserver/*\n-banner-ad.\n|https://start.example/\nswf|\n/pixel^*^uid=\n");
    assert!(blocks(&e, "https://x.org/adserver/a.js"));
    assert!(!blocks(&e, "https://x.org/adservers/a.js"));
    assert!(blocks(&e, "https://x.org/img/top-banner-ad.png"));
    assert!(blocks(&e, "https://start.example/a"));
    assert!(!blocks(&e, "https://x.org/?https://start.example/"));
    assert!(blocks(&e, "https://x.org/movie.swf"));
    assert!(!blocks(&e, "https://x.org/movie.swf?x"));
    assert!(blocks(&e, "https://x.org/pixel?a=1&uid=2"));
    assert!(!blocks(&e, "https://x.org/pixel?a=1&guid=2"));
    assert!(blocks(&e, "HTTPS://X.ORG/AdServer/a.js"), "case does not matter");
}

#[test]
fn separator_fits_the_end() {
    let e = engine("||example.org/ads^\n");
    assert!(blocks(&e, "https://example.org/ads"));
    assert!(blocks(&e, "https://example.org/ads?x"));
    assert!(!blocks(&e, "https://example.org/adsense"));
}

#[test]
fn exceptions_and_important() {
    let e = engine("||ads.example^\n@@||ads.example/allowed.js\n||hard.example^$important\n@@||hard.example^\n");
    assert!(blocks(&e, "https://ads.example/a.js"));
    assert!(!blocks(&e, "https://ads.example/allowed.js"));
    assert!(blocks(&e, "https://hard.example/a.js"));
}

#[test]
fn kinds_of_request() {
    let e = engine("||media.example^$script,image\n||notimg.example^$~image\n||frames.example^$subdocument\n");
    let kind = |url, kind| e.should_block(&Request { url, page_host: "p.example", third_party: true, kind });
    assert!(kind("https://media.example/a", Some(Kind::Script)));
    assert!(kind("https://media.example/a", Some(Kind::Image)));
    assert!(!kind("https://media.example/a", Some(Kind::Xhr)));
    assert!(kind("https://media.example/a.js?x=1", None), "guessed from the name");
    assert!(!kind("https://media.example/a.css", None));
    assert!(!kind("https://notimg.example/a.png", None));
    assert!(kind("https://notimg.example/a.js", None));
    assert!(kind("https://frames.example/a", Some(Kind::Subdocument)));
    assert!(!kind("https://frames.example/a", Some(Kind::Script)));
}

#[test]
fn rules_for_some_pages() {
    let e = engine("/promo.$domain=shop.example|~blog.shop.example\n||cdn.example^$domain=~own.example\n");
    let on = |url, host| e.should_block(&req(url, host, true));
    assert!(on("https://x.org/promo.js", "shop.example"));
    assert!(on("https://x.org/promo.js", "www.shop.example"));
    assert!(!on("https://x.org/promo.js", "blog.shop.example"));
    assert!(!on("https://x.org/promo.js", "other.example"));
    assert!(on("https://cdn.example/a", "any.example"));
    assert!(!on("https://cdn.example/a", "own.example"));
}

#[test]
fn rules_that_are_not_understood_are_skipped() {
    let e = engine(
        "! a comment\n[Adblock Plus 2.0]\n/banner\\d+/\n||a.example^$redirect=noop.js\n||b.example^$popup\n*$script\nexample.com#?#div:has-text(Ad)\nexample.com##+js(nowebrtc)\n||c.example^$nosuchoption\n||ok.example^\n",
    );
    assert_eq!(e.counts(), Counts { block: 1, allow: 0, hide: 0, skipped: 7 });
    assert!(!blocks(&e, "https://a.example/x"));
    assert!(!blocks(&e, "https://anything.example/x.js"));
    assert!(blocks(&e, "https://ok.example/x"));
}

#[test]
fn a_dollar_in_the_address_is_not_options() {
    let e = engine("/ads/$/track\n");
    assert!(blocks(&e, "https://x.org/ads/$/track"));
}

#[test]
fn whole_pages_can_be_allowed() {
    let e = engine("||ads.example^\n@@||friendly.example^$document\n");
    assert!(e.page_allowed("https://www.friendly.example/page"));
    assert!(!e.page_allowed("https://news.example/"));
}

#[test]
fn hiding_rules() {
    let e = engine(
        ".ad-slot\n##.never-on-page\n###sponsor\n##a[href^=\"http://ads.\"]\nnews.example##.promo\nnews.example,~sport.news.example##.box > .teaser\n~news.example##.elsewhere\nnews.example#@#.ad-slot\n##div.ad-slot:not(.keep)\n",
    );
    // `.ad-slot` on a line of its own is a network rule, not a hiding rule.
    assert_eq!(e.counts().hide, 7);
    let has = |name: &str| [".ad-slot", "#sponsor", ".teaser"].contains(&name);
    let on = |url| e.hidden_selectors(url, &has).selectors;
    assert_eq!(on("https://other.example/"), ["#sponsor", ".elsewhere", "a[href^=\"http://ads.\"]", "div.ad-slot:not(.keep)"]);
    assert_eq!(on("https://www.news.example/a"), ["#sponsor", ".box > .teaser", ".promo", "a[href^=\"http://ads.\"]", "div.ad-slot:not(.keep)"]);
    assert_eq!(on("https://sport.news.example/"), ["#sponsor", ".promo", "a[href^=\"http://ads.\"]", "div.ad-slot:not(.keep)"]);
    let css = e.hidden_selectors("https://other.example/", &|_| false).to_css();
    assert_eq!(css, ".elsewhere{display:none!important}\na[href^=\"http://ads.\"]{display:none!important}\n");
}

#[test]
fn hiding_can_be_turned_off_for_a_page() {
    let e = engine("##.ad\nnews.example##.promo\n@@||news.example^$generichide\n@@||quiet.example^$elemhide\n");
    let on = |url| e.hidden_selectors(url, &|_| true).selectors;
    assert_eq!(on("https://news.example/"), [".promo"]);
    assert!(on("https://quiet.example/").is_empty());
    assert_eq!(on("https://x.example/"), [".ad"]);
}

#[test]
fn the_name_a_selector_is_filed_under() {
    assert_eq!(selector_name(".ad"), Some(".ad"));
    assert_eq!(selector_name("div#top_ad.wide"), Some("#top_ad"));
    assert_eq!(selector_name(".wrap > div.ad-box[data-x=\"a b\"]"), Some(".ad-box"));
    assert_eq!(selector_name("a[href*=\".ads.\"]"), None);
    assert_eq!(selector_name(".a, .b"), None);
    assert_eq!(selector_name("div:not(.ad)"), None);
    assert_eq!(selector_name(".ad:not(.keep)"), Some(".ad"));
}

#[test]
fn rules_are_found_through_their_words() {
    // Many rules, so that a miss in the index would show.
    let mut list = String::new();
    for i in 0..5000 {
        list.push_str(&format!("||host{i}.example^\n/path{i}/banner.\n"));
    }
    let e = engine(&list);
    assert_eq!(e.counts().block, 10000);
    assert!(e.block.rest.is_empty(), "every rule has a word");
    assert!(blocks(&e, "https://host4321.example/x"));
    assert!(blocks(&e, "https://x.org/path77/banner.png"));
    assert!(!blocks(&e, "https://host5000.example/x"));
    // A word at an open end may be longer in the address: not a word to file under.
    let e = engine("/adframe\n||doubleclick.net\n");
    assert!(blocks(&e, "https://x.org/adframes/1"));
    assert!(blocks(&e, "https://doubleclick.network/x"));
    assert!(blocks(&e, "https://stats.g.doubleclick.net/x"));
}
