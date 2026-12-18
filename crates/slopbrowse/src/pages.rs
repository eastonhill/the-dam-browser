//! Built-in `about:` pages and error pages, styled with the active [`Theme`]
//! and showcased through SlopBrowse's own CSS Grid/Flexbox engine.

use crate::theme::Theme;
use crate::{adblock, downloads, escape, https_only, page_index, passwords, profile, security_ui, settings, Page};
use slop_url::Url;

pub const NEW_TAB: &str = "about:newtab";
pub const BOOKMARKS: &str = "about:bookmarks";
pub const HISTORY: &str = "about:history";
pub const SEARCH: &str = "about:search";
pub const DOWNLOADS: &str = "about:downloads";
pub const PASSWORDS: &str = "about:passwords";
pub const SETTINGS: &str = "about:settings";
pub const HTTPS_ONLY: &str = https_only::INTERSTITIAL_URL;

fn attr(v: &str) -> String {
    escape(v).replace('"', "&quot;")
}

/// Deterministic pleasant monogram badge colour from a host string.
fn monogram_colors(host: &str, dark: bool) -> (&'static str, &'static str) {
    const LIGHT: [(&str, &str); 8] = [
        ("#dbeafe", "#1d4ed8"),
        ("#dcfce7", "#15803d"),
        ("#fef3c7", "#b45309"),
        ("#fce7f3", "#be185d"),
        ("#ede9fe", "#6d28d9"),
        ("#cffafe", "#0e7490"),
        ("#ffedd5", "#c2410c"),
        ("#e0e7ff", "#4338ca"),
    ];
    const DARK: [(&str, &str); 8] = [
        ("#1e3a5f", "#93c5fd"),
        ("#14532d", "#86efac"),
        ("#5c3a0a", "#fcd34d"),
        ("#5b1d3d", "#f9a8d4"),
        ("#3b2369", "#c4b5fd"),
        ("#134e5e", "#67e8f9"),
        ("#63260c", "#fdba74"),
        ("#272b69", "#a5b4fc"),
    ];
    let hash = host.bytes().fold(0usize, |h, b| h.wrapping_mul(31).wrapping_add(b as usize));
    if dark { DARK[hash % DARK.len()] } else { LIGHT[hash % LIGHT.len()] }
}

fn host_of(url: &str) -> &str {
    let typed = profile::typed_form(url);
    &typed[..typed.find(['/', '?', '#']).unwrap_or(typed.len())]
}

fn initial_of(host: &str, title: &str) -> String {
    host.chars()
        .find(|c| c.is_alphanumeric())
        .or_else(|| title.chars().find(|c| c.is_alphanumeric()))
        .unwrap_or('·')
        .to_uppercase()
        .collect()
}

fn tile_card(url: &str, title: &str, dark: bool) -> String {
    let host = host_of(url);
    let shown_title = if title.trim().is_empty() { host } else { title.trim() };
    let (bg, fg) = monogram_colors(host, dark);
    let letter = escape(&initial_of(host, shown_title));
    format!(
        "<a class=tile href=\"{href}\">\
         <div class=badge style=\"background:{bg};color:{fg}\">{letter}</div>\
         <div class=meta><div class=title>{t}</div><div class=host>{h}</div></div>\
         </a>",
        href = attr(url),
        t = escape(shown_title),
        h = escape(host),
    )
}

/// The new tab page (`about:newtab`): calm, zero-bloat speed-dial grid.
pub fn new_tab_page(visits: &profile::History, bookmarks: &profile::Bookmarks, theme: &Theme, build: &str, update: Option<&crate::update::ReleaseInfo>) -> Page {
    let css = theme.page_css();
    let extra = "<style>\
        .hero{display:flex;align-items:baseline;justify-content:space-between;flex-wrap:wrap;gap:12px;margin-bottom:24px;padding-bottom:16px;border-bottom:1px solid var(--border)}\
        .brand{display:flex;align-items:center;gap:10px}\
        .logo{width:30px;height:30px;flex-shrink:0}\
        .logo svg{width:30px;height:30px;display:block}\
        .hint{font-size:13px;color:var(--muted)}\
        kbd{background:var(--card);border:1px solid var(--border);border-radius:5px;padding:1px 6px;font-size:12px;font-family:monospace;color:var(--text)}\
        .grid{display:grid;grid-template-columns:repeat(auto-fill,minmax(240px,1fr));gap:10px}\
        .tile{display:flex;align-items:center;gap:12px;background:var(--card);border:1px solid var(--border);border-radius:12px;padding:12px 14px;color:var(--text);box-shadow:var(--shadow);overflow:hidden;min-width:0}\
        .badge{width:34px;height:34px;border-radius:9px;display:flex;align-items:center;justify-content:center;font-weight:700;font-size:15px;flex-shrink:0}\
        .meta{min-width:0;flex:1;overflow:hidden}\
        .title{font-size:13.5px;font-weight:600;color:var(--text);white-space:nowrap;overflow:hidden;text-overflow:ellipsis}\
        .host{font-size:12px;color:var(--muted);white-space:nowrap;overflow:hidden;text-overflow:ellipsis;margin-top:1px}\
        .empty{text-align:center;padding:48px 24px}\
        .footer{position:fixed;left:0;right:0;bottom:0;background:var(--bg);border-top:1px solid var(--border);padding:10px 24px;display:flex;justify-content:space-between;align-items:center;font-size:12.5px;color:var(--muted)}\
        .navlinks{display:flex;gap:14px}\
        .navlinks a{color:var(--accent-text);font-weight:500}\
        </style>";
    let mut html = format!(
        "<!doctype html><title>Ny flik</title>{css}{extra}<div class=wrap>\
         <div class=hero>\
           <div class=brand><div class=logo>{logo}</div><div><h1>SlopBrowse</h1></div></div>\
           <div class=hint>Tryck <kbd>Ctrl+L</kbd> för att skriva en adress eller söka</div>\
         </div>",
        logo = crate::icons::APP_ICON_SVG,
    );
    let top = visits.top(12);
    if !top.is_empty() {
        html.push_str("<h2>Mest besökta</h2><div class=grid>");
        for v in &top {
            html.push_str(&tile_card(&v.url, &v.title, theme.is_dark));
        }
        html.push_str("</div>");
    }
    if !bookmarks.all().is_empty() {
        html.push_str("<h2>Bokmärken</h2><div class=grid>");
        let mut seen = std::collections::HashSet::new();
        for b in bookmarks.all() {
            if seen.insert(b.url.as_str()) {
                html.push_str(&tile_card(&b.url, &b.title, theme.is_dark));
            }
        }
        html.push_str("</div>");
    }
    if top.is_empty() && bookmarks.all().is_empty() {
        html.push_str("<div class='card empty'><p>Inga sparade sidor än. Skriv en webbadress eller ett sökord i adressfältet ovan.</p></div>");
    }
    html.push_str("</div>");
    let update_html = match update {
        Some(rel) => format!(
            " · <a href=\"{}\" style=\"color:var(--accent-text);font-weight:600\">Ny version finns: {} →</a>",
            attr(&rel.url),
            escape(&rel.tag)
        ),
        None => String::new(),
    };
    html.push_str(&format!(
        "<div class=footer><span>{}{update_html}</span><div class=navlinks>\
         <a href=\"{SEARCH}\">Fulltextsök</a>\
         <a href=\"{BOOKMARKS}\">Bokmärken</a>\
         <a href=\"{HISTORY}\">Historik</a>\
         <a href=\"{DOWNLOADS}\">Hämtningar</a>\
         <a href=\"{PASSWORDS}\">Lösenord</a>\
         <a href=\"{SETTINGS}\">Inställningar</a>\
         </div></div>",
        escape(build)
    ));
    Page::from_html(Url::parse(NEW_TAB).unwrap(), &html)
}

