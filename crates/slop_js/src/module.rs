//! ES modules (§16.2): loading a module graph through the host's loader,
//! linking imports to the exporters' variables, and evaluating modules once
//! each, in post-order, with cycles and top-level `await`.
//!
//! Every module's top-level bindings live in one environment created when
//! the module is loaded. An import is compiled to `GetImport`, which reads a
//! slot of the *exporting* module's environment through the importer's link
//! table: imports are live and read-only, also across cycles. Function
//! declarations are instantiated at link time, before any module runs, as
//! the spec requires.
//!
//! Evaluation runs a precomputed post-order list of modules (a "run"). A
//! module whose body awaits at the top level suspends the run, which resumes
//! from a promise reaction when the body's promise settles; other runs that
//! reach such a module wait for it the same way. This is the spec's
//! algorithm simplified: asynchronous siblings run one after the other
//! rather than concurrently.

use crate::ast::{ImportPhase, ModuleInfo};
use crate::bytecode::Source;
use crate::compiler::{self, ModuleCode};
use crate::heap::*;
use crate::interner::{atoms, sym};
use crate::interp::{Job, Runtime};
use crate::parser;
use crate::value::{Atom, JsStr, ObjId, PropKey, PropertyKey, Value};
use std::collections::HashMap;
use std::rc::Rc;

/// The host's module loader: `(specifier, referrer URL) -> (resolved URL, source text)`.
pub type ModuleLoader = Box<dyn FnMut(&str, &str) -> Result<(String, String), String>>;

/// Told `(specifier, referrer)` pairs the engine will soon ask the loader
/// for, so the host can fetch them together (see [`Runtime::set_module_prefetcher`]).
pub type ModulePrefetcher = Box<dyn FnMut(&[(String, String)])>;

/// The host's module specifier resolution without loading, for
/// `import.meta.resolve`: `(specifier, referrer URL) -> resolved URL`.
pub type ModuleResolver = Rc<dyn Fn(&str, &str) -> Result<String, String>>;

/// Compiles a module's source representation for TC39 Source Phase Imports
/// (`import source` / `import.source()`): given `(rt, url, source_header)`,
/// returns `Ok(Some(val))` for modules with a source representation (e.g. a
/// `WebAssembly.Module`), `Ok(None)` for modules without one (causing
/// `SyntaxError`), or `Err(val)` to throw a specific error (e.g. `CompileError`).
pub type ModuleSourceCompiler = Rc<dyn Fn(&mut Runtime, &str, &str) -> Result<Option<Value>, Value>>;

/// Resolution without a host resolver: an absolute URL as it is, else a
/// relative one (`/`, `./`, `../`) against the referrer. Bare specifiers fail.
pub(crate) fn resolve_plain(spec: &str, referrer: &str) -> Result<String, String> {
    let has_scheme = spec.split_once(':').is_some_and(|(s, _)| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c)));
    if has_scheme {
        return Ok(spec.to_string());
    }
    if !(spec.starts_with('/') || spec.starts_with("./") || spec.starts_with("../")) {
        return Err(format!("'{spec}' is a bare specifier, and no import map resolves it"));
    }
    // scheme://host and the referrer's directory.
    let (origin, path) = match referrer.find("://").map(|i| i + 3) {
        Some(i) => match referrer[i..].find('/') {
            Some(j) => (&referrer[..i + j], &referrer[i + j..]),
            None => (referrer, "/"),
        },
        None => ("", referrer),
    };
    let path = path.split(['?', '#']).next().unwrap_or("");
    let mut parts: Vec<&str> = if spec.starts_with('/') { Vec::new() } else { path.split('/').collect() };
    if !spec.starts_with('/') {
        parts.pop(); // the referrer's file name
    }
    for seg in spec.split('/') {
        match seg {
            "." => {}
            ".." => {
                if parts.len() > 1 {
                    parts.pop();
                }
            }
            s => parts.push(s),
        }
    }
    let joined = parts.join("/");
    Ok(format!("{origin}{}{joined}", if joined.starts_with('/') { "" } else { "/" }))
}

