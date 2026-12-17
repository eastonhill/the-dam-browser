//! Module scripts: resolving specifiers (relative URLs and import maps) and
//! fetching modules for the script engine's module loader.
//!
//! The engine asks for modules one at a time, as it links them; a module
//! graph would then be fetched one request after another. So before a page's
//! scripts run, [`ModuleFetcher::prefetch`] walks the graph with a pool of
//! worker threads, scanning the sources for static
//! imports and `import("literal")` calls; the loader then mostly hits the cache.

use slop_net::{Client, RequestOptions};
use slop_url::Url;
use std::collections::HashMap;
use std::sync::Arc;

/// Larger module sources are refused.
const MAX_MODULE_BYTES: usize = 8 * 1024 * 1024;
/// Modules fetched ahead of time in one go, at most.
const MAX_PREFETCH: usize = 400;

/// The `imports` and `scopes` of a page's `<script type="importmap">`.
#[derive(Default, Clone)]
pub struct ImportMap {
    /// Specifier key -> resolved address (`None` = explicitly blocked by `null`/invalid),
    /// longest key first, so the first prefix match is the most specific.
    imports: Vec<(String, Option<Url>)>,
    /// Scope prefix URL -> specifier map, longest scope prefix first.
    scopes: Vec<(String, Vec<(String, Option<Url>)>)>,
}

/// Normalize a specifier map key against `base` (HTML "normalize a specifier key").
fn normalize_specifier_key(key: &str, base: &Url) -> Option<String> {
    if key.is_empty() {
        return None;
    }
    if is_url_like(key) {
        base.join(key).ok().map(|u| u.to_string())
    } else if let Ok(u) = Url::parse(key) {
        Some(u.to_string())
    } else {
        Some(key.to_string())
    }
}

/// Resolve a URL-like or absolute URL string against `base` (rejecting bare strings).
fn parse_url_like(spec: &str, base: &Url) -> Option<Url> {
    if is_url_like(spec) {
        base.join(spec).ok()
    } else {
        Url::parse(spec).ok()
    }
}

fn parse_specifier_map(rt: &mut slop_js::Runtime, obj: &slop_js::Value, base: &Url) -> Vec<(String, Option<Url>)> {
    let mut map: HashMap<String, Option<Url>> = HashMap::new();
    for raw_key in rt.keys(obj) {
        let Some(key) = normalize_specifier_key(&raw_key, base) else { continue };
        let Ok(value) = rt.get(obj, &raw_key) else { continue };
        let resolved = value
            .as_string()
            .and_then(|s| parse_url_like(&s, base))
            .filter(|u| !key.ends_with('/') || u.to_string().ends_with('/'));
        map.insert(key, resolved);
    }
    let mut out: Vec<(String, Option<Url>)> = map.into_iter().collect();
    out.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| b.0.cmp(&a.0)));
    out
}

fn resolve_in_specifier_map(entries: &[(String, Option<Url>)], key: &str) -> Option<Result<Url, String>> {
    for (k, address) in entries {
        if k == key {
            return Some(address.clone().ok_or_else(|| format!("specifier '{key}' is blocked by import map")));
        }
        if k.ends_with('/') {
            if let Some(rest) = key.strip_prefix(k.as_str()) {
                let Some(addr) = address else {
                    return Some(Err(format!("specifier '{key}' is blocked by import map")));
                };
                let joined = match addr.join(rest) {
                    Ok(u) => u,
                    Err(_) => return Some(Err(format!("failed to resolve '{key}' via import map"))),
                };
                if !joined.to_string().starts_with(&addr.to_string()) {
                    return Some(Err(format!("specifier '{key}' backtracks above its import map prefix")));
                }
                return Some(Ok(joined));
            }
        }
    }
    None
}