/// The bookmarks manager (`about:bookmarks`, Ctrl+Shift+O): search (including
/// `#tags` and indexed page body text), tag management, add/remove, and
/// one-click Netscape HTML (`bookmarks.html`) import & export compatible with
/// Chrome, Firefox, and Brave.
pub fn bookmarks_page(
    bookmarks: &profile::Bookmarks,
    index: &page_index::PageIndex,
    query: &str,
    notice: Option<&str>,
    theme: &Theme,
) -> Page {
    let css = theme.page_css();
    let extra = "<style>\
        .top{display:flex;align-items:center;justify-content:space-between;gap:12px;flex-wrap:wrap;margin-bottom:14px}\
        .top>div{flex:1 1 360px;min-width:260px}\
        .searchform{display:flex;gap:8px;flex:1 1 300px;min-width:280px;max-width:440px}\
        .io-acts{display:flex;gap:10px;flex-wrap:wrap;align-items:center;margin-bottom:8px}\
        .tagbar{display:flex;flex-wrap:wrap;gap:6px;margin:10px 0 16px}\
        .tagpill{display:inline-block;padding:4px 10px;border-radius:999px;background:var(--accent-soft);color:var(--accent-text);font-size:12px;font-weight:600}\
        .tagpill.active{background:var(--accent);color:#fff}\
        .brow{display:flex;align-items:flex-start;gap:12px;background:var(--card);border:1px solid var(--border);border-radius:10px;padding:10px 14px;margin-bottom:6px;box-shadow:var(--shadow)}\
        .brow .badge{width:30px;height:30px;border-radius:8px;display:flex;align-items:center;justify-content:center;font-weight:700;font-size:13px;flex-shrink:0;margin-top:2px}\
        .brow .info{min-width:0;flex:1}\
        .brow .title{display:block;font-size:14px;font-weight:500;color:var(--text);white-space:nowrap;overflow:hidden;text-overflow:ellipsis}\
        .brow .url{font-size:12px;color:var(--muted);white-space:nowrap;overflow:hidden;text-overflow:ellipsis}\
        .brow .snippet{margin-top:4px;font-size:12.5px;color:var(--muted);line-height:1.45}\
        .brow .snippet mark{background:var(--accent-soft);color:var(--accent-text);padding:0 3px;border-radius:3px}\
        .brow .btags{display:flex;flex-wrap:wrap;gap:5px;align-items:center;margin-top:6px}\
        .brow .btag{display:inline-block;padding:2px 8px;border-radius:999px;background:var(--accent-soft);color:var(--accent-text);font-size:11.5px;font-weight:600}\
        .brow .tagform{display:flex;gap:6px;align-items:center;margin-top:6px;max-width:380px}\
        .brow .tagform input{font-size:12px;padding:4px 8px}\
        .brow .tagform button{font-size:12px;padding:4px 10px}\
        .brow .del{color:var(--muted);font-size:13px;padding:4px 8px;border-radius:6px}\
        .addgrid{display:grid;grid-template-columns:1.3fr 1fr 1fr auto;gap:8px;align-items:end}\
        .fhead{display:flex;align-items:center;justify-content:space-between;gap:10px;flex-wrap:wrap;margin:20px 0 10px}\
        .fhead h2{margin:0}\
        .facts{display:flex;gap:8px;flex-wrap:wrap}\
        .facts a{font-size:12px;padding:5px 10px}\
        kbd{background:var(--card);border:1px solid var(--border);border-radius:5px;padding:1px 6px;font-size:12px;font-family:monospace;color:var(--text)}\
        </style>";
    let q_trimmed = query.trim();
    let q_lower = q_trimmed.to_lowercase();
    let total = bookmarks.all().len();
    let mut html = format!(
        "<!doctype html><title>Bokmärken</title>{css}{extra}<div class=wrap>\
         <div class=top>\
           <div><h1>Bokmärken</h1><p>{total} sparade sidor. Tryck <kbd>Ctrl+D</kbd> för aktuell sida, <kbd>Ctrl+Skift+D</kbd> för alla öppna flikar, eller <a href=\"{SEARCH}\">fulltextsök i alla besökta sidor →</a></p></div>\
           <form class=searchform action=\"{BOOKMARKS}\">\
             <input type=text name=q value=\"{qv}\" placeholder=\"Sök bokmärken, #taggar eller sidtext …\">\
             <button>Sök</button>\
           </form>\
         </div>",
        qv = attr(q_trimmed),
    );
    if let Some(msg) = notice {
        html.push_str(&format!("<div class=banner>✓ {}</div>", escape(msg)));
    }

    // Tag filter bar when any bookmark has tags.
    let all_tags = bookmarks.all_tags();
    if !all_tags.is_empty() {
        let all_cls = if q_trimmed.is_empty() { "tagpill active" } else { "tagpill" };
        html.push_str(&format!("<div class=tagbar><a class=\"{all_cls}\" href=\"{BOOKMARKS}?q=\">Alla ({total})</a>"));
        for (tag, count) in &all_tags {
            let expected = format!("#{tag}");
            let cls = if q_lower == expected { "tagpill active" } else { "tagpill" };
            html.push_str(&format!(
                "<a class=\"{cls}\" href=\"{BOOKMARKS}?tag={}\">#{} ({count})</a>",
                percent_encode_param(tag),
                escape(tag),
            ));
        }
        html.push_str("</div>");
    }

    // One-click Netscape HTML import & export card
    html.push_str(&format!(
        "<h2>Importera &amp; exportera (Chrome / Firefox / Brave)</h2>\
         <div class=card>\
           <div class=io-acts>\
             <a class=btn href=\"{BOOKMARKS}?import=1\">Importera bookmarks.html</a>\
             <a class=btn-sec href=\"{BOOKMARKS}?export=1\">Exportera bookmarks.html</a>\
           </div>\
           <p>Standardformatet Netscape HTML (<code>bookmarks.html</code>) bevarar både mappar och taggar (<code>TAGS</code>) och fungerar direkt med Chrome, Firefox, Brave, Edge och Safari.</p>\
         </div>"
    ));

    // Filtered bookmark list (supports #tag tokens, title/URL/folder/tags, and indexed page text).
    let parsed_q = page_index::parse_query(q_trimmed);
    let filtered: Vec<(&profile::Bookmark, Option<String>)> = bookmarks
        .all()
        .iter()
        .filter_map(|b| {
            if parsed_q.is_empty() {
                return Some((b, None));
            }
            for req_tag in &parsed_q.tags {
                if !b.tags.iter().any(|t| t == req_tag || t.starts_with(req_tag.as_str())) {
                    return None;
                }
            }
            let url_l = b.url.to_lowercase();
            let title_l = b.title.to_lowercase();
            let folder_l = b.folder.to_lowercase();
            let body_snippet = index.matching_body_snippet(&b.url, q_trimmed);
            let terms_match_meta = parsed_q.phrases.iter().all(|p| {
                title_l.contains(p.as_str()) || url_l.contains(p.as_str()) || folder_l.contains(p.as_str())
            }) && parsed_q.words.iter().all(|w| {
                title_l.contains(w.as_str())
                    || url_l.contains(w.as_str())
                    || folder_l.contains(w.as_str())
                    || b.tags.iter().any(|t| t.contains(w.as_str()))
            });
            if terms_match_meta || body_snippet.is_some() {
                Some((b, body_snippet))
            } else {
                None
            }
        })
        .collect();
    let push_row = |html: &mut String, b: &profile::Bookmark, body_snippet: Option<&str>| {
        let host = host_of(&b.url);
        let shown_title = if b.title.trim().is_empty() { profile::typed_form(&b.url) } else { b.title.trim() };
        let (bg, fg) = monogram_colors(host, theme.is_dark);
        let letter = escape(&initial_of(host, shown_title));
        let encoded_url = percent_encode_param(&b.url);
        let remove_href = if b.folder.is_empty() {
            format!("{BOOKMARKS}?remove={encoded_url}")
        } else {
            format!("{BOOKMARKS}?remove={encoded_url}&folder={}", percent_encode_param(&b.folder))
        };
        let mut tags_html = String::new();
        if !b.tags.is_empty() {
            tags_html.push_str("<div class=btags>");
            for t in &b.tags {
                tags_html.push_str(&format!(
                    "<a class=btag href=\"{BOOKMARKS}?tag={}\">#{}</a>",
                    percent_encode_param(t),
                    escape(t)
                ));
            }
            tags_html.push_str("</div>");
        }
        let snippet_html = match body_snippet {
            Some(sn) if !sn.is_empty() => format!("<div class=snippet>{}</div>", page_index::highlight_html(sn, q_trimmed)),
            _ => String::new(),
        };
        let tags_val = attr(&profile::format_tags(&b.tags));
        html.push_str(&format!(
            "<div class=brow>\
               <div class=badge style=\"background:{bg};color:{fg}\">{letter}</div>\
               <div class=info>\
                 <a class=title href=\"{href}\">{title}</a>\
                 <div class=url>{shown}</div>\
                 {snippet_html}\
                 {tags_html}\
                 <form class=tagform method=post action=\"{BOOKMARKS}\">\
                   <input type=hidden name=edit_tags_url value=\"{href}\">\
                   <input type=hidden name=edit_tags_folder value=\"{folder_attr}\">\
                   <input type=text name=edit_tags value=\"{tags_val}\" placeholder=\"+ taggar (t.ex. rust, läslista)\">\
                   <button>Taggar</button>\
                 </form>\
               </div>\
               <a class=del href=\"{remove_href}\" title=\"Ta bort\">✕</a>\
             </div>",
            href = attr(&b.url),
            folder_attr = attr(&b.folder),
            title = escape(shown_title),
            shown = escape(profile::typed_form(&b.url)),
        ));
    };

    if filtered.is_empty() {
        html.push_str("<h2>Sparade bokmärken (0)</h2>");
        let msg = if bookmarks.all().is_empty() {
            "Inga bokmärken ännu. Tryck Ctrl+D på en webbsida, Ctrl+Skift+D för alla flikar, eller importera en bookmarks.html-fil ovan."
        } else {
            "Inga bokmärken matchade sökningen."
        };
        html.push_str(&format!("<div class=card><p>{msg}</p></div>"));
    } else {
        let root_items: Vec<(&profile::Bookmark, Option<&str>)> = filtered
            .iter()
            .filter(|(b, _)| b.folder.is_empty())
            .map(|(b, sn)| (*b, sn.as_deref()))
            .collect();
        let mut folder_names: Vec<&str> = Vec::new();
        for (b, _) in &filtered {
            if !b.folder.is_empty() && !folder_names.contains(&b.folder.as_str()) {
                folder_names.push(b.folder.as_str());
            }
        }
        if !root_items.is_empty() || folder_names.is_empty() {
            html.push_str(&format!("<h2>Sparade bokmärken ({})</h2>", root_items.len()));
            for (b, sn) in &root_items {
                push_row(&mut html, b, *sn);
            }
        }
        for folder in folder_names {
            let items: Vec<(&profile::Bookmark, Option<&str>)> = filtered
                .iter()
                .filter(|(b, _)| b.folder == folder)
                .map(|(b, sn)| (*b, sn.as_deref()))
                .collect();
            let encoded_folder = percent_encode_param(folder);
            html.push_str(&format!(
                "<div class=fhead>\
                   <h2>{fname} ({count})</h2>\
                   <div class=facts>\
                     <a class=btn-sec href=\"{BOOKMARKS}?open_folder={encoded_folder}\">Öppna alla ({count})</a>\
                     <a class=btn-sec href=\"{BOOKMARKS}?remove_folder={encoded_folder}\">Ta bort mapp</a>\
                   </div>\
                 </div>",
                fname = escape(folder),
                count = items.len(),
            ));
            for (b, sn) in &items {
                push_row(&mut html, b, *sn);
            }
        }
    }

    // Manual add bookmark card (with optional tags)
    html.push_str(&format!(
        "<h2>Lägg till bokmärke</h2>\
         <div class=card>\
           <form method=post action=\"{BOOKMARKS}\">\
             <div class=addgrid>\
               <div><div class=muted>Adress (t.ex. https://example.com)</div><input type=text name=add_url placeholder=\"https://example.com\"></div>\
               <div><div class=muted>Titel (valfritt)</div><input type=text name=add_title placeholder=\"Min sajt\"></div>\
               <div><div class=muted>Taggar (valfritt)</div><input type=text name=add_tags placeholder=\"rust, läslista\"></div>\
               <div><button>Lägg till</button></div>\
             </div>\
           </form>\
         </div>"
    ));

    html.push_str("</div>");
    Page::from_html(Url::parse(BOOKMARKS).unwrap(), &html)
}