/// The module specifiers `source` refers to, for a host that wants to fetch
/// a module graph ahead of running it: static imports and re-exports (module
/// code only), and `import()` calls with a string literal. `None` if the
/// source does not parse.
pub fn scan_imports(source: &str, is_module: bool) -> Option<(Vec<String>, Vec<String>)> {
    let units: Vec<u16> = source.encode_utf16().collect();
    let mut interner = crate::interner::Interner::new();
    let prog = if is_module { parser::parse_module(&units, &mut interner) } else { parser::parse_program(&units, &mut interner, &parser::ParseOptions::default()) }.ok()?;
    let statics = prog.module.map(|m| m.requests.iter().map(|r| r.to_rust_string()).collect()).unwrap_or_default();
    let dynamic = prog.dynamic_imports.iter().map(|r| r.to_rust_string()).collect();
    Some((statics, dynamic))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Status {
    /// Parsed; its dependencies are being loaded (the spec's "new": it
    /// becomes unlinked once a whole graph containing it has loaded).
    Loading,
    Unlinked,
    Linking,
    Linked,
    /// The body is running (on the Rust stack, or a module in a cycle).
    Evaluating,
    /// The body awaits at the top level; see `ModuleRecord::pending`.
    EvaluatingAsync,
    Evaluated,
    /// Loading, linking or evaluation failed; see `ModuleRecord::error`.
    Failed,
}

/// What an import resolved to.
#[derive(Clone, Copy)]
pub(crate) enum Link {
    /// Not linked yet.
    None,
    /// Slot `slot` of an environment; `checked`: lexical (TDZ before initialisation).
    Binding { env: EnvId, slot: u16, checked: bool, module: u32 },
    /// A whole module namespace (`import * as`, `export * as`).
    Namespace(usize),
    /// A module's source representation (`import source`).
    Source(usize),
}

/// Host data attached to a module namespace object so the host can identify it.
struct ModuleNamespaceId(usize);

pub(crate) struct ModuleRecord {
    pub url: String,
    pub realm: u16,
    pub status: Status,
    pub env: EnvId,
    pub info: ModuleInfo,
    pub code: ModuleCode,
    /// Module ids, one per entry of `info.requests`.
    pub deps: Vec<usize>,
    /// One per entry of `info.imports`.
    pub links: Vec<Link>,
    pub namespace: Option<ObjId>,
    pub meta: Option<ObjId>,
    pub error: Option<Value>,
    /// Promise of a body suspended in a top-level `await`.
    pub pending: Option<ObjId>,
    /// Root module of the strongly-connected evaluation cycle containing this
    /// module (§16.2.1.5.3 `[[CycleRoot]]`).
    pub cycle_root: Option<usize>,
    /// Optional first-line source marker (e.g. `/*__SLOP_WASM_SOURCE__:...*/`).
    pub source_tag: Option<String>,
    /// Cached source representation (e.g. `WebAssembly.Module`), made on first use.
    pub source_val: Option<Value>,
    /// Optional live getter functions for exported bindings (keyed by env slot),
    /// used for WebAssembly ESM mutable global exports.
    pub export_getters: HashMap<u16, Value>,
}

/// An evaluation in progress: modules to run in order, and the promise to
/// settle with the root's namespace once all have run.
pub(crate) struct ModuleRun {
    list: Vec<usize>,
    /// Modules in `list` that are `EvaluatingAsync` and already have a
    /// reaction attached for this run.
    waiting: Vec<usize>,
    root: usize,
    pub promise: ObjId,
}

/// The module system's state in a runtime.
#[derive(Default)]
pub(crate) struct Modules {
    pub records: Vec<ModuleRecord>,
    /// (realm, resolved URL) -> module.
    by_url: HashMap<(u16, String), usize>,
    /// (realm, referrer, specifier) -> module, so the loader is asked once per pair per realm.
    resolved: HashMap<(u16, String, String), usize>,
    pub loader: Option<ModuleLoader>,
    pub requester: Option<ModuleRequester>,
    /// Requests the requester has not answered yet, by id.
    pub requests: HashMap<u64, LoadRequest>,
    /// (realm, referrer, specifier) -> the request under way for it.
    in_flight: HashMap<(u16, String, String), u64>,
    next_request: u64,
    /// (realm, URL) -> the error to rethrow of a module that does not parse
    /// or imports a specifier that does not resolve.
    errored: HashMap<(u16, String), Value>,
    pub graphs: Vec<Option<GraphLoad>>,
    pub prefetcher: Option<ModulePrefetcher>,
    pub resolver: Option<ModuleResolver>,
    pub source_compiler: Option<ModuleSourceCompiler>,
    pub runs: Vec<Option<ModuleRun>>,
}

/// What `ResolveExport` found.
#[derive(Clone, Copy, PartialEq)]
enum Resolution {
    Binding(usize, Atom),
    Namespace(usize),
    Source(usize),
    Ambiguous,
}

/// The namespace object's view of a module's exports: resolved once, when
/// the namespace is made (the module graph is static after loading).
struct NamespaceHooks {
    /// Export name and binding, in code unit order of the names.
    entries: Vec<(Atom, Link)>,
    index: HashMap<Atom, usize>,
}

impl NamespaceHooks {
    fn find(&self, rt: &Runtime, key: &PropertyKey) -> Option<(Atom, Link)> {
        let a = match key {
            PropertyKey::String(s) => rt.interner.lookup(s)?,
            PropertyKey::Index(i) => rt.interner.lookup(&JsStr::new(&i.to_string()))?,
            PropertyKey::Symbol(_) => return None,
        };
        self.index.get(&a).map(|&i| self.entries[i])
    }
}

impl HostHooks for NamespaceHooks {
    fn get(&self, rt: &mut Runtime, _this: &Value, key: &PropertyKey) -> Result<Option<Value>, Value> {
        match self.find(rt, key) {
            Some((name, link)) => rt.link_value(link, name).map(Some),
            None => Ok(None),
        }
    }
    // §10.4.6.9: Module Namespace Exotic Object [[Set]] unconditionally returns false.
    fn reject_all_sets(&self) -> bool {
        true
    }
    fn has(&self, rt: &mut Runtime, _this: &Value, key: &PropertyKey) -> bool {
        self.find(rt, key).is_some()
    }
    fn delete(&self, rt: &mut Runtime, _this: &Value, key: &PropertyKey) -> Option<bool> {
        self.find(rt, key).map(|_| false)
    }
    fn own_keys(&self, rt: &mut Runtime, _this: &Value) -> Vec<PropertyKey> {
        self.entries.iter().map(|(n, _)| PropertyKey::String(rt.interner.get(*n).clone())).collect()
    }
    fn configurable(&self) -> bool {
        false
    }
}

/// Continues a module run after an awaited module body fulfilled.
fn run_resumed(rt: &mut Runtime, captured: &Value, _args: &[Value]) -> Result<Value, Value> {
    if let Some(o) = captured.as_object() {
        let id = rt.get_o(o, PropKey::Index(0))?.as_number();
        let m = rt.get_o(o, PropKey::Index(1))?.as_number();
        if let (Some(id), Some(m)) = (id, m) {
            rt.resume_run(id as usize, m as usize, None);
        }
    }
    Ok(Value::Undefined)
}

/// Continues (fails) a module run after an awaited module body rejected.
fn run_rejected(rt: &mut Runtime, captured: &Value, args: &[Value]) -> Result<Value, Value> {
    if let Some(o) = captured.as_object() {
        let id = rt.get_o(o, PropKey::Index(0))?.as_number();
        let m = rt.get_o(o, PropKey::Index(1))?.as_number();
        if let (Some(id), Some(m)) = (id, m) {
            rt.resume_run(id as usize, m as usize, Some(args.first().cloned().unwrap_or(Value::Undefined)));
        }
    }
    Ok(Value::Undefined)
}

/// The job behind `import()`: captured is `[promise, specifier, referrer, realm]`.
/// It starts loading the graph and returns; the promise settles once the
/// host has delivered every module of it (§16.2.1.5.1 LoadRequestedModules,
/// HTML "HostLoadImportedModule").
fn dynamic_import_job(rt: &mut Runtime, captured: &Value, _args: &[Value]) -> Result<Value, Value> {
    let Some(o) = captured.as_object() else { return Ok(Value::Undefined) };
    let promise = rt.get_o(o, PropKey::Index(0))?.as_object();
    let spec = rt.get_o(o, PropKey::Index(1))?;
    let referrer = rt.get_o(o, PropKey::Index(2))?;
    let target_realm = rt.get_o(o, PropKey::Index(3))?.as_number().map(|n| n as u16);
    let (Some(promise), Value::String(spec), Value::String(referrer)) = (promise, spec, referrer) else { return Ok(Value::Undefined) };
    let prev = rt.realm;
    if let Some(r) = target_realm.filter(|&r| (r as usize) < rt.realms.len()) {
        rt.switch_realm(r);
    }
    let (spec, referrer) = (spec.to_rust_string(), referrer.to_rust_string());
    if rt.modules.requester.is_none() {
        rt.prefetch_queued_imports(&spec, &referrer);
    }
    let g = rt.new_graph(Goal::Import(promise), false);
    rt.graph_request(g, &referrer, &spec, true, false);
    rt.switch_realm(prev);
    Ok(Value::Undefined)
}

/// The job behind `import.source()`: captured is `[promise, specifier, referrer, realm]`.
/// Loads the target module in source phase only (without loading its dependencies
/// or evaluating it) and resolves the promise with its source representation.
fn dynamic_import_source_job(rt: &mut Runtime, captured: &Value, _args: &[Value]) -> Result<Value, Value> {
    let Some(o) = captured.as_object() else { return Ok(Value::Undefined) };
    let promise = rt.get_o(o, PropKey::Index(0))?.as_object();
    let spec = rt.get_o(o, PropKey::Index(1))?;
    let referrer = rt.get_o(o, PropKey::Index(2))?;
    let target_realm = rt.get_o(o, PropKey::Index(3))?.as_number().map(|n| n as u16);
    let (Some(promise), Value::String(spec), Value::String(referrer)) = (promise, spec, referrer) else { return Ok(Value::Undefined) };
    let prev = rt.realm;
    if let Some(r) = target_realm.filter(|&r| (r as usize) < rt.realms.len()) {
        rt.switch_realm(r);
    }
    let (spec, referrer) = (spec.to_rust_string(), referrer.to_rust_string());
    if rt.modules.requester.is_none() {
        rt.prefetch_queued_imports(&spec, &referrer);
    }
    let g = rt.new_graph(Goal::ImportSource(promise), false);
    rt.graph_request(g, &referrer, &spec, true, true);
    rt.switch_realm(prev);
    Ok(Value::Undefined)
}

/// The host's asynchronous loader: `(request id, specifier, referrer URL)`.
/// It answers at once with `Some((resolved URL, source))` or an error
/// message when it can (a module it has already), or returns `None`, starts
/// fetching, and later hands the answer to [`Runtime::finish_module_request`]
/// (HTML "fetch a single module script", whose completion is
/// FinishLoadingImportedModule).
pub type ModuleRequester = Box<dyn FnMut(u64, &str, &str) -> Option<Result<(String, String), String>>>;

/// A module the host was asked for and has not delivered yet.
pub(crate) struct LoadRequest {
    realm: u16,
    referrer: String,
    spec: String,
    /// Graph loads waiting for it: `(graph_id, is_root, source_only)`.
    waiters: Vec<(usize, bool, bool)>,
}

/// What to do once a graph has loaded.
pub(crate) enum Goal {
    /// `import()`: link and evaluate the root, then settle this promise.
    Import(ObjId),
    /// `import.source()`: compile/retrieve the root's source representation, then settle this promise.
    ImportSource(ObjId),
    /// A host entry that waits ([`Runtime::run_module`], `import_module`).
    Sync,
}

/// A module graph being loaded (§16.2.1.5.1 GraphLoadingState).
pub(crate) struct GraphLoad {
    realm: u16,
    goal: Goal,
    /// Load with the blocking loader, never through the requester.
    blocking: bool,
    /// Requests whose answer has not been taken in yet.
    pending: usize,
    visited: std::collections::HashSet<usize>,
    root: Option<usize>,
    /// Finished: `error` is set if it failed.
    done: bool,
    error: Option<Value>,
}

impl Runtime {
    // ---- loading ----

    /// Before the loader is asked for one `import()`, tells the host's
    /// prefetcher about it and about every other `import()` waiting in the
    /// job queue that has not been loaded yet. A page often starts several
    /// lazily loaded parts in one go; fetched one job at a time, each waits
    /// for the network in turn. (Only for a host without a requester:
    /// with one, each fetch starts at once and they overlap anyway.)
    fn prefetch_queued_imports(&mut self, spec: &str, referrer: &str) {
        if self.modules.prefetcher.is_none() || self.modules.resolved.contains_key(&(self.realm, referrer.to_string(), spec.to_string())) {
            return;
        }
        let mut pairs = vec![(spec.to_string(), referrer.to_string())];
        for job in &self.jobs {
            let Job::Reaction { reaction: Reaction { handler: Handler::Native(f, Value::Object(c)), .. }, .. } = job else { continue };
            if *f as *const () != dynamic_import_job as *const () && *f as *const () != dynamic_import_source_job as *const () {
                continue;
            }
            let Kind::Array(a) = &self.heap.get(*c).kind else { continue };
            let (Some(Some(Value::String(s))), Some(Some(Value::String(r)))) = (a.elems.get(1), a.elems.get(2)) else { continue };
            let pair = (s.to_rust_string(), r.to_rust_string());
            let realm = match a.elems.get(3) {
                Some(Some(Value::Number(n))) => *n as u16,
                _ => self.realm,
            };
            if !self.modules.resolved.contains_key(&(realm, pair.1.clone(), pair.0.clone())) && !pairs.contains(&pair) {
                pairs.push(pair);
            }
        }
        if pairs.len() < 2 {
            return;
        }
        let Some(mut prefetch) = self.modules.prefetcher.take() else { return };
        // Time the host spends on the network is not script time.
        let started = std::time::Instant::now();
        prefetch(&pairs);
        self.modules.prefetcher = Some(prefetch);
        if let Some(d) = &mut self.deadline {
            *d += started.elapsed();
        }
    }

    /// Parses and compiles `source` as module `url`, with its environment.
    fn create_module(&mut self, url: &str, source: &str) -> Result<usize, Value> {
        let source_tag = source
            .starts_with("/*__SLOP_WASM_SOURCE__:")
            .then(|| source.lines().next().unwrap_or("").to_string());
        let source = Rc::new(Source::new(url, source.encode_utf16().collect()));
        let prog = match parser::parse_module(&source.text, &mut self.interner) {
            Ok(p) => p,
            Err(e) => return Err(self.syntax_error_from(&e, &source)),
        };
        let id = self.modules.records.len();
        let code = match compiler::compile_module(&prog, source.clone(), &mut self.interner, id as u32) {
            Ok(c) => c,
            Err(e) => return Err(self.syntax_error_from(&e, &source)),
        };
        let info = prog.module.map(|m| *m).unwrap_or_default();
        let env = self.heap.alloc_env(Some(self.global_env), code.nslots as usize);
        let links = vec![Link::None; info.imports.len()];
        self.modules.records.push(ModuleRecord {
            url: url.to_string(),
            realm: self.realm,
            status: Status::Loading,
            env,
            info,
            code,
            deps: Vec::new(),
            links,
            namespace: None,
            meta: None,
            error: None,
            pending: None,
            cycle_root: None,
            source_tag,
            source_val: None,
            export_getters: HashMap::new(),
        });
        Ok(id)
    }

    /// Asks the host's blocking loader for `specifier` imported from `referrer`.
    fn blocking_load(&mut self, specifier: &str, referrer: &str) -> Result<(String, String), String> {
        let Some(mut loader) = self.modules.loader.take() else {
            return Err("no module loader".into());
        };
        // Time the host spends loading (on the network) is not script time.
        let started = std::time::Instant::now();
        let r = loader(specifier, referrer);
        self.modules.loader = Some(loader);
        if let Some(d) = &mut self.deadline {
            *d += started.elapsed();
        }
        r
    }

    fn new_graph(&mut self, goal: Goal, blocking: bool) -> usize {
        let graph = GraphLoad { realm: self.realm, goal, blocking, pending: 0, visited: Default::default(), root: None, done: false, error: None };
        match self.modules.graphs.iter().position(|g| g.is_none()) {
            Some(i) => {
                self.modules.graphs[i] = Some(graph);
                i
            }
            None => {
                self.modules.graphs.push(Some(graph));
                self.modules.graphs.len() - 1
            }
        }
    }

    fn graph_live(&self, g: usize) -> bool {
        self.modules.graphs.get(g).and_then(|x| x.as_ref()).is_some_and(|x| !x.done)
    }

    /// Graph `g` needs the module `spec` imports from `referrer` (its root
    /// if `root`; only its source representation if `source_only`): from the
    /// module map, from a request already under way, or by asking the host
    /// (HostLoadImportedModule).
    fn graph_request(&mut self, g: usize, referrer: &str, spec: &str, root: bool, source_only: bool) {
        let Some(graph) = self.modules.graphs[g].as_mut() else { return };
        graph.pending += 1;
        let (realm, blocking) = (graph.realm, graph.blocking);
        let key = (realm, referrer.to_string(), spec.to_string());
        if let Some(&d) = self.modules.resolved.get(&key) {
            self.graph_loaded(g, Ok(d), root, source_only);
            return;
        }
        if let Some(&rid) = self.modules.in_flight.get(&key) {
            if let Some(req) = self.modules.requests.get_mut(&rid) {
                req.waiters.push((g, root, source_only));
            }
            if blocking {
                // A host entry cannot wait for the other request: load it now.
                let answer = self.blocking_load(spec, referrer);
                self.complete_request(rid, answer);
            }
            return;
        }
        let rid = self.modules.next_request;
        self.modules.next_request += 1;
        self.modules.requests.insert(rid, LoadRequest { realm, referrer: referrer.to_string(), spec: spec.to_string(), waiters: vec![(g, root, source_only)] });
        self.modules.in_flight.insert(key, rid);
        let requester = if blocking { None } else { self.modules.requester.take() };
        let answer = match requester {
            Some(mut requester) => {
                let a = requester(rid, spec, referrer);
                self.modules.requester = Some(requester);
                a
            }
            None => Some(self.blocking_load(spec, referrer)),
        };
        if let Some(answer) = answer {
            self.complete_request(rid, answer);
        }
    }

    /// The host's answer to request `rid` (FinishLoadingImportedModule):
    /// enters the module in the module map, and lets the graphs waiting
    /// for it go on.
    pub(crate) fn complete_request(&mut self, rid: u64, answer: Result<(String, String), String>) {
        let Some(req) = self.modules.requests.remove(&rid) else { return };
        let key = (req.realm, req.referrer, req.spec);
        self.modules.in_flight.remove(&key);
        let prev = self.realm;
        if (req.realm as usize) < self.realms.len() {
            self.switch_realm(req.realm);
        }
        // A fetch error is a new TypeError for every import (HTML: the
        // module map holds null); a module that does not parse, or names a
        // module that cannot be resolved, has one error to rethrow, the
        // same object every time.
        let result = match answer {
            Ok((url, text)) => match (self.modules.by_url.get(&(req.realm, url.clone())), self.modules.errored.get(&(req.realm, url.clone()))) {
                (_, Some(e)) => Ok(Err(e.clone())),
                (Some(&id), None) => Ok(Ok(id)),
                (None, None) => {
                    let made = self.create_module(&url, &text).and_then(|id| self.check_specifiers(id).map(|_| id));
                    match &made {
                        Ok(id) => {
                            self.modules.by_url.insert((req.realm, url), *id);
                        }
                        Err(e) => {
                            self.modules.errored.insert((req.realm, url), e.clone());
                        }
                    }
                    Ok(made)
                }
            },
            Err(msg) => Err(format!("Failed to load module '{}' from '{}': {msg}", key.2, key.1)),
        };
        if let Ok(Ok(id)) = result {
            self.modules.resolved.insert(key, id);
        }
        for (g, root, source_only) in req.waiters {
            let r = match &result {
                Ok(r) => r.clone(),
                Err(msg) => Err(self.type_error(msg)),
            };
            self.graph_loaded(g, r, root, source_only);
        }
        self.switch_realm(prev);
    }

    /// HTML "create a JavaScript module script": every specifier the
    /// module imports must resolve, or the module has an error to rethrow.
    fn check_specifiers(&mut self, id: usize) -> Result<(), Value> {
        // WebAssembly modules may be imported in source phase without resolving
        // their import specifiers; evaluation-phase loading resolves them.
        if self.modules.records[id].source_tag.is_some() {
            return Ok(());
        }
        let Some(resolver) = self.modules.resolver.clone() else { return Ok(()) };
        let url = self.modules.records[id].url.clone();
        for spec in self.modules.records[id].info.requests.clone() {
            let spec = spec.to_rust_string();
            if let Err(msg) = resolver(&spec, &url) {
                return Err(self.type_error(&format!("Failed to resolve module specifier '{spec}' from '{url}': {msg}")));
            }
        }
        Ok(())
    }

    /// One of graph `g`'s requests got its answer.
    fn graph_loaded(&mut self, g: usize, result: Result<usize, Value>, root: bool, source_only: bool) {
        if !self.graph_live(g) {
            return;
        }
        match result {
            Err(e) => self.graph_fail(g, e),
            Ok(m) => {
                if root {
                    if let Some(graph) = self.modules.graphs[g].as_mut() {
                        graph.root = Some(m);
                    }
                }
                if !source_only {
                    self.graph_visit(g, m);
                }
                let Some(graph) = self.modules.graphs[g].as_mut().filter(|x| !x.done) else { return };
                graph.pending -= 1;
                if graph.pending == 0 {
                    self.graph_complete(g);
                }
            }
        }
    }

    /// InnerModuleLoading: requests the imports of module `m` (if it is
    /// still new) for graph `g`.
    fn graph_visit(&mut self, g: usize, m: usize) {
        let Some(graph) = self.modules.graphs[g].as_mut().filter(|x| !x.done) else { return };
        if !graph.visited.insert(m) || self.modules.records[m].status != Status::Loading {
            return;
        }
        let url = self.modules.records[m].url.clone();
        let requests = self.modules.records[m].info.requests.clone();
        let eval_requests = self.modules.records[m].info.eval_requests.clone();
        for (i, spec) in requests.iter().enumerate() {
            if !self.graph_live(g) {
                return;
            }
            let eval_phase = eval_requests.get(i).copied().unwrap_or(true);
            self.graph_request(g, &url, &spec.to_rust_string(), false, !eval_phase);
        }
    }

    /// Graph `g` failed to load: its promise is rejected.
    fn graph_fail(&mut self, g: usize, e: Value) {
        let Some(graph) = self.modules.graphs[g].as_mut() else { return };
        match graph.goal {
            Goal::Import(p) | Goal::ImportSource(p) => {
                self.modules.graphs[g] = None;
                self.reject_promise(p, e);
            }
            Goal::Sync => {
                graph.done = true;
                graph.error = Some(e);
            }
        }
    }

    /// Every module of graph `g` has loaded: the new ones are unlinked now,
    /// and an `import()` links and evaluates its root.
    fn graph_complete(&mut self, g: usize) {
        let Some(graph) = self.modules.graphs[g].as_mut() else { return };
        graph.done = true;
        let realm = graph.realm;
        let mut visited: Vec<usize> = graph.visited.iter().copied().collect();
        visited.sort_unstable();
        for m in visited {
            if self.modules.records[m].status != Status::Loading {
                continue;
            }
            let url = self.modules.records[m].url.clone();
            let deps: Option<Vec<usize>> = self.modules.records[m].info.requests.iter().map(|s| self.modules.resolved.get(&(realm, url.clone(), s.to_rust_string())).copied()).collect();
            match deps {
                Some(deps) => {
                    self.modules.records[m].deps = deps;
                    self.modules.records[m].status = Status::Unlinked;
                }
                None => {
                    let e = self.type_error(&format!("The imports of module '{url}' did not load"));
                    self.modules.graphs[g].as_mut().unwrap().done = false;
                    self.graph_fail(g, e);
                    return;
                }
            }
        }
        let Some(graph) = self.modules.graphs[g].as_ref() else { return };
        match (&graph.goal, graph.root) {
            (Goal::Import(promise), root) => {
                let promise = *promise;
                self.modules.graphs[g] = None;
                let Some(root) = root else { return };
                let prev = self.realm;
                if (realm as usize) < self.realms.len() {
                    self.switch_realm(realm);
                }
                match self.link(root) {
                    Ok(()) => self.start_run(root, promise),
                    Err(e) => self.reject_promise(promise, e),
                }
                self.switch_realm(prev);
            }
            (Goal::ImportSource(promise), root) => {
                let promise = *promise;
                self.modules.graphs[g] = None;
                let Some(root) = root else { return };
                let prev = self.realm;
                if (realm as usize) < self.realms.len() {
                    self.switch_realm(realm);
                }
                match self.get_module_source(root) {
                    Ok(v) => self.resolve_promise(promise, v),
                    Err(e) => self.reject_promise(promise, e),
                }
                self.switch_realm(prev);
            }
            (Goal::Sync, _) => {}
        }
    }

    /// Loads a graph now, with the blocking loader: from the module
    /// `specifier` imports from `referrer`, or from module `root`.
    fn load_blocking(&mut self, start: Result<usize, (&str, &str)>) -> Result<usize, Value> {
        let g = self.new_graph(Goal::Sync, true);
        match start {
            Ok(root) => {
                self.modules.graphs[g].as_mut().unwrap().pending += 1;
                self.graph_loaded(g, Ok(root), true, false);
            }
            Err((spec, referrer)) => self.graph_request(g, referrer, spec, true, false),
        }
        let graph = self.modules.graphs[g].take().expect("graph");
        match (graph.error, graph.root, graph.done) {
            (Some(e), _, _) => Err(e),
            (None, Some(root), true) => Ok(root),
            _ => Err(self.type_error("module graph did not finish loading")),
        }
    }

    fn fail_module(&mut self, id: usize, e: Value) -> Value {
        let m = &mut self.modules.records[id];
        m.status = Status::Failed;
        m.error = Some(e.clone());
        e
    }

    /// Loads (through the loader) and links the module graph of `specifier`.
    pub(crate) fn load_and_link(&mut self, specifier: &str, referrer: &str) -> Result<usize, Value> {
        let id = self.load_blocking(Err((specifier, referrer)))?;
        self.link(id)?;
        Ok(id)
    }

    // ---- linking ----

    /// Links module `id` and its dependencies: resolves imports and
    /// instantiates function declarations (§16.2.1.5.1 Link).
    fn link(&mut self, id: usize) -> Result<(), Value> {
        match self.modules.records[id].status {
            Status::Unlinked => {}
            Status::Failed => return Err(self.modules.records[id].error.clone().unwrap_or(Value::Undefined)),
            _ => return Ok(()),
        }
        self.modules.records[id].status = Status::Linking;
        let deps = self.modules.records[id].deps.clone();
        let eval_requests = self.modules.records[id].info.eval_requests.clone();
        for (i, d) in deps.into_iter().enumerate() {
            if eval_requests.get(i).copied().unwrap_or(true) {
                if let Err(e) = self.link(d) {
                    return Err(self.fail_module(id, e));
                }
            }
        }
        if let Err(e) = self.link_imports(id).and_then(|_| self.instantiate(id)) {
            return Err(self.fail_module(id, e));
        }
        self.modules.records[id].status = Status::Linked;
        Ok(())
    }

    /// Fills in the link table of module `id`, and checks that its
    /// re-exports of single names resolve (§16.2.1.6.4 InitializeEnvironment).
    fn link_imports(&mut self, id: usize) -> Result<(), Value> {
        let r = &self.modules.records[id];
        let mut indirect: Vec<Atom> = r.info.reexports.iter().filter(|e| e.import.is_some()).filter_map(|e| e.export).collect();
        indirect.extend(r.info.exports.iter().filter(|e| r.info.imports.iter().any(|i| i.local == e.1 && i.name.is_some())).map(|e| e.0));
        for name in indirect {
            if !matches!(self.resolve_export(id, name, &mut Vec::new()), Some(Resolution::Binding(..) | Resolution::Namespace(_) | Resolution::Source(_))) {
                let msg = format!("The module '{}' cannot re-export '{}': it is not found or ambiguous", self.modules.records[id].url, self.interner.atom_string(name));
                return Err(self.syntax_error(&msg));
            }
        }
        for i in 0..self.modules.records[id].info.imports.len() {
            let (request, name, phase) = {
                let e = &self.modules.records[id].info.imports[i];
                (e.request as usize, e.name, e.phase)
            };
            let dep = self.modules.records[id].deps[request];
            let link = match phase {
                ImportPhase::Source => {
                    self.get_module_source(dep)?;
                    Link::Source(dep)
                }
                ImportPhase::Evaluation => match name {
                    None => Link::Namespace(dep),
                    Some(name) => match self.resolve_export(dep, name, &mut Vec::new()) {
                        Some(Resolution::Binding(m, local)) => self.binding_link(m, local),
                        Some(Resolution::Namespace(m)) => Link::Namespace(m),
                        Some(Resolution::Source(m)) => Link::Source(m),
                        found => {
                            let what = if found.is_some() { "an unambiguous export" } else { "an export" };
                            let msg = format!("The requested module '{}' does not provide {} named '{}'", self.modules.records[id].info.requests[request], what, self.interner.atom_string(name));
                            return Err(self.syntax_error(&msg));
                        }
                    },
                },
            };
            self.modules.records[id].links[i] = link;
        }
        Ok(())
    }

    /// The link to local binding `local` of module `m`.
    fn binding_link(&self, m: usize, local: Atom) -> Link {
        let r = &self.modules.records[m];
        match r.code.bindings.iter().find(|b| b.0 == local) {
            Some(&(_, slot, checked)) => Link::Binding { env: r.env, slot, checked, module: m as u32 },
            None => Link::None,
        }
    }

    /// Runs module `id`'s instantiation code (hoisted functions, `this`).
    fn instantiate(&mut self, id: usize) -> Result<(), Value> {
        let env = self.modules.records[id].env;
        let init = self.modules.records[id].code.init.clone();
        let f = self.make_closure(init, env);
        self.call_value(&Value::Object(f), &Value::Undefined, &[])?;
        Ok(())
    }

    /// ResolveExport (§16.2.1.6.3): where export `name` of module `m` lives.
    /// `seen` breaks cycles of re-exports.
    fn resolve_export(&self, m: usize, name: Atom, seen: &mut Vec<(usize, Atom)>) -> Option<Resolution> {
        if seen.contains(&(m, name)) {
            return None;
        }
        seen.push((m, name));
        let r = &self.modules.records[m];
        if let Some(&(_, local, _)) = r.info.exports.iter().find(|e| e.0 == name) {
            // A local export of an imported name re-exports that import.
            if let Some(imp) = r.info.imports.iter().find(|i| i.local == local) {
                let dep = *r.deps.get(imp.request as usize)?;
                if imp.phase == ImportPhase::Source {
                    return Some(Resolution::Source(dep));
                }
                return match imp.name {
                    None => Some(Resolution::Namespace(dep)),
                    Some(n) => self.resolve_export(dep, n, seen),
                };
            }
            return Some(Resolution::Binding(m, local));
        }
        if let Some(re) = r.info.reexports.iter().find(|e| e.export == Some(name)) {
            let dep = *r.deps.get(re.request as usize)?;
            return match re.import {
                None => Some(Resolution::Namespace(dep)),
                Some(n) => self.resolve_export(dep, n, seen),
            };
        }
        if name == atoms::DEFAULT {
            return None;
        }
        let mut star = None;
        for re in r.info.reexports.iter().filter(|e| e.export.is_none()) {
            let dep = *r.deps.get(re.request as usize)?;
            match self.resolve_export(dep, name, seen) {
                Some(Resolution::Ambiguous) => return Some(Resolution::Ambiguous),
                Some(found) => match star {
                    None => star = Some(found),
                    Some(s) if s != found => return Some(Resolution::Ambiguous),
                    _ => {}
                },
                None => {}
            }
        }
        star
    }

    /// GetExportedNames (§16.2.1.6.2), unsorted, with duplicates removed.
    fn exported_names(&self, m: usize, seen: &mut Vec<usize>, out: &mut Vec<Atom>) {
        if seen.contains(&m) {
            return;
        }
        seen.push(m);
        let r = &self.modules.records[m];
        let add = |a: Atom, out: &mut Vec<Atom>| {
            if !out.contains(&a) {
                out.push(a);
            }
        };
        for e in &r.info.exports {
            add(e.0, out);
        }
        for e in &r.info.reexports {
            if let Some(n) = e.export {
                add(n, out);
            }
        }
        for e in r.info.reexports.iter().filter(|e| e.export.is_none()) {
            if let Some(&dep) = r.deps.get(e.request as usize) {
                let mut names = Vec::new();
                self.exported_names(dep, seen, &mut names);
                for n in names.into_iter().filter(|n| *n != atoms::DEFAULT) {
                    add(n, out);
                }
            }
        }
    }

    /// The namespace's exports, resolved, in code unit order of their names.
    fn export_names(&self, m: usize) -> Vec<(Atom, Resolution)> {
        let mut names = Vec::new();
        self.exported_names(m, &mut Vec::new(), &mut names);
        let mut out: Vec<(Atom, Resolution)> = names.into_iter().filter_map(|n| self.resolve_export(m, n, &mut Vec::new()).filter(|r| *r != Resolution::Ambiguous).map(|r| (n, r))).collect();
        out.sort_by(|a, b| self.interner.get(a.0).as_slice().cmp(self.interner.get(b.0).as_slice()));
        out
    }

    /// Retrieves (or compiles once) the source representation of module `m`
    /// for TC39 Source Phase Imports (`import source` / `import.source()`).
    pub(crate) fn get_module_source(&mut self, m: usize) -> Result<Value, Value> {
        if let Some(v) = &self.modules.records[m].source_val {
            return Ok(v.clone());
        }
        let url = self.modules.records[m].url.clone();
        let tag = self.modules.records[m].source_tag.clone().unwrap_or_default();
        if let Some(compiler) = self.modules.source_compiler.clone() {
            if let Some(v) = compiler(self, &url, &tag)? {
                self.modules.records[m].source_val = Some(v.clone());
                return Ok(v);
            }
        }
        Err(self.syntax_error(&format!("Module '{}' does not support source phase import", url)))
    }

    /// Reads through a link; `name` is for the TDZ error.
    fn link_value(&mut self, link: Link, name: Atom) -> Result<Value, Value> {
        match link {
            Link::Binding { env, slot, checked, module } => {
                if let Some(getter) = self.modules.records[module as usize].export_getters.get(&slot).cloned() {
                    return self.call_value(&getter, &Value::Undefined, &[]);
                }
                match self.heap.env(env).slot(slot as usize).cloned().flatten() {
                    Some(v) => Ok(v),
                    None if !checked => Ok(Value::Undefined),
                    None => Err(self.reference_error(&format!("Cannot access '{}' before initialization", self.interner.atom_string(name)))),
                }
            }
            Link::Namespace(m) => Ok(Value::Object(self.module_namespace(m))),
            Link::Source(m) => self.get_module_source(m),
            Link::None => Err(self.reference_error(&format!("'{}' is not linked", self.interner.atom_string(name)))),
        }
    }

    /// `GetImport`: import entry `index` of module `module`.
    pub(crate) fn get_import(&mut self, module: u32, index: u32) -> Result<Value, Value> {
        let r = &self.modules.records[module as usize];
        let link = r.links.get(index as usize).copied().unwrap_or(Link::None);
        let name = r.info.imports.get(index as usize).map(|i| i.local).unwrap_or(atoms::EMPTY);
        self.link_value(link, name)
    }

    /// The namespace object of module `m` (§10.4.6), made on first use.
    pub(crate) fn module_namespace(&mut self, m: usize) -> ObjId {
        if let Some(o) = self.modules.records[m].namespace {
            return o;
        }
        let entries: Vec<(Atom, Link)> = self
            .export_names(m)
            .into_iter()
            .map(|(n, r)| {
                let link = match r {
                    Resolution::Binding(owner, local) => self.binding_link(owner, local),
                    Resolution::Namespace(other) => Link::Namespace(other),
                    Resolution::Source(other) => Link::Source(other),
                    Resolution::Ambiguous => Link::None,
                };
                (n, link)
            })
            .collect();
        let index = entries.iter().enumerate().map(|(i, e)| (e.0, i)).collect();
        let o = self.new_object_with_proto(None);
        self.raw_set(o, PropKey::Sym(sym::TO_STRING_TAG), Value::str("Module"), 0);
        let obj = self.heap.get_mut(o);
        obj.extensible = false;
        obj.has_host_hooks = true;
        obj.host = Some(Box::new(HostData { data: Some(Rc::new(ModuleNamespaceId(m))), hooks: Some(Rc::new(NamespaceHooks { entries, index })), trace: None }));
        self.modules.records[m].namespace = Some(o);
        o
    }

    /// `import.meta` of module `m`: an object with the module's `url`.
    pub(crate) fn import_meta(&mut self, m: u32) -> Value {
        let m = m as usize;
        if let Some(o) = self.modules.records.get(m).and_then(|r| r.meta) {
            return Value::Object(o);
        }
        let o = self.new_object_with_proto(None);
        let module_url = self.modules.records[m].url.clone();
        let url = Value::str(&module_url);
        let key = PropKey::Atom(self.interner.intern_str("url"));
        self.raw_set(o, key, url, WEC);
        // import.meta.resolve(specifier) (HTML 8.1.5.5): the URL the
        // specifier would load, against this module.
        let resolve = self.new_function("resolve", 1, move |rt, _this, args| {
            let spec_value = args.first().cloned().unwrap_or(Value::Undefined);
            let spec = rt.to_string(&spec_value);
            let result = match rt.modules.resolver.clone() {
                Some(resolver) => resolver(&spec, &module_url),
                None => resolve_plain(&spec, &module_url),
            };
            match result {
                Ok(u) => Ok(Value::str(&u)),
                Err(message) => Err(rt.throw_type_error(&message)),
            }
        });
        let key = PropKey::Atom(self.interner.intern_str("resolve"));
        self.raw_set(o, key, resolve, WEC);
        self.modules.records[m].meta = Some(o);
        Value::Object(o)
    }

    // ---- evaluation ----

    /// Post-order list of the modules `root` needs evaluated (§16.2.1.5.3),
    /// computing `[[CycleRoot]]` via Tarjan's SCC for all newly-visited `Linked`
    /// modules so later `Evaluate()` calls on any member of a cycle redirect to
    /// its cycle root (§16.2.1.5.3 step 3).
    fn evaluation_order(&mut self, root: usize) -> Vec<usize> {
        let n = self.modules.records.len();
        let mut out = Vec::new();
        let mut seen = vec![false; n];
        let mut dfs_index: Vec<Option<usize>> = vec![None; n];
        let mut lowlink: Vec<usize> = vec![0; n];
        let mut on_stack = vec![false; n];
        let mut scc_stack: Vec<usize> = Vec::new();
        let mut next_index = 0usize;
        // Iterative DFS: (module, next dependency index).
        let mut stack = vec![(root, 0usize)];
        seen[root] = true;
        if self.modules.records[root].status == Status::Linked {
            dfs_index[root] = Some(next_index);
            lowlink[root] = next_index;
            next_index += 1;
            scc_stack.push(root);
            on_stack[root] = true;
        }
        while let Some(&mut (m, ref mut next)) = stack.last_mut() {
            let r = &self.modules.records[m];
            // Modules already run (or waiting on their own run) are not descended into.
            let descend = r.status == Status::Linked;
            if descend && *next < r.deps.len() {
                let idx = *next;
                let d = r.deps[idx];
                *next += 1;
                if !r.info.eval_requests.get(idx).copied().unwrap_or(true) {
                    continue;
                }
                if !seen[d] {
                    seen[d] = true;
                    if self.modules.records[d].status == Status::Linked {
                        dfs_index[d] = Some(next_index);
                        lowlink[d] = next_index;
                        next_index += 1;
                        scc_stack.push(d);
                        on_stack[d] = true;
                    }
                    stack.push((d, 0));
                } else if on_stack[d] {
                    if let Some(di) = dfs_index[d] {
                        lowlink[m] = lowlink[m].min(di);
                    }
                }
                continue;
            }
            out.push(m);
            stack.pop();
            if let Some(mi) = dfs_index[m] {
                if let Some(&(parent, _)) = stack.last() {
                    if dfs_index[parent].is_some() {
                        lowlink[parent] = lowlink[parent].min(lowlink[m]);
                    }
                }
                if lowlink[m] == mi {
                    while let Some(w) = scc_stack.pop() {
                        on_stack[w] = false;
                        self.modules.records[w].cycle_root = Some(m);
                        if w == m {
                            break;
                        }
                    }
                }
            }
        }
        out
    }

    /// Starts evaluating module `root` (linked); settles `promise` with its
    /// namespace when it and its dependencies have run.
    pub(crate) fn start_run(&mut self, root: usize, promise: ObjId) {
        let eval_root = match self.modules.records[root].status {
            Status::EvaluatingAsync | Status::Evaluated | Status::Failed => {
                self.modules.records[root].cycle_root.unwrap_or(root)
            }
            _ => root,
        };
        let list = self.evaluation_order(eval_root);
        let run = ModuleRun { list, waiting: Vec::new(), root, promise };
        let id = match self.modules.runs.iter().position(|r| r.is_none()) {
            Some(i) => {
                self.modules.runs[i] = Some(run);
                i
            }
            None => {
                self.modules.runs.push(Some(run));
                self.modules.runs.len() - 1
            }
        };
        self.step_run(id);
    }

    /// Evaluates ready modules in the run concurrently across async siblings
    /// (§16.2.1.5.3: an async sibling suspending at top-level `await` does not
    /// block independent siblings from evaluating).
    fn step_run(&mut self, id: usize) {
        loop {
            if self.terminated {
                self.modules.runs[id] = None;
                return;
            }
            let Some(list) = self.modules.runs.get(id).and_then(|r| r.as_ref()).map(|r| r.list.clone()) else {
                return;
            };
            let mut any_pending = false;
            let mut made_progress = false;
            for (idx, &m) in list.iter().enumerate() {
                if self.terminated {
                    self.modules.runs[id] = None;
                    return;
                }
                if self.modules.runs.get(id).and_then(|r| r.as_ref()).is_none() {
                    return;
                }
                match self.modules.records[m].status {
                    Status::Evaluated | Status::Evaluating => {}
                    Status::Failed => {
                        let e = self.modules.records[m].error.clone().unwrap_or(Value::Undefined);
                        self.fail_run(id, m, e);
                        return;
                    }
                    Status::EvaluatingAsync => {
                        self.wait_for(id, m);
                        any_pending = true;
                    }
                    Status::Linked => {
                        let deps_and_eval: Vec<(usize, bool)> = {
                            let r = &self.modules.records[m];
                            r.deps
                                .iter()
                                .enumerate()
                                .map(|(i, &d)| (d, r.info.eval_requests.get(i).copied().unwrap_or(true)))
                                .collect()
                        };
                        let mut ready = true;
                        for (d, is_eval) in deps_and_eval {
                            if !is_eval {
                                continue;
                            }
                            match self.modules.records[d].status {
                                Status::Failed => {
                                    let e = self.modules.records[d].error.clone().unwrap_or(Value::Undefined);
                                    self.fail_module(m, e.clone());
                                    self.fail_run(id, m, e);
                                    return;
                                }
                                Status::EvaluatingAsync => {
                                    self.wait_for(id, d);
                                    ready = false;
                                }
                                Status::Linked => {
                                    // A non-cyclic dependency appears before `m` in post-order `list`.
                                    if list[..idx].contains(&d) {
                                        ready = false;
                                    }
                                }
                                _ => {}
                            }
                        }
                        if ready {
                            let waiting = self.modules.runs.get(id).and_then(|r| r.as_ref()).map(|r| r.waiting.clone()).unwrap_or_default();
                            if waiting.iter().any(|&w| self.depends_on(m, w)) {
                                ready = false;
                            }
                        }
                        if !ready {
                            any_pending = true;
                            continue;
                        }
                        made_progress = true;
                        if let Err(e) = self.evaluate_body(m) {
                            self.fail_run(id, m, e);
                            return;
                        }
                        if self.modules.records[m].status == Status::EvaluatingAsync {
                            self.wait_for(id, m);
                            any_pending = true;
                        }
                    }
                    _ => {}
                }
            }
            if !any_pending {
                let Some(run) = self.modules.runs[id].take() else { return };
                let ns = self.module_namespace(run.root);
                self.resolve_promise(run.promise, Value::Object(ns));
                return;
            }
            if !made_progress {
                return;
            }
        }
    }

    /// Runs the body of module `m`. An async body that does not finish
    /// synchronously leaves the module `EvaluatingAsync`.
    fn evaluate_body(&mut self, m: usize) -> Result<(), Value> {
        self.modules.records[m].status = Status::Evaluating;
        let env = self.modules.records[m].env;
        let realm = self.modules.records[m].realm;
        let body = self.modules.records[m].code.body.clone();
        let is_async = body.is_async;
        let prev = self.realm;
        if (realm as usize) < self.realms.len() {
            self.switch_realm(realm);
        }
        let f = self.make_closure(body, env);
        let r = self.call_value(&Value::Object(f), &Value::Undefined, &[]);
        self.switch_realm(prev);
        let v = match r {
            Ok(v) => v,
            Err(e) => {
                self.fail_module(m, e.clone());
                return Err(e);
            }
        };
        if let (true, Some(p)) = (is_async, self.is_promise(&v)) {
            let (state, value) = match &self.heap.get(p).kind {
                Kind::Promise(d) => (d.state, d.value.clone()),
                _ => (PromiseState::Fulfilled, Value::Undefined),
            };
            match state {
                PromiseState::Pending => {
                    self.modules.records[m].status = Status::EvaluatingAsync;
                    self.modules.records[m].pending = Some(p);
                    return Ok(());
                }
                PromiseState::Rejected => {
                    self.mark_handled(p);
                    self.fail_module(m, value.clone());
                    return Err(value);
                }
                PromiseState::Fulfilled => {}
            }
        }
        self.modules.records[m].status = Status::Evaluated;
        Ok(())
    }

    /// Suspends dependents in run `id` until module `m`'s top-level await settles.
    fn wait_for(&mut self, id: usize, m: usize) {
        if let Some(run) = self.modules.runs.get_mut(id).and_then(|r| r.as_mut()) {
            if run.waiting.contains(&m) {
                return;
            }
            run.waiting.push(m);
        } else {
            return;
        }
        if let Some(p) = self.modules.records[m].pending {
            let captured = self.new_array_from(vec![Value::Number(id as f64), Value::Number(m as f64)]);
            self.perform_then(p, Handler::Native(run_resumed, Value::Object(captured)), Handler::Native(run_rejected, Value::Object(captured)), None);
        }
    }

    /// Module `m` that run `id` waited for settled: `error` is the rejection reason.
    pub(crate) fn resume_run(&mut self, id: usize, m: usize, error: Option<Value>) {
        if self.modules.records.get(m).is_some_and(|r| r.status == Status::EvaluatingAsync) {
            self.modules.records[m].pending = None;
            match &error {
                Some(e) => {
                    self.fail_module(m, e.clone());
                }
                None => self.modules.records[m].status = Status::Evaluated,
            }
        }
        if let Some(run) = self.modules.runs.get_mut(id).and_then(|r| r.as_mut()) {
            run.waiting.retain(|&w| w != m);
        } else {
            return;
        }
        if let Some(e) = error {
            self.fail_run(id, m, e);
            return;
        }
        self.step_run(id);
    }

    /// Module `m` failed: so does every module of the run that depends on it.
    fn fail_run(&mut self, id: usize, m: usize, e: Value) {
        let Some(run) = self.modules.runs[id].take() else { return };
        for &later in &run.list {
            if self.modules.records[later].status == Status::Linked && self.depends_on(later, m) {
                self.fail_module(later, e.clone());
            }
        }
        self.reject_promise(run.promise, e);
    }

    /// Does module `a` (transitively) import module `b`?
    fn depends_on(&self, a: usize, b: usize) -> bool {
        let mut seen = vec![false; self.modules.records.len()];
        let mut stack = vec![a];
        while let Some(m) = stack.pop() {
            if m == b {
                return true;
            }
            if !std::mem::replace(&mut seen[m], true) {
                let r = &self.modules.records[m];
                for (i, &d) in r.deps.iter().enumerate() {
                    if r.info.eval_requests.get(i).copied().unwrap_or(true) {
                        stack.push(d);
                    }
                }
            }
        }
        false
    }

    fn mark_handled(&mut self, p: ObjId) {
        if let Kind::Promise(d) = &mut self.heap.get_mut(p).kind {
            d.handled = true;
        }
        self.unhandled.retain(|x| *x != p);
    }

    /// `import(specifier)` from code in script/module `referrer`: the
    /// promise for the namespace. Loading and evaluation happen in a job.
    pub(crate) fn dynamic_import(&mut self, specifier: Value, referrer: &str) -> Value {
        let p = self.new_promise();
        let spec = match self.to_js_string(&specifier) {
            Ok(s) => s,
            Err(e) => {
                self.reject_promise(p, e);
                return Value::Object(p);
            }
        };
        let captured = self.new_array_from(vec![Value::Object(p), Value::String(spec), Value::str(referrer), Value::Number(f64::from(self.realm))]);
        let reaction = Reaction { handler: Handler::Native(dynamic_import_job, Value::Object(captured)), cap: None, is_reject: false };
        self.jobs.push_back(Job::Reaction { reaction, arg: Value::Undefined });
        Value::Object(p)
    }

    /// `import.source(specifier)` from code in script/module `referrer`: the
    /// promise for the module's source representation.
    pub(crate) fn dynamic_import_source(&mut self, specifier: Value, referrer: &str) -> Value {
        let p = self.new_promise();
        let spec = match self.to_js_string(&specifier) {
            Ok(s) => s,
            Err(e) => {
                self.reject_promise(p, e);
                return Value::Object(p);
            }
        };
        let captured = self.new_array_from(vec![Value::Object(p), Value::String(spec), Value::str(referrer), Value::Number(f64::from(self.realm))]);
        let reaction = Reaction { handler: Handler::Native(dynamic_import_source_job, Value::Object(captured)), cap: None, is_reject: false };
        self.jobs.push_back(Job::Reaction { reaction, arg: Value::Undefined });
        Value::Object(p)
    }

    /// Sets the host callback that compiles a module's source representation
    /// for `import source` and `import.source()`.
    pub fn set_module_source_compiler(&mut self, compiler: ModuleSourceCompiler) {
        self.modules.source_compiler = Some(compiler);
    }

    /// If `v` is a Module Namespace Exotic Object, returns its resolved URL.
    pub fn module_namespace_url(&self, v: &Value) -> Option<String> {
        let id = self.host_data::<ModuleNamespaceId>(v)?.0;
        self.modules.records.get(id).map(|r| r.url.clone())
    }

    /// Registers a live getter function for an exported binding of module `url`
    /// in the current realm (used for WebAssembly ESM mutable global exports).
    pub fn set_module_export_getter(&mut self, url: &str, export_name: &str, getter: Value) {
        let id = self
            .modules
            .by_url
            .get(&(self.realm, url.to_string()))
            .copied()
            .or_else(|| self.modules.records.iter().rposition(|r| r.realm == self.realm && r.url == url));
        let Some(id) = id else { return };
        let export_atom = self.interner.intern_str(export_name);
        let local = self.modules.records[id].info.exports.iter().find(|e| e.0 == export_atom).map(|e| e.1);
        let Some(local) = local else { return };
        let slot = self.modules.records[id].code.bindings.iter().find(|b| b.0 == local).map(|b| b.1);
        if let Some(slot) = slot {
            self.modules.records[id].export_getters.insert(slot, getter);
        }
    }

    /// Host entry: evaluates a module graph whose root is `root` and returns
    /// its namespace, or the error. A graph still waiting on top-level
    /// `await` returns the namespace now and reports a later failure as an
    /// unhandled rejection.
    pub(crate) fn evaluate_root(&mut self, root: Result<usize, Value>) -> Result<Value, Value> {
        let id = root?;
        // A module from the module map (`import_module`) is loaded already.
        if self.modules.records[id].status == Status::Loading {
            self.load_blocking(Ok(id))?;
        }
        self.link(id)?;
        let p = self.new_promise();
        self.keep(&Value::Object(p));
        self.start_run(id, p);
        let (state, value) = match &self.heap.get(p).kind {
            Kind::Promise(d) => (d.state, d.value.clone()),
            _ => (PromiseState::Pending, Value::Undefined),
        };
        match state {
            PromiseState::Rejected => {
                self.mark_handled(p);
                Err(value)
            }
            _ => Ok(Value::Object(self.module_namespace(id))),
        }
    }

    /// Host entry for `run_module`: a module from source text that is not
    /// entered in the module map (an inline `<script type="module">`).
    pub(crate) fn create_root_module(&mut self, url: &str, source: &str) -> Result<usize, Value> {
        self.record_script(url, source);
        self.create_module(url, source)
    }

    /// Values the collector must keep: module environments and objects, run promises.
    pub(crate) fn module_roots(&self, mut f: impl FnMut(Option<EnvId>, Option<&Value>, Option<ObjId>)) {
        for r in &self.modules.records {
            f(Some(r.env), r.error.as_ref(), None);
            if let Some(v) = &r.source_val {
                f(None, Some(v), None);
            }
            for g in r.export_getters.values() {
                f(None, Some(g), None);
            }
            for o in [r.namespace, r.meta, r.pending].into_iter().flatten() {
                f(None, None, Some(o));
            }
        }
        for run in self.modules.runs.iter().flatten() {
            f(None, None, Some(run.promise));
        }
        for e in self.modules.errored.values() {
            f(None, Some(e), None);
        }
        for g in self.modules.graphs.iter().flatten() {
            if let Goal::Import(p) | Goal::ImportSource(p) = g.goal {
                f(None, None, Some(p));
            }
            f(None, g.error.as_ref(), None);
        }
    }
}