impl ImportMap {
    /// Parses an import map's JSON text; addresses resolve against `base`.
    pub fn parse(json: &str, base: &Url) -> ImportMap {
        let mut rt = slop_js::Runtime::new();
        let Ok(map) = rt.json_parse(json) else { return ImportMap::default() };
        let imports = match rt.get(&map, "imports") {
            Ok(obj) => parse_specifier_map(&mut rt, &obj, base),
            Err(_) => Vec::new(),
        };
        let mut scopes = Vec::new();
        if let Ok(scopes_obj) = rt.get(&map, "scopes") {
            let mut scope_map: HashMap<String, Vec<(String, Option<Url>)>> = HashMap::new();
            for raw_scope in rt.keys(&scopes_obj) {
                let Ok(scope_url) = base.join(&raw_scope) else { continue };
                let Ok(spec_obj) = rt.get(&scopes_obj, &raw_scope) else { continue };
                let entries = parse_specifier_map(&mut rt, &spec_obj, base);
                scope_map.insert(scope_url.to_string(), entries);
            }
            scopes = scope_map.into_iter().collect();
            scopes.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| b.0.cmp(&a.0)));
        }
        ImportMap { imports, scopes }
    }

    /// The mapped address of `key` (a bare specifier or an absolute URL) for `referrer`, if any.
    fn lookup(&self, key: &str, referrer: &str) -> Option<Result<Url, String>> {
        for (scope_prefix, entries) in &self.scopes {
            if scope_prefix == referrer || (scope_prefix.ends_with('/') && referrer.starts_with(scope_prefix.as_str())) {
                if let Some(res) = resolve_in_specifier_map(entries, key) {
                    return Some(res);
                }
            }
        }
        resolve_in_specifier_map(&self.imports, key)
    }
}

/// Relative or absolute-path specifiers ("./x", "../x", "/x"), as opposed to bare ones.
fn is_url_like(spec: &str) -> bool {
    spec.starts_with("./") || spec.starts_with("../") || spec.starts_with('/')
}

/// Resolves a module specifier (HTML "resolve a module specifier"):
/// relative to `referrer`, through the import map. Bare specifiers that the
/// map does not cover are errors.
pub fn resolve(spec: &str, referrer: &str, map: &ImportMap) -> Result<Url, String> {
    let referrer_url = Url::parse(referrer).map_err(|_| format!("bad referrer {referrer}"))?;
    let as_url = if is_url_like(spec) { referrer_url.join(spec).ok() } else { Url::parse(spec).ok() };
    let key = as_url.as_ref().map(|u| u.to_string()).unwrap_or_else(|| spec.to_string());
    let referrer_str = referrer_url.to_string();
    if let Some(mapped) = map.lookup(&key, &referrer_str) {
        return mapped;
    }
    as_url.ok_or_else(|| format!("bare specifier '{spec}' is not mapped by an import map"))
}

/// Fetches modules for a page, once each.
pub struct ModuleFetcher {
    client: Arc<Client>,
    options: RequestOptions,
    map: ImportMap,
    /// Requested URL -> (final URL after redirects, source) or the error.
    cache: HashMap<String, Result<(String, String), String>>,
    /// URLs cached or being fetched in the background, shared with the
    /// background walks so that each module is fetched by one of them.
    known: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    debug: bool,
}

/// What one step of a prefetch got: a module, or a redirect to follow.
enum Step {
    Module(Result<(String, String), String>),
    Redirect(Url),
}

/// Fetches one module without following redirects, so that two URLs that
/// redirect to the same module (`/pkg/x/v2/` and `/pkg/x/~2/`) download it once.
fn fetch_step(client: &Client, options: &RequestOptions, url: &Url) -> Step {
    let manual = options.clone().with_redirect(slop_net::RedirectMode::Manual).with_destination(slop_net::Destination::Script);
    match client.get_with(url, &manual) {
        Ok(r) if matches!(r.status, 301 | 302 | 303 | 307 | 308) => {
            match r.headers.get("location").and_then(|l| url.join(l).ok()).filter(|u| matches!(u.scheme(), "http" | "https")) {
                Some(next) => Step::Redirect(next.without_fragment()),
                None => Step::Module(Err(format!("HTTP {} for {url}", r.status))),
            }
        }
        Ok(r) if !r.is_success() => Step::Module(Err(format!("HTTP {} for {url}", r.status))),
        Ok(r) if r.body.len() > MAX_MODULE_BYTES => Step::Module(Err(format!("{url} is too large"))),
        Ok(r) => {
            let mut final_url = r.url.to_string();
            if r.url.fragment().is_none() {
                if let Some(frag) = url.fragment() {
                    final_url.push('#');
                    final_url.push_str(frag);
                }
            }
            let ct = r.headers.get("content-type").unwrap_or("");
            match module_source(ct, &r.body) {
                Ok(src) => Step::Module(Ok((final_url, src))),
                Err(e) => Step::Module(Err(format!("{url}: {e}"))),
            }
        }
        Err(e) => Step::Module(Err(e.to_string())),
    }
}