/// The history page (`about:history`, Ctrl+H): searchable (including locally
/// indexed body text), grouped by day, with per-item delete.
pub fn history_page(visits: &profile::History, index: &page_index::PageIndex, query: &str, theme: &Theme) -> Page {
    let css = theme.page_css();
    let extra = "<style>\
        .top{display:flex;align-items:center;justify-content:space-between;gap:12px;flex-wrap:wrap;margin-bottom:18px}\
        .searchform{display:flex;gap:8px;flex:1;max-width:400px}\
        .hrow{display:flex;align-items:flex-start;gap:12px;background:var(--card);border:1px solid var(--border);border-radius:10px;padding:10px 14px;margin-bottom:6px;box-shadow:var(--shadow)}\
        .hrow .when{width:96px;flex-shrink:0;font-size:12px;color:var(--muted);padding-top:2px}\
        .hrow .info{min-width:0;flex:1}\
        .hrow .title{display:block;font-size:14px;font-weight:500;color:var(--text);white-space:nowrap;overflow:hidden;text-overflow:ellipsis}\
        .hrow .url{font-size:12px;color:var(--muted);white-space:nowrap;overflow:hidden;text-overflow:ellipsis}\
        .hrow .snippet{margin-top:4px;font-size:12.5px;color:var(--muted);line-height:1.45}\
        .hrow .snippet mark{background:var(--accent-soft);color:var(--accent-text);padding:0 3px;border-radius:3px}\
        .hrow .del{color:var(--muted);font-size:13px;padding:4px 8px;border-radius:6px}\
        </style>";
    let q_trimmed = query.trim();
    let q_lower = q_trimmed.to_lowercase();
    let mut html = format!(
        "<!doctype html><title>Historik</title>{css}{extra}<div class=wrap>\
         <div class=top>\
           <div><h1>Historik</h1><p>Besökta sidor, senast först. <a href=\"{SEARCH}\">Fulltextsök i sidtext &amp; bokmärken →</a></p></div>\
           <form class=searchform action=\"{HISTORY}\">\
             <input type=text name=q value=\"{qv}\" placeholder=\"Filtrera historik eller sidtext …\">\
             <button>Sök</button>\
           </form>\
         </div>",
        qv = attr(q_trimmed),
    );
    let recent: Vec<(&profile::Visit, Option<String>)> = visits
        .recent(500)
        .into_iter()
        .filter_map(|v| {
            if q_lower.is_empty() {
                return Some((v, None));
            }
            let meta_hit = v.url.to_lowercase().contains(&q_lower) || v.title.to_lowercase().contains(&q_lower);
            let body_snippet = index.matching_body_snippet(&v.url, q_trimmed);
            if meta_hit || body_snippet.is_some() {
                Some((v, body_snippet))
            } else {
                None
            }
        })
        .collect();
    if recent.is_empty() {
        let msg = if q_trimmed.is_empty() { "Inga besökta sidor än." } else { "Inga träffar i historiken." };
        html.push_str(&format!("<div class=card><p>{msg}</p></div>"));
    } else {
        let mut current_bucket = "";
        for (v, body_snippet) in recent {
            let bucket = profile::time_bucket(v.last);
            if bucket != current_bucket {
                current_bucket = bucket;
                html.push_str(&format!("<h2>{bucket}</h2>"));
            }
            let title = if v.title.is_empty() { profile::typed_form(&v.url) } else { &v.title };
            let ago = profile::ago(v.last);
            let encoded_url = percent_encode_param(&v.url);
            let snippet_html = match body_snippet.as_deref() {
                Some(sn) if !sn.is_empty() => format!("<div class=snippet>{}</div>", page_index::highlight_html(sn, q_trimmed)),
                _ => String::new(),
            };
            html.push_str(&format!(
                "<div class=hrow>\
                   <div class=when>{ago}</div>\
                   <div class=info>\
                     <a class=title href=\"{href}\">{title}</a>\
                     <div class=url>{shown}</div>\
                     {snippet_html}\
                   </div>\
                   <a class=del href=\"{HISTORY}?remove={encoded_url}\" title=\"Ta bort\">✕</a>\
                 </div>",
                href = attr(&v.url),
                title = escape(title),
                shown = escape(profile::typed_form(&v.url)),
            ));
        }
    }
    html.push_str("</div>");
    Page::from_html(Url::parse(HISTORY).unwrap(), &html)
}

