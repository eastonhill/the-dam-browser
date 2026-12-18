//! Built-in `about:` pages and error pages, styled with the active [`Theme`]
//! and showcased through SlopBrowse's own CSS Grid/Flexbox engine.

use crate::theme::Theme;
use crate::{adblock, downloads, escape, https_only, passwords, profile, security_ui, settings, Page};
use slop_url::Url;

pub const NEW_TAB: &str = "about:newtab";
pub const BOOKMARKS: &str = "about:bookmarks";
pub const HISTORY: &str = "about:history";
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

/// The bookmarks manager (`about:bookmarks`, Ctrl+Shift+O): search, add/remove,
/// and one-click Netscape HTML (`bookmarks.html`) import & export compatible
/// with Chrome, Firefox, and Brave.
pub fn bookmarks_page(
    bookmarks: &profile::Bookmarks,
    query: &str,
    notice: Option<&str>,
    theme: &Theme,
) -> Page {
    let css = theme.page_css();
    let extra = "<style>\
        .top{display:flex;align-items:center;justify-content:space-between;gap:12px;flex-wrap:wrap;margin-bottom:18px}\
        .searchform{display:flex;gap:8px;flex:1;max-width:380px}\
        .io-acts{display:flex;gap:10px;flex-wrap:wrap;align-items:center;margin-bottom:8px}\
        .brow{display:flex;align-items:center;gap:12px;background:var(--card);border:1px solid var(--border);border-radius:10px;padding:10px 14px;margin-bottom:6px;box-shadow:var(--shadow)}\
        .brow .badge{width:30px;height:30px;border-radius:8px;display:flex;align-items:center;justify-content:center;font-weight:700;font-size:13px;flex-shrink:0}\
        .brow .info{min-width:0;flex:1}\
        .brow .title{display:block;font-size:14px;font-weight:500;color:var(--text);white-space:nowrap;overflow:hidden;text-overflow:ellipsis}\
        .brow .url{font-size:12px;color:var(--muted);white-space:nowrap;overflow:hidden;text-overflow:ellipsis}\
        .brow .del{color:var(--muted);font-size:13px;padding:4px 8px;border-radius:6px}\
        .addgrid{display:grid;grid-template-columns:1.4fr 1fr auto;gap:8px;align-items:end}\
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
           <div><h1>Bokmärken</h1><p>{total} sparade sidor. Tryck <kbd>Ctrl+D</kbd> för aktuell sida eller <kbd>Ctrl+Skift+D</kbd> för alla öppna flikar.</p></div>\
           <form class=searchform action=\"{BOOKMARKS}\">\
             <input type=text name=q value=\"{qv}\" placeholder=\"Sök bokmärken eller mappar …\">\
             <button>Sök</button>\
           </form>\
         </div>",
        qv = attr(q_trimmed),
    );
    if let Some(msg) = notice {
        html.push_str(&format!("<div class=banner>✓ {}</div>", escape(msg)));
    }

    // One-click Netscape HTML import & export card
    html.push_str(&format!(
        "<h2>Importera &amp; exportera (Chrome / Firefox / Brave)</h2>\
         <div class=card>\
           <div class=io-acts>\
             <a class=btn href=\"{BOOKMARKS}?import=1\">Importera bookmarks.html</a>\
             <a class=btn-sec href=\"{BOOKMARKS}?export=1\">Exportera bookmarks.html</a>\
           </div>\
           <p>Standardformatet Netscape HTML (<code>bookmarks.html</code>) fungerar direkt med Chrome, Firefox, Brave, Edge och Safari. Export sparas i din hämtningsmapp.</p>\
         </div>"
    ));

    // Filtered bookmark list
    let filtered: Vec<&profile::Bookmark> = bookmarks
        .all()
        .iter()
        .filter(|b| {
            q_lower.is_empty()
                || q_lower.split_whitespace().all(|w| {
                    b.url.to_lowercase().contains(w)
                        || b.title.to_lowercase().contains(w)
                        || b.folder.to_lowercase().contains(w)
                })
        })
        .collect();
    let push_row = |html: &mut String, b: &profile::Bookmark| {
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
        html.push_str(&format!(
            "<div class=brow>\
               <div class=badge style=\"background:{bg};color:{fg}\">{letter}</div>\
               <div class=info>\
                 <a class=title href=\"{href}\">{title}</a>\
                 <div class=url>{shown}</div>\
               </div>\
               <a class=del href=\"{remove_href}\" title=\"Ta bort\">✕</a>\
             </div>",
            href = attr(&b.url),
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
        let root_items: Vec<&profile::Bookmark> = filtered.iter().copied().filter(|b| b.folder.is_empty()).collect();
        let mut folder_names: Vec<&str> = Vec::new();
        for b in &filtered {
            if !b.folder.is_empty() && !folder_names.contains(&b.folder.as_str()) {
                folder_names.push(b.folder.as_str());
            }
        }
        if !root_items.is_empty() || folder_names.is_empty() {
            html.push_str(&format!("<h2>Sparade bokmärken ({})</h2>", root_items.len()));
            for b in &root_items {
                push_row(&mut html, b);
            }
        }
        for folder in folder_names {
            let items: Vec<&profile::Bookmark> = filtered.iter().copied().filter(|b| b.folder == folder).collect();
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
            for b in &items {
                push_row(&mut html, b);
            }
        }
    }

    // Manual add bookmark card
    html.push_str(&format!(
        "<h2>Lägg till bokmärke</h2>\
         <div class=card>\
           <form method=post action=\"{BOOKMARKS}\">\
             <div class=addgrid>\
               <div><div class=muted>Adress (t.ex. https://example.com)</div><input type=text name=add_url placeholder=\"https://example.com\"></div>\
               <div><div class=muted>Titel (valfritt)</div><input type=text name=add_title placeholder=\"Min sajt\"></div>\
               <div><button>Lägg till</button></div>\
             </div>\
           </form>\
         </div>"
    ));

    html.push_str("</div>");
    Page::from_html(Url::parse(BOOKMARKS).unwrap(), &html)
}

/// The history page (`about:history`, Ctrl+H): searchable, grouped by day, with per-item delete.
pub fn history_page(visits: &profile::History, query: &str, theme: &Theme) -> Page {
    let css = theme.page_css();
    let extra = "<style>\
        .top{display:flex;align-items:center;justify-content:space-between;gap:12px;flex-wrap:wrap;margin-bottom:18px}\
        .searchform{display:flex;gap:8px;flex:1;max-width:400px}\
        .hrow{display:flex;align-items:center;gap:12px;background:var(--card);border:1px solid var(--border);border-radius:10px;padding:10px 14px;margin-bottom:6px;box-shadow:var(--shadow)}\
        .hrow .when{width:96px;flex-shrink:0;font-size:12px;color:var(--muted)}\
        .hrow .info{min-width:0;flex:1}\
        .hrow .title{display:block;font-size:14px;font-weight:500;color:var(--text);white-space:nowrap;overflow:hidden;text-overflow:ellipsis}\
        .hrow .url{font-size:12px;color:var(--muted);white-space:nowrap;overflow:hidden;text-overflow:ellipsis}\
        .hrow .del{color:var(--muted);font-size:13px;padding:4px 8px;border-radius:6px}\
        </style>";
    let q_trimmed = query.trim();
    let q_lower = q_trimmed.to_lowercase();
    let mut html = format!(
        "<!doctype html><title>Historik</title>{css}{extra}<div class=wrap>\
         <div class=top>\
           <div><h1>Historik</h1><p>Besökta sidor, senast först.</p></div>\
           <form class=searchform action=\"{HISTORY}\">\
             <input type=text name=q value=\"{qv}\" placeholder=\"Filtrera historik …\">\
             <button>Sök</button>\
           </form>\
         </div>",
        qv = attr(q_trimmed),
    );
    let recent: Vec<_> = visits
        .recent(500)
        .into_iter()
        .filter(|v| q_lower.is_empty() || v.url.to_lowercase().contains(&q_lower) || v.title.to_lowercase().contains(&q_lower))
        .collect();
    if recent.is_empty() {
        let msg = if q_trimmed.is_empty() { "Inga besökta sidor än." } else { "Inga träffar i historiken." };
        html.push_str(&format!("<div class=card><p>{msg}</p></div>"));
    } else {
        let mut current_bucket = "";
        for v in recent {
            let bucket = profile::time_bucket(v.last);
            if bucket != current_bucket {
                current_bucket = bucket;
                html.push_str(&format!("<h2>{bucket}</h2>"));
            }
            let title = if v.title.is_empty() { profile::typed_form(&v.url) } else { &v.title };
            let ago = profile::ago(v.last);
            let encoded_url = percent_encode_param(&v.url);
            html.push_str(&format!(
                "<div class=hrow>\
                   <div class=when>{ago}</div>\
                   <div class=info>\
                     <a class=title href=\"{href}\">{title}</a>\
                     <div class=url>{shown}</div>\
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
    html.push_str("</select><p>Snabbkommandon: <code>!w</code>, <code>!yt</code>, <code>!gh</code>, <code>!r</code>, <code>!ddg</code>, <code>!mdn</code>, <code>@tabs</code>, <code>@bookmarks</code>, <code>@history</code>.</p></div>");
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
         <div class=field><div class=field-title>Uppdateringskoll</div>\
         <select name=check_updates><option value=on{}>Kolla efter nya releaser på GitHub (max 1 gång/dygn)</option><option value=off{}>Avstängd</option></select></div>",
        checked(s.startup == settings::Startup::Restore),
        checked(s.startup == settings::Startup::NewTab),
        if !s.ctrl_tab_mru { " selected" } else { "" },
        if s.ctrl_tab_mru { " selected" } else { "" },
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
         <form action=\"{SETTINGS}\"><input type=hidden name=clear value=history><button class=danger>Rensa historiken</button></form>\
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