/// Parse a MIME type essence (`type/subtype`) per MIME Sniffing §4.4:
/// both type and subtype must be non-empty HTTP token code points.
fn parse_mime_essence(content_type: &str) -> Option<(String, String)> {
    let is_token_byte = |b: u8| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b);
    let essence = content_type.split(';').next()?.trim_matches(|c| c == ' ' || c == '\t');
    let (ty, sub) = essence.split_once('/')?;
    if ty.is_empty() || sub.is_empty() || !ty.bytes().all(is_token_byte) || !sub.bytes().all(is_token_byte) {
        return None;
    }
    Some((ty.to_ascii_lowercase(), sub.to_ascii_lowercase()))
}

fn is_javascript_mime(ty: &str, sub: &str) -> bool {
    matches!(
        (ty, sub),
        ("application", "ecmascript" | "javascript" | "x-ecmascript" | "x-javascript")
            | (
                "text",
                "ecmascript"
                    | "javascript"
                    | "javascript1.0"
                    | "javascript1.1"
                    | "javascript1.2"
                    | "javascript1.3"
                    | "javascript1.4"
                    | "javascript1.5"
                    | "jscript"
                    | "livescript"
                    | "x-ecmascript"
                    | "x-javascript"
            )
    )
}

fn is_json_mime(ty: &str, sub: &str) -> bool {
    (ty == "application" && sub == "json") || (ty == "text" && sub == "json") || sub.ends_with("+json")
}

fn js_string_literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((triple >> 6) & 0x3F) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(triple & 0x3F) as usize] as char } else { '=' });
    }
    out
}