/// Local full-text search across visited pages, bookmarks, and `#tags` (`about:search`).
pub fn search_page(
    index: &page_index::PageIndex,
    bookmarks: &profile::Bookmarks,
    visits: &profile::History,
    query: &str,
    index_enabled: bool,
    theme: &Theme,
) -> Page {
    let css = theme.page_css();
    let extra = "<style>\
        .top{display:flex;align-items:center;justify-content:space-between;gap:12px;flex-wrap:wrap;margin-bottom:14px}\
        .searchform{display:flex;gap:8px;width:100%;margin-bottom:14px}\
        .searchform input{font-size:15px;padding:10px 14px}\
        .tagbar{display:flex;flex-wrap:wrap;gap:6px;margin-bottom:16px}\
        .tagpill{display:inline-block;padding:4px 10px;border-radius:999px;background:var(--accent-soft);color:var(--accent-text);font-size:12px;font-weight:600}\
        .srow{background:var(--card);border:1px solid var(--border);border-radius:12px;padding:12px 16px;margin-bottom:10px;box-shadow:var(--shadow)}\
        .shead{display:flex;align-items:center;justify-content:space-between;gap:10px;flex-wrap:wrap}\
        .stitle{font-size:15px;font-weight:600;color:var(--text)}\
        .swhen{font-size:12px;color:var(--muted);white-space:nowrap}\
        .surl{font-size:12px;color:var(--muted);margin-top:2px;word-break:break-all}\
        .stags{display:flex;flex-wrap:wrap;gap:5px;margin-top:6px}\
        .stag{display:inline-block;padding:2px 8px;border-radius:999px;background:var(--accent-soft);color:var(--accent-text);font-size:11.5px;font-weight:600}\
        .sbm{display:inline-block;padding:2px 8px;border-radius:999px;background:var(--field);color:var(--text);font-size:11.5px;font-weight:600}\
        .snippet{margin-top:8px;font-size:13px;color:var(--text);line-height:1.5}\
        .snippet mark{background:var(--accent-soft);color:var(--accent-text);padding:0 3px;border-radius:3px;font-weight:600}\
        </style>";
    let q_trimmed = query.trim();
    let indexed_count = index.len();
    let bm_count = bookmarks.all().len();
    let status_note = if index_enabled {
        format!("{indexed_count} indexerade sidor · {bm_count} bokmärken · lagras helt lokalt i din profil.")
    } else {
        format!("{indexed_count} indexerade sidor · {bm_count} bokmärken · ny indexering är avstängd i Inställningar.")
    };
    let mut html = format!(
        "<!doctype html><title>Fulltextsök</title>{css}{extra}<div class=wrap>\
         <div class=top>\
           <div><h1>Fulltextsök i sidor &amp; bokmärken</h1><p>{status_note} Tips: använd <code>&quot;exakt fras&quot;</code>, <code>#tagg</code> eller <code>@pages</code> i adressfältet.</p></div>\
         </div>\
         <form class=searchform action=\"{SEARCH}\">\
           <input type=text name=q value=\"{qv}\" placeholder=\"Sök fraser du läst tidigare, t.ex. &quot;inline caches&quot; eller #rust …\">\
           <button>Sök</button>\
         </form>",
        qv = attr(q_trimmed),
    );

    let all_tags = bookmarks.all_tags();
    if !all_tags.is_empty() {
        html.push_str("<div class=tagbar>");
        for (tag, count) in all_tags.iter().take(20) {
            let tag_q = format!("#{tag}");
            html.push_str(&format!(
                "<a class=tagpill href=\"{SEARCH}?q={}\">#{} ({count})</a>",
                percent_encode_param(&tag_q),
                escape(tag)
            ));
        }
        html.push_str("</div>");
    }

    if q_trimmed.is_empty() {
        let recent = index.recent(25);
        html.push_str(&format!("<h2>Senast indexerade sidor ({})</h2>", recent.len()));
        if recent.is_empty() {
            html.push_str(&format!(
                "<div class=card><p>Inga sidor indexerade än. Besök webbsidor med fulltextsökning aktiverad (se <a href=\"{SETTINGS}\">Inställningar</a>) så kan du söka på fraser och innehåll du läst tidigare.</p></div>"
            ));
        } else {
            for p in recent {
                let shown_title = if p.title.is_empty() { profile::typed_form(&p.url) } else { p.title.as_str() };
                let when = if p.indexed_at > 0 { profile::ago(p.indexed_at) } else { String::new() };
                let tags = bookmarks.tags_for_url(&p.url);
                let bookmarked = bookmarks.contains_base_url(&p.url);
                let preview = page_index::build_snippet(&p.text, &[], 180);
                let mut meta_pills = String::new();
                if bookmarked || !tags.is_empty() {
                    meta_pills.push_str("<div class=stags>");
                    if bookmarked {
                        meta_pills.push_str("<span class=sbm>★ Bokmärke</span>");
                    }
                    for t in &tags {
                        let tag_q = format!("#{t}");
                        meta_pills.push_str(&format!(
                            "<a class=stag href=\"{SEARCH}?q={}\">#{}</a>",
                            percent_encode_param(&tag_q),
                            escape(t)
                        ));
                    }
                    meta_pills.push_str("</div>");
                }
                html.push_str(&format!(
                    "<div class=srow>\
                       <div class=shead><a class=stitle href=\"{href}\">{title}</a><span class=swhen>{when}</span></div>\
                       <div class=surl>{shown}</div>\
                       {meta_pills}\
                       <div class=snippet>{preview}</div>\
                     </div>",
                    href = attr(&p.url),
                    title = escape(shown_title),
                    shown = escape(profile::typed_form(&p.url)),
                    preview = escape(&preview),
                ));
            }
        }
    } else {
        let hits = index.search(q_trimmed, bookmarks, visits, 80);
        html.push_str(&format!("<h2>Träffar ({})</h2>", hits.len()));
        if hits.is_empty() {
            html.push_str(&format!(
                "<div class=card><p>Inga sidor eller bokmärken matchade <b>{}</b>.</p></div>",
                escape(q_trimmed)
            ));
        } else {
            for hit in hits {
                let shown_title = if hit.title.is_empty() { profile::typed_form(&hit.url) } else { hit.title.as_str() };
                let when = if hit.when > 0 { profile::ago(hit.when) } else { String::new() };
                let mut meta_pills = String::new();
                if hit.bookmarked || !hit.tags.is_empty() || !hit.folder.is_empty() {
                    meta_pills.push_str("<div class=stags>");
                    if hit.bookmarked {
                        meta_pills.push_str("<span class=sbm>★ Bokmärke</span>");
                    }
                    if !hit.folder.is_empty() {
                        meta_pills.push_str(&format!("<span class=sbm>{}</span>", escape(&hit.folder)));
                    }
                    for t in &hit.tags {
                        let tag_q = format!("#{t}");
                        meta_pills.push_str(&format!(
                            "<a class=stag href=\"{SEARCH}?q={}\">#{}</a>",
                            percent_encode_param(&tag_q),
                            escape(t)
                        ));
                    }
                    meta_pills.push_str("</div>");
                }
                let snippet_html = if !hit.snippet.is_empty() {
                    format!("<div class=snippet>{}</div>", page_index::highlight_html(&hit.snippet, q_trimmed))
                } else {
                    String::new()
                };
                html.push_str(&format!(
                    "<div class=srow>\
                       <div class=shead><a class=stitle href=\"{href}\">{title}</a><span class=swhen>{when}</span></div>\
                       <div class=surl>{shown}</div>\
                       {meta_pills}\
                       {snippet_html}\
                     </div>",
                    href = attr(&hit.url),
                    title = escape(shown_title),
                    shown = escape(profile::typed_form(&hit.url)),
                ));
            }
        }
    }

    html.push_str("</div>");
    Page::from_html(Url::parse(SEARCH).unwrap(), &html)
}

fn percent_encode_param(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn file_badge(name: &str) -> &'static str {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "pdf" => "PDF",
        "zip" | "tar" | "gz" | "xz" | "7z" | "rar" => "ARK",
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" => "BILD",
        "mp4" | "webm" | "mkv" | "mov" => "VID",
        "mp3" | "ogg" | "opus" | "wav" | "flac" => "LJUD",
        "txt" | "md" | "json" | "csv" | "xml" => "TEXT",
        "exe" | "msi" | "sh" | "AppImage" | "deb" => "PROG",
        _ => "FIL",
    }
}

/// The downloads list (`about:downloads`, Ctrl+J), newest first.
pub fn downloads_page(list: &downloads::Downloads, theme: &Theme) -> Page {
    let css = theme.page_css();
    let extra = "<style>\
        .drow{display:flex;align-items:center;gap:14px;background:var(--card);border:1px solid var(--border);border-radius:12px;padding:14px 16px;margin-bottom:10px;box-shadow:var(--shadow)}\
        .ext{width:44px;height:44px;border-radius:10px;background:var(--accent-soft);color:var(--accent-text);display:flex;align-items:center;justify-content:center;font-weight:700;font-size:11px;letter-spacing:0.04em;flex-shrink:0}\
        .dinfo{min-width:0;flex:1}\
        .dname{font-size:14.5px;font-weight:600;color:var(--text);word-break:break-word}\
        .dacts{margin-top:8px;display:flex;gap:10px;flex-wrap:wrap}\
        .dacts a{display:inline-block;padding:4px 10px;border-radius:6px;background:var(--accent-soft);color:var(--accent-text);font-size:12.5px;font-weight:600}\
        </style>";
    let mut html = format!("<!doctype html><title>Hämtningar</title>{css}{extra}<div class=wrap><h1>Hämtningar</h1><p>Filer som hämtats sparas i din hämtningsmapp.</p><br>");
    if list.all().is_empty() {
        html.push_str(&format!(
            "<div class=card><p>Inga hämtade filer än. Mappen för hämtningar kan ändras under <a href=\"{SETTINGS}\">Inställningar</a>.</p></div>"
        ));
    }
    for d in list.all().iter().rev() {
        let when = profile::ago(d.when);
        let source = escape(&d.url);
        let (status, actions) = match &d.state {
            downloads::State::Running => ("hämtas …".to_string(), String::new()),
            downloads::State::Done { bytes } => {
                let exists = d.path.as_ref().is_some_and(|p| p.exists());
                let open = if exists && !downloads::is_executable(&d.name) { format!("<a href=\"{DOWNLOADS}?open={}\">Öppna</a>", d.id) } else { String::new() };
                let show = if exists { format!("<a href=\"{DOWNLOADS}?show={}\">Visa i mapp</a>", d.id) } else { "<span class=muted>Filen finns inte längre</span>".into() };
                (downloads::format_size(*bytes), format!("<div class=dacts>{open}{show}</div>"))
            }
            downloads::State::Failed(why) => (String::new(), format!("<div class=failed>Misslyckades: {}</div>", escape(why))),
        };
        let facts: Vec<String> = [status, when, source].into_iter().filter(|f| !f.is_empty()).collect();
        html.push_str(&format!(
            "<div class=drow><div class=ext>{}</div><div class=dinfo><div class=dname>{}</div><div class=muted>{}</div>{actions}</div></div>",
            file_badge(&d.name),
            escape(&d.name),
            facts.join(" · ")
        ));
    }
    if !list.all().is_empty() {
        html.push_str(&format!(
            "<form action=\"{DOWNLOADS}\"><input type=hidden name=clear value=1><button class=sec>Rensa listan</button> <span class=muted>(filerna ligger kvar på disk)</span></form>"
        ));
    }
    html.push_str("</div>");
    Page::from_html(Url::parse(DOWNLOADS).unwrap(), &html)
}