/// Synthesizes an ES module wrapper for a WebAssembly module response
/// (WebAssembly ESM Integration + TC39 Source Phase Imports).
fn wasm_module_source(bytes: &[u8]) -> String {
    use slop_wasm::{ExternKind, HeapType, ImportDesc, Module, ValType};
    let b64 = encode_base64(bytes);
    let header = format!("/*__SLOP_WASM_SOURCE__:{b64}*/\n");
    let m = match Module::new(bytes) {
        Ok(m) => m,
        Err(e) => {
            return format!("{header}throw new WebAssembly.CompileError({});\n", js_string_literal(&e.to_string()));
        }
    };
    // Reserved `wasm:` and `wasm-js:` names fail linking with LinkError.
    for exp in &m.exports {
        if exp.name.starts_with("wasm:") || exp.name.starts_with("wasm-js:") {
            return format!(
                "{header}throw new WebAssembly.LinkError({});\n",
                js_string_literal(&format!("Reserved WebAssembly export name '{}'", exp.name))
            );
        }
    }
    for imp in &m.imports {
        if imp.name.starts_with("wasm:") || imp.name.starts_with("wasm-js:") {
            return format!(
                "{header}throw new WebAssembly.LinkError({});\n",
                js_string_literal(&format!("Reserved WebAssembly import name '{}'", imp.name))
            );
        }
        if imp.module.starts_with("wasm-js:")
            || (imp.module.starts_with("wasm:") && imp.module != "wasm:js-string" && imp.module != "wasm:js/string-constants")
        {
            return format!(
                "{header}throw new WebAssembly.LinkError({});\n",
                js_string_literal(&format!("Reserved WebAssembly import module '{}'", imp.module))
            );
        }
    }

    let mut out = header;
    let mut mod_specs: Vec<&str> = Vec::new();
    let mut ext_imports: Vec<(usize, &str, &str)> = Vec::new();
    for imp in &m.imports {
        if imp.module == "wasm:js-string" {
            continue;
        }
        if imp.module == "wasm:js/string-constants" {
            if let ImportDesc::Global(g) = imp.desc {
                if !g.mutable && matches!(g.ty, ValType::ExternRef | ValType::Ref { nullable: false, heap: HeapType::Extern }) {
                    continue;
                }
            }
        }
        let mod_idx = match mod_specs.iter().position(|&s| s == imp.module.as_str()) {
            Some(i) => i,
            None => {
                let i = mod_specs.len();
                mod_specs.push(imp.module.as_str());
                i
            }
        };
        ext_imports.push((mod_idx, imp.module.as_str(), imp.name.as_str()));
    }

    // Namespace imports (for Wasm-to-Wasm shared mutable/v128 globals).
    for (k, spec) in mod_specs.iter().enumerate() {
        out.push_str(&format!("import * as __m{k} from {};\n", js_string_literal(spec)));
    }
    // Named imports (enforces ES module link-time ResolveExport + ambiguity checks).
    for (j, (_, spec, name)) in ext_imports.iter().enumerate() {
        out.push_str(&format!("import {{ {} as __i{j} }} from {};\n", js_string_literal(name), js_string_literal(spec)));
    }

    // Export bindings.
    if !m.exports.is_empty() {
        out.push_str("let ");
        for idx in 0..m.exports.len() {
            if idx > 0 {
                out.push_str(", ");
            }
            out.push_str(&format!("__e{idx}"));
        }
        out.push_str(";\nexport { ");
        for (idx, exp) in m.exports.iter().enumerate() {
            if idx > 0 {
                out.push_str(", ");
            }
            out.push_str(&format!("__e{idx} as {}", js_string_literal(&exp.name)));
        }
        out.push_str(" };\n");
    }

    // Instantiation & export binding at evaluation time.
    out.push_str("const __w = WebAssembly[Symbol.for(\"slop.wasm.esm\")];\n");
    out.push_str(&format!("const __mod = __w.m(import.meta.url, {});\n", js_string_literal(&b64)));
    out.push_str("const __imp = Object.create(null);\n");
    for spec in &mod_specs {
        out.push_str(&format!("__imp[{}] = Object.create(null);\n", js_string_literal(spec)));
    }
    for (j, (mod_idx, spec, name)) in ext_imports.iter().enumerate() {
        let spec_lit = js_string_literal(spec);
        let name_lit = js_string_literal(name);
        out.push_str(&format!("__imp[{spec_lit}][{name_lit}] = __w.v(__m{mod_idx}, {name_lit}, () => __i{j});\n"));
    }
    out.push_str("const __inst = new WebAssembly.Instance(__mod, __imp);\n");
    out.push_str("__w.r(import.meta.url, __inst);\n");
    if !m.exports.is_empty() {
        out.push_str("const __exp = __inst.exports;\n");
        for (idx, exp) in m.exports.iter().enumerate() {
            let name_lit = js_string_literal(&exp.name);
            if exp.kind == ExternKind::Global {
                if let Some(gt) = m.globals.get(exp.index as usize).copied() {
                    let unrep = matches!(
                        gt.ty,
                        ValType::V128 | ValType::ExnRef | ValType::GcRef(0x74) | ValType::Ref { heap: HeapType::Exn | HeapType::NoExn, .. }
                    );
                    if unrep {
                        // Leave `__e{idx}` uninitialized (TDZ -> ReferenceError).
                    } else if gt.mutable {
                        out.push_str(&format!("__w.g(import.meta.url, {name_lit}, __exp[{name_lit}]);\n"));
                    } else {
                        out.push_str(&format!("__e{idx} = __exp[{name_lit}].value;\n"));
                    }
                }
            } else {
                out.push_str(&format!("__e{idx} = __exp[{name_lit}];\n"));
            }
        }
    }
    out
}

/// The source of the module a response is: a script as it is, JSON as a
/// module whose default export is the parsed value, a style sheet as
/// one whose default export is a `CSSStyleSheet` (HTML 8.1.3.9), and
/// WebAssembly (`application/wasm`) as a synthesized ESM module.
fn module_source(content_type: &str, body: &[u8]) -> Result<String, String> {
    let Some((ty, sub)) = parse_mime_essence(content_type) else {
        return Err(format!("invalid module MIME type {content_type:?}"));
    };
    if ty == "application" && sub == "wasm" {
        return Ok(wasm_module_source(body));
    }
    // HTML §8.1.6.3 / Encoding Standard "UTF-8 decode": text module scripts
    // are always decoded as UTF-8, stripping at most one UTF-8 BOM and
    // never sniffing UTF-16 BOMs.
    let bytes = body.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(body);
    let text = String::from_utf8_lossy(bytes).into_owned();
    if is_json_mime(&ty, &sub) {
        Ok(format!("export default JSON.parse({});", js_string_literal(&text)))
    } else if ty == "text" && sub == "css" {
        Ok(format!("const sheet = new CSSStyleSheet(); sheet.replaceSync({}); export default sheet;", js_string_literal(&text)))
    } else if is_javascript_mime(&ty, &sub) {
        Ok(text)
    } else {
        Err(format!("unsupported module MIME type {ty}/{sub}"))
    }
}