/// The settings page (`about:settings`): structured cards with clear feedback.
pub fn settings_page(s: &settings::Settings, notice: Option<&str>, theme: &Theme) -> Page {
    let css = theme.page_css();
    let extra = "<style>\
        .field{margin:12px 0}\
        .field-title{font-size:13.5px;font-weight:600;color:var(--text);margin-bottom:5px}\
        .cols{display:grid;grid-template-columns:1fr 1fr;gap:14px}\
        .paused{display:flex;flex-wrap:wrap;gap:6px;margin-top:8px}\
        .paused a{display:inline-block;padding:3px 10px;border-radius:999px;background:var(--danger-soft);color:var(--danger);font-size:12px;font-weight:500}\
        ul.lists{padding-left:18px;margin:8px 0;font-size:12.5px;color:var(--muted)}\
        .actions{display:flex;gap:10px;flex-wrap:wrap;margin-top:8px}\
        </style>";
    let mut html = format!("<!doctype html><title>Inställningar</title>{css}{extra}<div class=wrap><h1>Inställningar</h1><p>Anpassa utseende, täthet, sökning och integritet.</p>");
    if let Some(msg) = notice {
        html.push_str(&format!("<div class=banner>✓ {}</div>", escape(msg)));
    }
    html.push_str(&format!("<form action=\"{SETTINGS}\">"));

    // 1. Utseende & täthet
    html.push_str("<h2>Utseende</h2><div class=card><div class=cols>");
    html.push_str("<div class=field><div class=field-title>Tema</div><select name=theme>");
    for t in settings::ThemeMode::ALL {
        let sel = if t == s.theme { " selected" } else { "" };
        html.push_str(&format!("<option value={}{sel}>{}</option>", t.key(), t.name()));
    }
    html.push_str("</select><p>Styr både webbläsarens UI och sidors mörkerläge.</p></div>");
    html.push_str("<div class=field><div class=field-title>Täthet i verktygsfältet</div><select name=density>");
    for d in settings::Density::ALL {
        let sel = if d == s.density { " selected" } else { "" };
        html.push_str(&format!("<option value={}{sel}>{}</option>", d.key(), d.name()));
    }
    html.push_str("</select><p>Kompakt läge ger mer plats åt sidans innehåll.</p></div>");
    html.push_str("</div>");
    html.push_str(&format!(
        "<div class=cols>\
         <div class=field><div class=field-title>Flikrad</div>\
         <select name=vertical_tabs><option value=off{}>Horisontell (högst upp)</option><option value=on{}>Vertikal (sidopanel till vänster)</option></select>\
         <p>Valfritt sidofält som ger mer vertikal plats och översikt vid många flikar (<code>Ctrl+Skift+S</code>).</p></div>\
         <div class=field><div class=field-title>Vertikal sidopanel</div><select name=vertical_tabs_mode>",
        if !s.vertical_tabs { " selected" } else { "" },
        if s.vertical_tabs { " selected" } else { "" },
    ));
    for m in settings::VerticalTabsMode::ALL {
        let sel = if m == s.vertical_tabs_mode { " selected" } else { "" };
        html.push_str(&format!("<option value={}{sel}>{}</option>", m.key(), m.name()));
    }
    html.push_str("</select><p>Gäller när vertikala flikar är aktiverade — kan även fällas ihop direkt i sidofältet.</p></div></div>");
    html.push_str(&format!(
        "<div class=cols>\
         <div class=field><div class=field-title>Smart mörkt läge för ljusa sajter</div>\
         <select name=smart_dark><option value=off{}>Avstängd (följ sajtens eget tema)</option><option value=on{}>På (mörka färger utan att invertera bilder/video)</option></select></div>\
         <div class=field><div class=field-title>Laddningsstatistik i verktygsfältet</div>\
         <select name=load_stats><option value=off{}>Visa bara vid fel (renare fält)</option><option value=on{}>Visa alltid tid, förfrågningar och data</option></select></div>\
         </div>",
        if !s.smart_dark_mode { " selected" } else { "" },
        if s.smart_dark_mode { " selected" } else { "" },
        if !s.show_load_stats { " selected" } else { "" },
        if s.show_load_stats { " selected" } else { "" },
    ));
    html.push_str("</div>");

    // 2. Sök & start
    html.push_str("<h2>Sök &amp; start</h2><div class=card><div class=cols>");
    html.push_str("<div class=field><div class=field-title>Sökmotor i adressfältet</div><select name=search>");
    for e in settings::Search::ALL {
        let sel = if e == s.search { " selected" } else { "" };
        html.push_str(&format!("<option value={}{sel}>{}</option>", e.key(), e.name()));
    }
    html.push_str("</select><p>Snabbkommandon: <code>!w</code>, <code>!yt</code>, <code>!gh</code>, <code>!r</code>, <code>!ddg</code>, <code>!mdn</code>, <code>@tabs</code>, <code>@bookmarks</code>, <code>@history</code>, <code>@pages</code>.</p></div>");
    html.push_str("<div class=field><div class=field-title>Standardzoom</div><select name=zoom>");
    for z in settings::ZOOMS {
        let sel = if z == s.zoom { " selected" } else { "" };
        html.push_str(&format!("<option value={z}{sel}>{z} %</option>"));
    }
    html.push_str("</select></div></div>");
    html.push_str(&format!(
        "<div class=field><div class=field-title>Zoomläge</div>\
         <select name=zoom_text_only><option value=off{}>Hela sidan (text, bilder och layout)</option><option value=on{}>Endast text (behåll sidlayout och bilder)</option></select>\
         <p>Gäller <code>Ctrl++</code>, <code>Ctrl+-</code>, <code>Ctrl+0</code> och standardzoom. Kan även växlas direkt i menyn.</p></div>",
        if !s.zoom_text_only { " selected" } else { "" },
        if s.zoom_text_only { " selected" } else { "" },
    ));
    html.push_str("<div class=cols><div class=field><div class=field-title>Scrollhastighet (mushjul per klick)</div><select name=scroll_step>");
    for step in settings::SCROLL_STEPS {
        let sel = if step == s.scroll_step { " selected" } else { "" };
        let label = match step {
            60 => "60 px (Långsam)",
            96 => "96 px (Normal)",
            135 => "135 px (Snabb)",
            180 => "180 px (Extra snabb)",
            _ => "Normal",
        };
        html.push_str(&format!("<option value={step}{sel}>{label}</option>"));
    }
    html.push_str(&format!(
        "</select></div><div class=field><div class=field-title>Mjuk scrollning</div>\
         <select name=smooth_scroll><option value=on{}>På (mjuk &amp; rapp 120 Hz)</option><option value=off{}>Av (direkt steg)</option></select></div></div>",
        if s.smooth_scroll { " selected" } else { "" },
        if s.smooth_scroll { "" } else { " selected" }
    ));
    let checked = |b: bool| if b { " checked" } else { "" };
    html.push_str(&format!(
        "<div class=cols><div class=field><div class=field-title>Vid start</div>\
         <label><input type=radio name=startup value=restore{}> Öppna flikarna från förra gången</label>\
         <label><input type=radio name=startup value=newtab{}> Öppna en ny flik</label></div>\
         <div class=field><div class=field-title>Ctrl+Tab flikordning</div>\
         <select name=ctrl_tab_mru><option value=off{}>Tabbordning (vänster till höger)</option><option value=on{}>Senast använda (MRU)</option></select>\
         <p><code>Ctrl+PgUp</code>/<code>Ctrl+PgDn</code> byter alltid i tabbordning.</p></div></div>\
         <div class=field><div class=field-title>Lokal fulltextsökning</div>\
         <select name=fulltext_index><option value=on{}>På (indexera sidtext lokalt för about:search &amp; @pages)</option><option value=off{}>Avstängd</option></select>\
         <p>Sök fraser du läst tidigare på <a href=\"{SEARCH}\">about:search</a> eller med <code>@pages</code> i adressfältet. Lagras bara i din lokala profil.</p></div>\
         <div class=field><div class=field-title>Uppdateringskoll</div>\
         <select name=check_updates><option value=on{}>Kolla efter nya releaser på GitHub (max 1 gång/dygn)</option><option value=off{}>Avstängd</option></select></div>",
        checked(s.startup == settings::Startup::Restore),
        checked(s.startup == settings::Startup::NewTab),
        if !s.ctrl_tab_mru { " selected" } else { "" },
        if s.ctrl_tab_mru { " selected" } else { "" },
        if s.fulltext_index { " selected" } else { "" },
        if s.fulltext_index { "" } else { " selected" },
        if s.check_updates { " selected" } else { "" },
        if s.check_updates { "" } else { " selected" },
    ));
    html.push_str("</div>");

    // 3. Hämtningar
    let default_dir = downloads::default_dir().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default();
    let dir = s.download_dir.as_ref().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default();
    html.push_str(&format!(
        "<h2>Hämtningar</h2><div class=card><div class=field><div class=field-title>Spara hämtade filer i</div>\
         <input type=text name=downloads value=\"{}\" placeholder=\"{}\"><p>Lämna tomt för standardmappen: {}</p></div></div>",
        attr(&dir),
        attr(&default_dir),
        escape(&default_dir)
    ));

    // 4. Annons- och spårningsblockering
    let rules = adblock::counts();
    html.push_str(&format!(
        "<h2>Annonser och spårare</h2><div class=card>\
         <div class=field><div class=field-title>Innehållsblockerare</div>\
         <select name=adblock><option value=on{}>Blockera annonser och spårare</option><option value=off{}>Avstängd</option></select>\
         <p>{} regler inlästa ({} blockerar, {} undantag, {} döljer element). Egna regler: filters/user.txt.</p></div>\
         <div class=cols>\
         <div class=field><div class=field-title>Rensa spårningsparametrar i URL</div>\
         <select name=strip_tracking><option value=on{}>Rensa automatiskt vid navigering (utm_*, fbclid, …)</option><option value=off{}>Avstängd</option></select></div>\
         <div class=field><div class=field-title>Global Privacy Control (Sec-GPC)</div>\
         <select name=send_gpc><option value=on{}>Skicka Sec-GPC: 1</option><option value=off{}>Skicka inte</option></select></div>\
         </div>\
         <div class=cols>\
         <div class=field><div class=field-title>Cookie-banners (samtyckesrutor)</div>\
         <select name=cookie_banners><option value=on{}>Dölj automatiskt & lås upp scroll</option><option value=off{}>Visa normalt</option></select></div>\
         <div class=field><div class=field-title>HTTPS-Only-läge</div>\
         <select name=https_only><option value=off{}>Avstängd (tillåt HTTP och HTTPS)</option><option value=on{}>På (uppgradera till HTTPS, varna vid HTTP)</option></select>\
         <p>Lokala adresser (<code>localhost</code> / <code>127.0.0.1</code>) är alltid undantagna.</p></div>\
         </div>\
         <div class=cols>\
         <div class=field><div class=field-title>Inbyggd lösenordshanterare</div>\
         <select name=password_manager><option value=on{}>På (fråga om spara &amp; Ctrl+Skift+L)</option><option value=off{}>Avstängd (för Bitwarden / KeePassXC / OS-autofyll)</option></select>\
         <p>Stäng av helt om du använder en extern lösenordshanterare så att inga spara-rutor eller <code>Ctrl+Skift+L</code> kolliderar.</p></div>\
         <div class=field><div class=field-title>Automatisk uppspelning (Autoplay)</div><select name=autoplay>",
        if s.adblock { " selected" } else { "" },
        if s.adblock { "" } else { " selected" },
        rules.block + rules.allow + rules.hide,
        rules.block,
        rules.allow,
        rules.hide,
        if s.strip_tracking_on_nav { " selected" } else { "" },
        if s.strip_tracking_on_nav { "" } else { " selected" },
        if s.send_gpc { " selected" } else { "" },
        if s.send_gpc { "" } else { " selected" },
        if s.hide_cookie_banners { " selected" } else { "" },
        if s.hide_cookie_banners { "" } else { " selected" },
        if !s.https_only { " selected" } else { "" },
        if s.https_only { " selected" } else { "" },
        if s.password_manager { " selected" } else { "" },
        if !s.password_manager { " selected" } else { "" }
    ));
    for p in crate::media::AutoplayPolicy::ALL {
        let sel = if p == s.autoplay { " selected" } else { "" };
        html.push_str(&format!("<option value={}{sel}>{}</option>", p.key(), p.name()));
    }
    html.push_str("</select></div></div><ul class=lists>");
    for (_, name, address) in adblock::LISTS {
        html.push_str(&format!("<li><b>{}</b>: {}</li>", escape(name), escape(address)));
    }
    html.push_str("</ul>");
    if !s.adblock_paused.is_empty() {
        html.push_str("<div class=field><div class=field-title>Pausad på följande sajter (klicka för att återaktivera)</div><div class=paused>");
        for host in &s.adblock_paused {
            html.push_str(&format!("<a href=\"{SETTINGS}?unpause={}\">{} ✕</a>", percent_encode_param(host), escape(host)));
        }
        html.push_str("</div></div>");
    }
    html.push_str("</div><button>Spara inställningar</button></form>");

    // 5. Integritet
    let profile_loc = match profile::directory() {
        Some(dir) if profile::is_portable() => format!("{} (portabelt läge)", escape(&dir.to_string_lossy())),
        Some(dir) => escape(&dir.to_string_lossy()),
        None => "(ingen mapp)".into(),
    };
    html.push_str(&format!(
        "<h2>Integritet</h2><div class=card><div class=actions>\
         <a href=\"{PASSWORDS}\" style='display:inline-block;padding:8px 14px;border-radius:8px;background:var(--accent-soft);color:var(--accent-text);font-weight:600'>Hantera sparade lösenord</a>\
         <a href=\"{SEARCH}\" style='display:inline-block;padding:8px 14px;border-radius:8px;background:var(--accent-soft);color:var(--accent-text);font-weight:600'>Fulltextsök i sidor</a>\
         <form action=\"{SETTINGS}\"><input type=hidden name=clear value=history><button class=danger>Rensa historiken</button></form>\
         <form action=\"{SETTINGS}\"><input type=hidden name=clear value=page_index><button class=danger>Rensa sökindex</button></form>\
         <form action=\"{SETTINGS}\"><input type=hidden name=clear value=cookies><button class=danger>Rensa cookies och cache</button></form>\
         </div><p style='margin-top:10px'>Profilen lagras lokalt i {}.</p></div></div>",
        profile_loc
    ));
    Page::from_html(Url::parse(SETTINGS).unwrap(), &html)
}

/// The password manager page (`about:passwords`): encrypted local logins with
/// search, masked reveal toggle, manual add, remove and never-save exclusions.
pub fn passwords_page(
    store: &passwords::PasswordStore,
    enabled: bool,
    query: &str,
    reveal_idx: Option<usize>,
    notice: Option<&str>,
    theme: &Theme,
) -> Page {
    let css = theme.page_css();
    let extra = "<style>\
        .top{display:flex;align-items:center;justify-content:space-between;gap:12px;flex-wrap:wrap;margin-bottom:18px}\
        .searchform{display:flex;gap:8px;flex:1;max-width:380px}\
        .pwstatus{display:flex;align-items:center;justify-content:space-between;gap:12px;flex-wrap:wrap;background:var(--card);border:1px solid var(--border);border-radius:12px;padding:12px 16px;margin-bottom:16px}\
        .pwstatus.off{border-color:var(--danger);background:var(--danger-soft)}\
        .pwstatus a{display:inline-block;padding:6px 12px;border-radius:8px;background:var(--accent-soft);color:var(--accent-text);font-size:12.5px;font-weight:600;white-space:nowrap}\
        .pwstatus a.offbtn{background:var(--danger-soft);color:var(--danger)}\
        .prow{display:flex;align-items:center;gap:14px;background:var(--card);border:1px solid var(--border);border-radius:12px;padding:12px 16px;margin-bottom:8px;box-shadow:var(--shadow)}\
        .pinfo{min-width:0;flex:1}\
        .porigin{font-size:14.5px;font-weight:600;color:var(--text);word-break:break-word}\
        .pmeta{font-size:12.5px;color:var(--muted);margin-top:3px;display:flex;gap:12px;flex-wrap:wrap;align-items:center}\
        .psecret{font-family:monospace;background:var(--field);padding:2px 8px;border-radius:6px;color:var(--text)}\
        .pacts{display:flex;gap:8px;flex-shrink:0;flex-wrap:wrap}\
        .pacts a{display:inline-block;padding:5px 10px;border-radius:7px;background:var(--accent-soft);color:var(--accent-text);font-size:12.5px;font-weight:600}\
        .pacts a.del{background:var(--danger-soft);color:var(--danger)}\
        .addgrid{display:grid;grid-template-columns:1.2fr 1fr 1fr auto;gap:8px;align-items:end}\
        .neverlist{display:flex;flex-wrap:wrap;gap:6px;margin-top:8px}\
        .neverlist a{display:inline-block;padding:4px 10px;border-radius:999px;background:var(--danger-soft);color:var(--danger);font-size:12px;font-weight:500}\
        </style>";
    let q_trimmed = query.trim();
    let q_lower = q_trimmed.to_lowercase();
    let subtitle = if enabled {
        "Lagras krypterat lokalt med AEAD + OS-nyckel. Tryck <kbd>Ctrl+Skift+L</kbd> på en inloggningssida för att fylla i manuellt."
    } else {
        "Inbyggd lösenordshanterare är avstängd — inga spara-rutor, autofyll-tips eller <kbd>Ctrl+Skift+L</kbd> fångas av webbläsaren."
    };
    let mut html = format!(
        "<!doctype html><title>Lösenord</title>{css}{extra}<div class=wrap>\
         <div class=top>\
           <div><h1>Lösenord</h1><p>{subtitle}</p></div>\
           <form class=searchform action=\"{PASSWORDS}\">\
             <input type=text name=q value=\"{qv}\" placeholder=\"Sök webbplats eller användare …\">\
             <button>Sök</button>\
           </form>\
         </div>",
        qv = attr(q_trimmed),
    );
    if enabled {
        html.push_str(&format!(
            "<div class=pwstatus>\
               <span>Använder du Bitwarden, KeePassXC eller OS-autofyll? Du kan stänga av den inbyggda lösenordshanteraren helt.</span>\
               <a class=offbtn href=\"{PASSWORDS}?enabled=off\">Stäng av lösenordshanteraren</a>\
             </div>"
        ));
    } else {
        html.push_str(&format!(
            "<div class=\"pwstatus off\">\
               <span><b>Inbyggd lösenordshanterare är avstängd.</b> Befintliga poster nedan kan fortfarande visas eller rensas.</span>\
               <a href=\"{PASSWORDS}?enabled=on\">Aktivera igen</a>\
             </div>"
        ));
    }
    if let Some(msg) = notice {
        html.push_str(&format!("<div class=banner>✓ {}</div>", escape(msg)));
    }

    // Saved credentials list (sorted by origin then username, matching remove_sorted_index).
    let entries = store.all();
    let filtered: Vec<(usize, &passwords::Credential)> = entries
        .into_iter()
        .enumerate()
        .filter(|(_, c)| {
            q_lower.is_empty()
                || c.origin.to_lowercase().contains(&q_lower)
                || c.username.to_lowercase().contains(&q_lower)
        })
        .collect();

    html.push_str(&format!("<h2>Sparade inloggningar ({})</h2>", filtered.len()));
    if filtered.is_empty() {
        let msg = if store.is_empty() {
            if enabled {
                "Inga sparade lösenord än. När du loggar in på en HTTPS-sida (eller lokal värd) frågar SlopBrowse om du vill spara."
            } else {
                "Inga sparade lösenord. Den inbyggda lösenordshanteraren är avstängd."
            }
        } else {
            "Inga sparade inloggningar matchade sökningen."
        };
        html.push_str(&format!("<div class=card><p>{msg}</p></div>"));
    } else {
        for (sorted_i, c) in &filtered {
            let shown_user = if c.username.is_empty() { "(inget användarnamn)" } else { c.username.as_str() };
            let revealed = reveal_idx == Some(*sorted_i);
            let secret = if revealed { escape(&c.password) } else { "••••••••".to_string() };
            let toggle_href = if revealed {
                format!("{PASSWORDS}?reveal=none")
            } else {
                format!("{PASSWORDS}?reveal={sorted_i}")
            };
            let toggle_label = if revealed { "Dölj" } else { "Visa" };
            let when = if c.updated_at > 0 { format!(" · {}", profile::ago(c.updated_at)) } else { String::new() };
            html.push_str(&format!(
                "<div class=prow>\
                   <div class=pinfo>\
                     <div class=porigin>{origin}</div>\
                     <div class=pmeta><span>{user}</span><span class=psecret>{secret}</span><span>{when}</span></div>\
                   </div>\
                   <div class=pacts>\
                     <a href=\"{toggle_href}\">{toggle_label}</a>\
                     <a class=del href=\"{PASSWORDS}?remove={sorted_i}\">Ta bort</a>\
                   </div>\
                 </div>",
                origin = escape(&c.origin),
                user = escape(shown_user),
            ));
        }
    }

    // Manual add card
    html.push_str(&format!(
        "<h2>Lägg till inloggning</h2>\
         <div class=card>\
           <form method=post action=\"{PASSWORDS}\">\
             <div class=addgrid>\
               <div><div class=muted>Ursprung (t.ex. https://example.com)</div><input type=text name=add_origin placeholder=\"https://example.com\"></div>\
               <div><div class=muted>Användarnamn / e-post</div><input type=text name=add_user placeholder=\"namn@example.com\"></div>\
               <div><div class=muted>Lösenord</div><input type=password name=add_pass placeholder=\"Lösenord\"></div>\
               <div><button>Spara</button></div>\
             </div>\
           </form>\
         </div>"
    ));

    // Never-save exclusions
    if !store.never_origins().is_empty() {
        html.push_str("<h2>Spara aldrig på följande sajter</h2><div class=card><p>Klicka på en sajt för att tillåta lösenordssparande igen.</p><div class=neverlist>");
        for origin in store.never_origins() {
            html.push_str(&format!(
                "<a href=\"{PASSWORDS}?unnever={}\">{} ✕</a>",
                percent_encode_param(origin),
                escape(origin)
            ));
        }
        html.push_str("</div></div>");
    }

    if !store.is_empty() || !store.never_origins().is_empty() {
        html.push_str(&format!(
            "<div style='margin-top:16px'><form action=\"{PASSWORDS}\"><input type=hidden name=clear value=all><button class=danger>Rensa alla sparade lösenord</button></form></div>"
        ));
    }

    html.push_str("</div>");
    Page::from_html(Url::parse(PASSWORDS).unwrap(), &html)
}