impl ModuleFetcher {
    pub fn new(client: Arc<Client>, options: RequestOptions, map: ImportMap) -> ModuleFetcher {
        ModuleFetcher { client, options, map, cache: HashMap::new(), known: Arc::default(), debug: std::env::var_os("SLOP_DEBUG_JS").is_some() }
    }

    /// The page's import map.
    pub fn import_map(&self) -> ImportMap {
        self.map.clone()
    }

    /// The engine's module loader: `(specifier, referrer) -> (url, source)`.
    pub fn load(&mut self, spec: &str, referrer: &str) -> Result<(String, String), String> {
        let url = resolve(spec, referrer, &self.map)?;
        let key = url.to_string();
        if let Some(r) = self.cache.get(&key) {
            return r.clone();
        }
        // Not seen ahead of time (say `import(variable)`): fetch it together
        // with the modules it imports, which the engine will ask for next.
        let errors = self.prefetch_inner(vec![url], &[]);
        let r = self
            .cache
            .get(&key)
            .cloned()
            .unwrap_or_else(|| Err(errors.get(&key).cloned().unwrap_or_else(|| format!("{key} was not fetched"))));
        if self.debug {
            eprintln!("[js] module {key}: {}", if r.is_ok() { "fetched late" } else { "failed" });
        }
        r
    }

    /// Fetches the module graphs reachable from `roots` (module URLs) and
    /// from the imports in `inline` scripts ((source, base URL, is module)),
    /// in parallel: worker threads take URLs from a queue, and each fetched
    /// module's imports join the queue at once, without waiting for the
    /// other modules at its depth. The `import()`s of the inline scripts
    /// count (that is how pages start their apps), those of modules do not:
    /// they are lazily loaded parts, fetched if and when needed.
    pub fn prefetch(&mut self, roots: Vec<Url>, inline: &[(String, Url, bool)]) {
        let _ = self.prefetch_inner(roots, inline);
    }

    fn prefetch_inner(&mut self, roots: Vec<Url>, inline: &[(String, Url, bool)]) -> HashMap<String, String> {
        let mut start = Vec::new();
        for u in roots {
            start.push(u);
        }
        for (source, base, is_module) in inline {
            start.extend(imports_of(&self.map, source, &base.to_string(), *is_module, true));
        }
        let cache = &self.cache;
        let walked = walk(&self.client, &self.options, &self.map, start, &|key: &str| !cache.contains_key(key));
        self.absorb(walked)
    }

    /// Takes in what a walk fetched: its modules, and the URLs that
    /// redirect to them. Modules already here are kept. Failed fetches are
    /// NOT cached (HTML module map spec: failed network/HTTP/MIME fetches do
    /// not poison future `import()`s), and are returned for current waiters.
    fn absorb(&mut self, walked: Walked) -> HashMap<String, String> {
        let known = self.known.clone();
        let mut known = known.lock().unwrap_or_else(|e| e.into_inner());
        let mut errors = HashMap::new();
        for (url, r) in walked.done {
            match r {
                Ok(ok) => {
                    known.insert(url.clone());
                    self.cache.entry(url).or_insert(Ok(ok));
                }
                Err(msg) => {
                    known.remove(&url);
                    errors.insert(url, msg);
                }
            }
        }
        for (from, mut to) in walked.redirects.iter().map(|(f, t)| (f.clone(), t.clone())) {
            let mut hops = 0;
            while let (None, Some(next)) = (self.cache.get(&to), walked.redirects.get(&to)) {
                hops += 1;
                if hops > 10 {
                    break;
                }
                to = next.clone();
            }
            if let Some(r) = self.cache.get(&to).cloned() {
                known.insert(from.clone());
                self.cache.entry(from).or_insert(r);
            } else {
                known.remove(&from);
                let msg = errors
                    .get(&to)
                    .cloned()
                    .unwrap_or_else(|| format!("{from} redirects to {to}, which was not fetched"));
                errors.insert(from, msg);
            }
        }
        // What the walk took on and did not get to (its budget ran out).
        for url in walked.claimed {
            if !self.cache.contains_key(&url) {
                known.remove(&url);
                errors.entry(url).or_insert_with(|| "not fetched".into());
            }
        }
        errors
    }

    /// The module at `url`, if it has been fetched.
    pub fn cached(&self, url: &str) -> Option<Result<(String, String), String>> {
        self.cache.get(url).cloned()
    }

    /// Starts fetching the graph of `url` in the background, unless it is
    /// here or on its way already. Returns whether a fetch was started;
    /// `done` gets what it fetched, for [`ModuleFetcher::take_in`].
    pub fn fetch_in_background(&mut self, url: &Url, done: &Arc<std::sync::Mutex<Vec<Walked>>>) -> std::io::Result<bool> {
        let key = url.to_string();
        if self.cache.contains_key(&key) || !self.known.lock().unwrap_or_else(|e| e.into_inner()).insert(key) {
            return Ok(false);
        }
        let (client, options, map, known, done) = (self.client.clone(), self.options.clone(), self.map.clone(), self.known.clone(), done.clone());
        let url = url.clone();
        std::thread::Builder::new().name("module fetch".into()).spawn(move || {
            // The root is claimed by the caller; the walk claims the rest
            // itself, and leaves out what another walk has claimed.
            let root = url.to_string();
            let walked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                walk(&client, &options, &map, vec![url], &|key: &str| key == root || known.lock().unwrap_or_else(|e| e.into_inner()).insert(key.to_string()))
            }))
            .unwrap_or_else(|_| Walked { done: vec![(root.clone(), Err("module fetch panicked".into()))], redirects: HashMap::new(), claimed: vec![root.clone()] });
            done.lock().unwrap_or_else(|e| e.into_inner()).push(walked);
        })?;
        Ok(true)
    }

    /// Takes in a background walk's modules (see [`ModuleFetcher::fetch_in_background`]).
    /// Returns any ephemeral fetch errors from this walk so current waiters can reject.
    pub fn take_in(&mut self, walked: Walked) -> HashMap<String, String> {
        self.absorb(walked)
    }

    /// Is `url` here or on its way?
    pub fn is_known(&self, url: &str) -> bool {
        self.cache.contains_key(url) || self.known.lock().unwrap_or_else(|e| e.into_inner()).contains(url)
    }

}

/// Resolved URLs of the modules a source imports, and with `dynamic`
/// those it loads with `import("literal")` (unresolvable ones are skipped).
fn imports_of(map: &ImportMap, source: &str, base: &str, is_module: bool, dynamic: bool) -> Vec<Url> {
    let Some((statics, lazy)) = slop_js::scan_imports(source, is_module) else { return Vec::new() };
    let lazy = if dynamic { lazy } else { Vec::new() };
    statics.iter().chain(&lazy).filter_map(|s| resolve(s, base, map).ok()).collect()
}

/// What a walk of module graphs fetched.
pub struct Walked {
    /// Requested URL -> (final URL, source) or the error.
    done: Vec<(String, Result<(String, String), String>)>,
    /// Requested URL -> the URL it redirects to.
    redirects: HashMap<String, String>,
    /// The URLs it took on.
    claimed: Vec<String>,
}