/// The page shown when a load fails (TLS certificate warning or network error).
pub fn error_page(url: Url, error: &str, previous: Option<&Url>, theme: &Theme) -> Page {
    let css = theme.page_css();
    let extra = "<style>\
        .errwrap{max-width:580px;margin:48px auto}\
        .errcard{background:var(--card);border:1px solid var(--border);border-radius:16px;padding:28px 32px;box-shadow:var(--shadow)}\
        .erricon{width:46px;height:46px;border-radius:12px;display:flex;align-items:center;justify-content:center;margin-bottom:16px}\
        .erricon.cert{background:var(--danger-soft);color:var(--danger)}\
        .erricon.net{background:var(--accent-soft);color:var(--accent-text)}\
        .detail{margin-top:18px;padding:10px 12px;border-radius:8px;background:var(--field);font-family:monospace;font-size:12px;color:var(--muted);word-break:break-word}\
        a.main{display:inline-block;background:var(--accent);color:#fff;padding:10px 22px;border-radius:8px;font-weight:600;margin-top:16px}\
        </style>";
    let certificate = error.to_ascii_lowercase().contains("certificate") || error.contains("UnknownIssuer");
    let html = if certificate {
        let away = previous.map_or_else(|| NEW_TAB.to_string(), |u| attr(&u.to_string()));
        let icon = r#"<svg width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linejoin="round"><path d="M12 3L4 6.5v5.5c0 4.6 3.1 8.8 8 10 4.9-1.2 8-5.4 8-10V6.5L12 3z"/><path d="M12 8.5v4.5"/><circle cx="12" cy="15.8" r="1" fill="currentColor"/></svg>"#;
        format!(
            "<!doctype html><title>Anslutningen är inte säker</title>{css}{extra}<div class=errwrap><div class=errcard>\
             <div class='erricon cert'>{icon}</div>\
             <h1 style=\"color:var(--danger)\">Anslutningen är inte säker</h1>\
             <p>Sajten <b>{host}</b> kunde inte visa att den är den den utger sig för att vara. Någon kan försöka läsa eller ändra det du skickar och tar emot. Det säkra är att inte fortsätta.</p>\
             <a class=main href=\"{away}\">Tillbaka till säkerheten</a>\
             <div class=detail>{detail}</div>\
             </div></div>",
            host = escape(url.host().unwrap_or_default()),
            detail = escape(error),
        )
    } else {
        let icon = r#"<svg width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="9"/><path d="M12 8v4"/><circle cx="12" cy="16" r="1" fill="currentColor"/></svg>"#;
        format!(
            "<!doctype html><title>Kunde inte ladda sidan</title>{css}{extra}<div class=errwrap><div class=errcard>\
             <div class='erricon net'>{icon}</div>\
             <h1>Kunde inte ladda sidan</h1>\
             <p>Webbläsaren kunde inte nå <b>{host}</b>.</p>\
             <a class=main href=\"{again}\">Försök igen</a>\
             <div class=detail>{detail}</div>\
             </div></div>",
            host = escape(url.host().map(str::to_string).unwrap_or_else(|| url.to_string()).as_str()),
            detail = escape(error),
            again = attr(&url.to_string()),
        )
    };
    Page::from_html(url, &html)
}

/// Interstitial warning page shown when HTTPS-Only mode blocks a plain `http://`
/// navigation (after an automatic HTTPS upgrade failed/downgraded, or immediately
/// for insecure `POST`s and non-standard HTTP ports).
pub fn https_only_page(pending: &https_only::PendingInterstitial, theme: &Theme) -> Page {
    let css = theme.page_css();
    let extra = "<style>\
        .errwrap{max-width:600px;margin:48px auto}\
        .errcard{background:var(--card);border:1px solid var(--border);border-radius:16px;padding:28px 32px;box-shadow:var(--shadow)}\
        .erricon{width:46px;height:46px;border-radius:12px;display:flex;align-items:center;justify-content:center;margin-bottom:16px;background:var(--danger-soft);color:var(--danger)}\
        .urlbox{margin:14px 0;padding:10px 12px;border-radius:8px;background:var(--field);font-family:monospace;font-size:12.5px;color:var(--text);word-break:break-all}\
        .detail{margin-top:16px;padding:10px 12px;border-radius:8px;background:var(--field);font-family:monospace;font-size:12px;color:var(--muted);word-break:break-word}\
        .acts{display:flex;gap:12px;flex-wrap:wrap;align-items:center;margin-top:20px}\
        a.main{display:inline-block;background:var(--accent);color:#fff;padding:10px 22px;border-radius:8px;font-weight:600}\
        a.proceed{display:inline-block;background:var(--danger-soft);color:var(--danger);border:1px solid var(--danger);padding:9px 16px;border-radius:8px;font-weight:600;font-size:13.5px}\
        .foot{margin-top:16px;font-size:12.5px;color:var(--muted)}\
        </style>";
    let host = pending
        .http_url
        .host()
        .map(security_ui::safe_display_host)
        .unwrap_or_else(|| security_ui::safe_display_url(&pending.http_url));
    let shown_url = security_ui::safe_display_url(&pending.http_url);
    let away = pending
        .previous
        .as_ref()
        .map_or_else(|| NEW_TAB.to_string(), |u| attr(&u.to_string()));
    let proceed = format!("{HTTPS_ONLY}?proceed={}", percent_encode_param(&pending.token));
    let icon = r#"<svg width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect x="4" y="11" width="16" height="10" rx="2"/><path d="M8 11V7a4 4 0 0 1 7.6-1.7"/><path d="M12 15v2"/></svg>"#;
    let detail_html = match pending.reason.detail() {
        Some(d) => format!("<div class=detail>{}</div>", escape(d)),
        None => String::new(),
    };
    let html = format!(
        "<!doctype html><title>HTTPS-Only-läge: anslutningen är inte krypterad</title>{css}{extra}\
         <div class=errwrap><div class=errcard>\
           <div class=erricon>{icon}</div>\
           <h1 style=\"color:var(--danger)\">Anslutningen är inte krypterad</h1>\
           <p>Du har aktiverat <b>HTTPS-Only-läge</b>, men en krypterad anslutning till <b>{host}</b> kunde inte användas. {summary}</p>\
           <div class=urlbox>{shown_url}</div>\
           <p>Om du fortsätter över okrypterad HTTP kan andra på nätverket se eller ändra innehållet. Undantaget gäller bara denna gång.</p>\
           <div class=acts>\
             <a class=main href=\"{away}\">Tillbaka till säkerheten</a>\
             <a class=proceed href=\"{proceed}\">Fortsätt till HTTP (en gång)</a>\
           </div>\
           {detail_html}\
           <div class=foot>Du kan ändra HTTPS-Only-läge under <a href=\"{SETTINGS}\">Inställningar</a>.</div>\
         </div></div>",
        host = escape(&host),
        summary = escape(&pending.reason.summary()),
        shown_url = escape(&shown_url),
    );
    Page::from_html(Url::parse(HTTPS_ONLY).unwrap(), &html)
}

/// Informational fallback page if `about:https-only` is opened directly without
/// an active blocked HTTP navigation.
pub fn https_only_status_page(enabled: bool, theme: &Theme) -> Page {
    let css = theme.page_css();
    let status = if enabled {
        "HTTPS-Only-läge är <b>aktiverat</b>. Okrypterade HTTP-navigeringar uppgraderas automatiskt till HTTPS eller stoppas med en varningssida."
    } else {
        "HTTPS-Only-läge är <b>avstängt</b>. Du kan aktivera det under Inställningar för att alltid kräva HTTPS på externa webbplatser."
    };
    let html = format!(
        "<!doctype html><title>HTTPS-Only-läge</title>{css}<div class=wrap><div class=card>\
         <h1>HTTPS-Only-läge</h1>\
         <p>{status}</p>\
         <p style='margin-top:14px'><a class=btn href=\"{SETTINGS}\">Öppna Inställningar</a> &nbsp; <a href=\"{NEW_TAB}\">Ny flik</a></p>\
         </div></div>"
    );
    Page::from_html(Url::parse(HTTPS_ONLY).unwrap(), &html)
}

/// Simple themed message page (used for invalid URLs or small notices).
/// A message page with preformatted details under the message (a crashed
/// renderer's last lines).
pub fn message_page_with_details(url: Url, title: &str, body: &str, details: &str, theme: &Theme) -> Page {
    let css = theme.page_css();
    let html = format!(
        "<!doctype html><title>{t}</title>{css}<div class=wrap><div class=card><h1>{t}</h1><p>{b}</p></div>\
         <h2>Detaljer</h2><pre style=\"white-space:pre-wrap;overflow-wrap:anywhere;font-size:12px;line-height:1.45;margin:0\" class=card>{d}</pre></div>",
        t = escape(title),
        b = escape(body),
        d = escape(details),
    );
    Page::from_html(url, &html)
}

pub fn message_page(url: Url, title: &str, body: &str, theme: &Theme) -> Page {
    let css = theme.page_css();
    let html = format!(
        "<!doctype html><title>{t}</title>{css}<div class=wrap><div class=card><h1>{t}</h1><p>{b}</p></div></div>",
        t = escape(title),
        b = escape(body),
    );
    Page::from_html(url, &html)
}