/// Fetches the module graphs reachable from `roots` with a pool of
/// threads. `take(url)` says whether a URL is still to be fetched by this
/// walk (not cached, not fetched by another).
fn walk(client: &Client, options: &RequestOptions, map: &ImportMap, roots: Vec<Url>, take: &(dyn Fn(&str) -> bool + Sync)) -> Walked {
    use std::sync::{Condvar, Mutex};
    struct Work {
        queue: std::collections::VecDeque<Url>,
        seen: std::collections::HashSet<String>,
        busy: usize,
        budget: usize,
        done: Vec<(String, Result<(String, String), String>)>,
        redirects: HashMap<String, String>,
        claimed: Vec<String>,
    }
    let offer = |w: &mut Work, u: Url| {
        let key = u.to_string();
        if w.budget > 0 && !w.seen.contains(&key) && take(&key) {
            w.seen.insert(key.clone());
            w.claimed.push(key);
            w.budget -= 1;
            w.queue.push_back(u);
        }
    };
    let mut work = Work { queue: Default::default(), seen: Default::default(), busy: 0, budget: MAX_PREFETCH, done: Vec::new(), redirects: HashMap::new(), claimed: Vec::new() };
    for u in roots {
        offer(&mut work, u);
    }
    if work.queue.is_empty() {
        return Walked { done: work.done, redirects: work.redirects, claimed: work.claimed };
    }
    let threads = crate::FETCH_THREADS.min(work.queue.len().max(2));
    let shared = (Mutex::new(work), Condvar::new());
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                let (lock, wake) = &shared;
                loop {
                    let url = {
                        let mut w = lock.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if let Some(u) = w.queue.pop_front() {
                                w.busy += 1;
                                break Some(u);
                            }
                            if w.busy == 0 {
                                break None;
                            }
                            w = wake.wait(w).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    let Some(url) = url else {
                        wake.notify_all();
                        return;
                    };
                    // Ensure `busy` is always decremented even if fetching/parsing panics,
                    // so sibling workers in `thread::scope` never deadlock waiting on it.
                    struct BusyGuard<'a, T> {
                        lock: &'a Mutex<T>,
                        wake: &'a Condvar,
                        armed: bool,
                        dec: fn(&mut T),
                    }
                    impl<T> Drop for BusyGuard<'_, T> {
                        fn drop(&mut self) {
                            if self.armed {
                                let mut w = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                                (self.dec)(&mut w);
                                self.wake.notify_all();
                            }
                        }
                    }
                    let mut guard = BusyGuard { lock, wake, armed: true, dec: |w: &mut Work| w.busy = w.busy.saturating_sub(1) };
                    let (r, imports) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match fetch_step(client, options, &url) {
                        Step::Module(r) => {
                            let imports = match &r {
                                Ok((final_url, source)) => imports_of(map, source, final_url, true, false),
                                Err(_) => Vec::new(),
                            };
                            (Some(r), imports)
                        }
                        Step::Redirect(next) => (None, vec![next]),
                    }))
                    .unwrap_or_else(|_| (Some(Err("module prefetch panicked".into())), Vec::new()));
                    let mut w = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if r.is_none() {
                        let to = imports[0].to_string();
                        w.redirects.insert(url.to_string(), to);
                    }
                    for u in imports {
                        offer(&mut w, u);
                    }
                    w.busy = w.busy.saturating_sub(1);
                    guard.armed = false;
                    if let Some(r) = r {
                        w.done.push((url.to_string(), r));
                    }
                    wake.notify_all();
                }
            });
        }
    });
    let work = shared.0.into_inner().unwrap_or_else(|e| e.into_inner());
    Walked { done: work.done, redirects: work.redirects, claimed: work.claimed }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_and_css_responses_become_modules() {
        assert_eq!(module_source("text/javascript", b"export {}").unwrap(), "export {}");
        assert_eq!(
            module_source("application/json; charset=utf-8", b"{\"a\": \"b\\n\"}\n").unwrap(),
            "export default JSON.parse(\"{\\\"a\\\": \\\"b\\\\n\\\"}\\n\");"
        );
        assert_eq!(
            module_source("text/json; foo=bar", b"{\"x\":1}").unwrap(),
            "export default JSON.parse(\"{\\\"x\\\":1}\");"
        );
        assert!(module_source("image/svg+json", b"{}").is_ok());
        assert!(module_source("text/css", b"a { color: red }").unwrap().contains("sheet.replaceSync(\"a { color: red }\")"));
        assert!(module_source("application/json+protobuf", b"{}").is_err());
        assert!(module_source("text/x-json", b"{}").is_err());
        assert!(module_source("applic ation/vnd.api+json", b"{}").is_err());
        assert!(module_source("text/plain", b"export {}").is_err());
    }

    #[test]
    fn wasm_responses_become_esm_modules() {
        // Minimal valid Wasm module (magic + version 1).
        let minimal = b"\x00asm\x01\x00\x00\x00";
        let src = module_source("application/wasm", minimal).unwrap();
        assert!(src.starts_with("/*__SLOP_WASM_SOURCE__:AGFzbQEAAAA=*/\n"));
        assert!(src.contains("new WebAssembly.Instance(__mod, __imp)"));
        // Invalid bytecode synthesizes a CompileError throw (not a fetch error).
        let bad = module_source("application/wasm", b"\x00asm\xFF\xFF").unwrap();
        assert!(bad.starts_with("/*__SLOP_WASM_SOURCE__:"));
        assert!(bad.contains("throw new WebAssembly.CompileError("));
    }

    #[test]
    fn import_map_scopes_and_null() {
        let base = Url::parse("https://example.test/app/index.html").unwrap();
        let map = ImportMap::parse(
            r#"{
              "imports": { "a": "/top/a.js", "blocked": null, "bad": "bare/target" },
              "scopes": {
                "/app/sub/": { "a": "/scoped/a.js" }
              }
            }"#,
            &base,
        );
        assert_eq!(resolve("a", "https://example.test/app/main.js", &map).unwrap().to_string(), "https://example.test/top/a.js");
        assert_eq!(resolve("a", "https://example.test/app/sub/main.js", &map).unwrap().to_string(), "https://example.test/scoped/a.js");
        assert!(resolve("blocked", "https://example.test/app/main.js", &map).is_err());
        assert!(resolve("bad", "https://example.test/app/main.js", &map).is_err());
    }

    #[test]
    fn specifiers_resolve_against_the_referrer_and_the_import_map() {
        let base = Url::parse("https://example.test/app/index.html").unwrap();
        let map = ImportMap::parse(r#"{"imports": {"lit": "/vendor/lit.js", "lit/": "/vendor/lit/", "https://cdn.test/x.js": "./local-x.js"}}"#, &base);
        let r = |s: &str| resolve(s, "https://example.test/app/js/main.js", &map).map(|u| u.to_string());
        assert_eq!(r("./a.js").unwrap(), "https://example.test/app/js/a.js");
        assert_eq!(r("../b.js").unwrap(), "https://example.test/app/b.js");
        assert_eq!(r("/c.js").unwrap(), "https://example.test/c.js");
        assert_eq!(r("https://other.test/d.js").unwrap(), "https://other.test/d.js");
        assert_eq!(r("lit").unwrap(), "https://example.test/vendor/lit.js");
        assert_eq!(r("lit/directives/x.js").unwrap(), "https://example.test/vendor/lit/directives/x.js");
        assert_eq!(r("https://cdn.test/x.js").unwrap(), "https://example.test/app/local-x.js");
        assert!(r("react").is_err());
    }

    #[test]
    fn urls_that_redirect_to_one_module_fetch_it_once() {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let served = Arc::new(AtomicUsize::new(0));
        let count = served.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = request.split_whitespace().nth(1).unwrap_or("").to_string();
                let reply = |status: &str, headers: &str, body: &str| {
                    format!("HTTP/1.1 {status}\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
                };
                let response = match path.as_str() {
                    "/v2/m.js" | "/~2/m.js" => reply("302 Found", "location: /2.1.0/m.js\r\n", ""),
                    "/2.1.0/m.js" => {
                        count.fetch_add(1, Ordering::SeqCst);
                        reply("200 OK", "content-type: text/javascript\r\ncache-control: no-store\r\n", "import './dep.js'; export const x = 1;")
                    }
                    "/2.1.0/dep.js" => reply("200 OK", "content-type: text/javascript\r\n", ""),
                    _ => reply("404 Not Found", "", ""),
                };
                let _ = stream.write_all(response.as_bytes());
            }
        });
        let base = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
        let mut fetcher = ModuleFetcher::new(Arc::new(Client::new()), RequestOptions::default(), ImportMap::default());
        fetcher.prefetch(vec![base.join("/v2/m.js").unwrap(), base.join("/~2/m.js").unwrap()], &[]);
        assert_eq!(served.load(Ordering::SeqCst), 1);
        let page = base.to_string();
        for spec in ["/v2/m.js", "/~2/m.js"] {
            let (url, source) = fetcher.load(spec, &page).unwrap();
            assert_eq!((url.as_str(), source.contains("export")), (format!("{base}2.1.0/m.js").as_str(), true));
        }
        assert!(fetcher.load("/2.1.0/dep.js", &page).is_ok());
        assert_eq!(served.load(Ordering::SeqCst), 1);
    }
}
