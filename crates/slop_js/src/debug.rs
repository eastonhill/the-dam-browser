//! JavaScript debugger engine and console state for `slop_js`.
//!
//! Designed for zero overhead when no debugger is attached: `Runtime::debugger`
//! is `None` by default, so the hot interpreter loop only tests a single pointer
//! and JIT compilation runs unimpeded. When enabled, the VM checks breakpoints,
//! `debugger` statements, stepping modes, and pause-on-exception hooks.

use crate::api::JsError;
use crate::bytecode::REG_FLAG;
use crate::interp::{ConsoleLevel, Runtime};
use crate::value::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// Per-runtime state for `console.time`, `console.count`, and `console.group`.
#[derive(Default)]
pub(crate) struct ConsoleState {
    pub(crate) timers: HashMap<String, Instant>,
    pub(crate) counters: HashMap<String, u32>,
    pub(crate) group_depth: usize,
}

/// Metadata and source text of a compiled script or module.
#[derive(Clone, Debug)]
pub struct ScriptRecord {
    pub id: u32,
    pub url: String,
    pub source: String,
    pub line_count: u32,
}

/// A line breakpoint registered in the debugger.
#[derive(Clone, Debug)]
pub struct Breakpoint {
    pub id: u32,
    pub url: String,
    pub line: u32,
    pub condition: Option<String>,
    pub enabled: bool,
}

/// Why execution paused in the debugger.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PauseReason {
    Breakpoint(u32),
    DebuggerStatement,
    Step,
    PauseRequest,
    Exception(String),
}

/// One frame in a paused call stack (index 0 is the innermost/active frame).
#[derive(Clone, Debug)]
pub struct CallFrameInfo {
    pub index: usize,
    pub function_name: String,
    pub url: String,
    pub line: u32,
    pub column: u32,
    pub script_id: Option<u32>,
}

/// A variable visible in a paused call frame.
#[derive(Clone, Debug)]
pub struct LocalVar {
    pub name: String,
    pub value: String,
    pub type_name: String,
    pub scope: String,
}

/// Resume command returned by the debugger pause handler.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum DebugAction {
    Resume,
    StepInto,
    StepOver,
    StepOut,
}

/// Snapshot delivered to the debugger handler when execution pauses.
#[derive(Clone, Debug)]
pub struct PauseEvent {
    pub reason: PauseReason,
    pub frames: Vec<CallFrameInfo>,
    pub locals: Vec<LocalVar>,
}

#[derive(Clone, Debug)]
pub(crate) enum StepMode {
    Continue,
    StepInto { last_file: String, last_line: u32 },
    StepOver { target_depth: usize, last_file: String, last_line: u32 },
    StepOut { target_depth: usize },
}

pub(crate) struct DebuggerState {
    pub(crate) next_bp_id: u32,
    pub(crate) breakpoints: Vec<Breakpoint>,
    pub(crate) pause_on_exceptions: bool,
    pub(crate) pause_requested: Arc<AtomicBool>,
    pub(crate) step_mode: StepMode,
    /// Prevents hitting the same line breakpoint repeatedly on every opcode of that line.
    pub(crate) last_hit: Option<(String, u32, usize)>,
    /// Re-entrancy guard while running conditional expressions or eval-in-frame.
    pub(crate) in_pause: bool,
    pub(crate) handler: Option<Box<dyn FnMut(&mut Runtime, PauseEvent) -> DebugAction>>,
}

impl DebuggerState {
    pub(crate) fn new(pause_flag: Arc<AtomicBool>) -> Self {
        Self {
            next_bp_id: 1,
            breakpoints: Vec::new(),
            pause_on_exceptions: false,
            pause_requested: pause_flag,
            step_mode: StepMode::Continue,
            last_hit: None,
            in_pause: false,
            handler: None,
        }
    }
}

impl Runtime {
    /// Records a compiled script's source for DevTools Sources / CDP `getScriptSource`.
    pub(crate) fn record_script(&mut self, url: &str, source: &str) {
        if url.is_empty() || self.is_native_source(url) || url == "<prelude>" || url.starts_with("<devtools") {
            return;
        }
        // Cap total stored script memory to avoid runaway growth on long sessions.
        const MAX_SCRIPTS: usize = 256;
        const MAX_SCRIPT_BYTES: usize = 2 << 20;
        let stored = if source.len() > MAX_SCRIPT_BYTES {
            let mut end = MAX_SCRIPT_BYTES;
            while end > 0 && !source.is_char_boundary(end) {
                end -= 1;
            }
            format!("{}\n/* ... truncated ({} bytes total) ... */", &source[..end], source.len())
        } else {
            source.to_string()
        };
        // Avoid duplicating identical (url, source) pairs.
        if self.scripts.iter().any(|s| s.url == url && s.source == stored) {
            return;
        }
        let line_count = stored.bytes().filter(|&b| b == b'\n').count() as u32 + 1;
        let id = self.next_script_id;
        self.next_script_id = self.next_script_id.wrapping_add(1).max(1);
        self.scripts.push(ScriptRecord {
            id,
            url: url.to_string(),
            source: stored,
            line_count,
        });
        if self.scripts.len() > MAX_SCRIPTS {
            self.scripts.remove(0);
        }
    }

    /// Returns all non-native scripts recorded by this runtime.
    pub fn scripts(&self) -> &[ScriptRecord] {
        &self.scripts
    }

    /// Looks up the source text of a recorded script by id.
    pub fn script_source(&self, id: u32) -> Option<&str> {
        self.scripts.iter().find(|s| s.id == id).map(|s| s.source.as_str())
    }

    /// Enables the JS debugger on this runtime (disables JIT while enabled).
    pub fn enable_debugger(&mut self) {
        if self.debugger.is_none() {
            self.debugger = Some(Box::new(DebuggerState::new(self.debug_pause_flag.clone())));
        }
    }

    /// Disables the JS debugger and clears any pending step state.
    pub fn disable_debugger(&mut self) {
        self.debug_pause_flag.store(false, Ordering::Relaxed);
        self.debugger = None;
    }

    /// Whether the JS debugger is currently enabled.
    pub fn is_debugger_enabled(&self) -> bool {
        self.debugger.is_some()
    }

    /// Installs the pause handler invoked whenever execution hits a breakpoint,
    /// `debugger` statement, step, pause request, or exception.
    pub fn set_debug_handler(&mut self, handler: impl FnMut(&mut Runtime, PauseEvent) -> DebugAction + 'static) {
        self.enable_debugger();
        if let Some(dbg) = self.debugger.as_mut() {
            dbg.handler = Some(Box::new(handler));
        }
    }

    /// Removes the installed pause handler.
    pub fn clear_debug_handler(&mut self) {
        if let Some(dbg) = self.debugger.as_mut() {
            dbg.handler = None;
        }
    }

    /// Adds a 1-based line breakpoint for `url` (matches exact URL or suffix).
    pub fn set_breakpoint(&mut self, url: &str, line: u32, condition: Option<String>) -> u32 {
        self.enable_debugger();
        let dbg = self.debugger.as_mut().unwrap();
        // Return existing breakpoint if identical (url, line).
        if let Some(existing) = dbg.breakpoints.iter_mut().find(|b| b.url == url && b.line == line) {
            existing.condition = condition;
            existing.enabled = true;
            return existing.id;
        }
        let id = dbg.next_bp_id;
        dbg.next_bp_id += 1;
        dbg.breakpoints.push(Breakpoint {
            id,
            url: url.to_string(),
            line,
            condition,
            enabled: true,
        });
        id
    }

    /// Removes a breakpoint by id.
    pub fn remove_breakpoint(&mut self, id: u32) -> bool {
        let Some(dbg) = self.debugger.as_mut() else { return false };
        let before = dbg.breakpoints.len();
        dbg.breakpoints.retain(|b| b.id != id);
        dbg.breakpoints.len() != before
    }

    /// Lists all active breakpoints.
    pub fn breakpoints(&self) -> Vec<Breakpoint> {
        self.debugger.as_ref().map(|d| d.breakpoints.clone()).unwrap_or_default()
    }

    /// Enables or disables pausing when an exception is thrown.
    pub fn set_pause_on_exceptions(&mut self, pause: bool) {
        if pause {
            self.enable_debugger();
        }
        if let Some(dbg) = self.debugger.as_mut() {
            dbg.pause_on_exceptions = pause;
        }
    }

    /// Requests a pause at the next bytecode instruction.
    pub fn request_pause(&mut self) {
        self.enable_debugger();
        self.debug_pause_flag.store(true, Ordering::Relaxed);
    }

    /// Cross-thread flag handle to request a pause from UI or CDP threads.
    pub fn debug_pause_handle(&self) -> Arc<AtomicBool> {
        self.debug_pause_flag.clone()
    }

    /// Current JavaScript call stack, innermost frame first (index 0).
    pub fn call_stack(&self) -> Vec<CallFrameInfo> {
        let mut out = Vec::with_capacity(self.frames.len());
        for (i, f) in self.frames.iter().rev().enumerate() {
            let url = f.code.source.name.clone();
            let pc = f.pc.saturating_sub(1);
            let pos = f.code.pos_at(pc);
            let (line, column) = f.code.source.line_col(pos);
            let fn_name = if let Some(inf) = &f.code.inferred_name {
                inf.to_string()
            } else {
                let raw = self.interner.atom_string(f.code.name);
                if raw.is_empty() || raw == "<script>" {
                    "(anonymous)".to_string()
                } else {
                    raw
                }
            };
            let script_id = self.scripts.iter().rev().find(|s| s.url == url).map(|s| s.id);
            out.push(CallFrameInfo {
                index: i,
                function_name: fn_name,
                url,
                line,
                column,
                script_id,
            });
        }
        out
    }

    /// Formats a JavaScript stack trace string (used by `console.trace`).
    pub(crate) fn format_trace(&self) -> String {
        let mut out = String::new();
        for f in self.call_stack() {
            if self.is_native_source(&f.url) {
                continue;
            }
            out.push_str(&format!("\n    at {} ({}:{}:{})", f.function_name, f.url, f.line, f.column));
        }
        out
    }

    /// Returns local variables and `this` visible in `frame_index` (0 = top frame).
    pub fn frame_locals(&mut self, frame_index: usize) -> Vec<LocalVar> {
        if frame_index >= self.frames.len() {
            return Vec::new();
        }
        let fi = self.frames.len() - 1 - frame_index;
        let code = self.frames[fi].code.clone();
        let reg_base = self.frames[fi].reg_base as usize;
        let env_id = self.frames[fi].env;
        let this_val = self.frames[fi].this.clone();

        let mut raw_vars: Vec<(String, Value, &'static str)> = Vec::new();
        raw_vars.push(("this".to_string(), this_val, "Local"));

        for &(atom, slot) in &code.local_names {
            let name = self.interner.atom_string(atom);
            let val = if slot & REG_FLAG != 0 {
                let r = (slot & !REG_FLAG) as usize;
                self.heap.reg_stack.get(reg_base + r).and_then(|o| o.clone()).unwrap_or(Value::Undefined)
            } else if env_id != self.global_env {
                let ei = (env_id.0 as usize).min(self.heap.envs.len().saturating_sub(1));
                self.heap.envs.get(ei).and_then(|e| e.slot(slot as usize)).and_then(|o| o.clone()).unwrap_or(Value::Undefined)
            } else {
                Value::Undefined
            };
            raw_vars.push((name, val, "Local"));
        }

        let mut out = Vec::with_capacity(raw_vars.len());
        for (name, val, scope) in raw_vars {
            let type_name = js_type_name(&val).to_string();
            let rendered = self.inspect(&val, 1);
            out.push(LocalVar {
                name,
                value: rendered,
                type_name,
                scope: scope.to_string(),
            });
        }
        out
    }

    /// Evaluates `expr` in the context of paused frame `frame_index` (0 = top frame),
    /// exposing its local variables and `this`.
    pub fn eval_in_frame(&mut self, frame_index: usize, expr: &str) -> Result<Value, JsError> {
        let prev_in_pause = self.debugger.as_ref().is_some_and(|d| d.in_pause);
        if let Some(dbg) = self.debugger.as_mut() {
            dbg.in_pause = true;
        }
        let res = if frame_index < self.frames.len() {
            let fi = self.frames.len() - 1 - frame_index;
            let code = self.frames[fi].code.clone();
            let reg_base = self.frames[fi].reg_base as usize;
            let env_id = self.frames[fi].env;
            let this_val = self.frames[fi].this.clone();

            let mut param_names: Vec<String> = Vec::new();
            let mut param_vals: Vec<Value> = Vec::new();
            for &(atom, slot) in &code.local_names {
                let name = self.interner.atom_string(atom);
                if name.is_empty() || !is_simple_ident(&name) || param_names.contains(&name) {
                    continue;
                }
                let val = if slot & REG_FLAG != 0 {
                    let r = (slot & !REG_FLAG) as usize;
                    self.heap.reg_stack.get(reg_base + r).and_then(|o| o.clone()).unwrap_or(Value::Undefined)
                } else if env_id != self.global_env {
                    let ei = (env_id.0 as usize).min(self.heap.envs.len().saturating_sub(1));
                    self.heap.envs.get(ei).and_then(|e| e.slot(slot as usize)).and_then(|o| o.clone()).unwrap_or(Value::Undefined)
                } else {
                    Value::Undefined
                };
                param_names.push(name);
                param_vals.push(val);
            }
            let wrapper = format!("(function({}) {{ return ({}); }})", param_names.join(", "), expr);
            match self.eval(&wrapper, "<devtools-eval>") {
                Ok(func) => self.call(&func, &this_val, &param_vals),
                Err(_) => self.eval(expr, "<devtools-eval>"),
            }
        } else {
            self.eval(expr, "<devtools-eval>")
        };
        if let Some(dbg) = self.debugger.as_mut() {
            dbg.in_pause = prev_in_pause;
        }
        res
    }

    /// Interpreter hook: checks pause request, `debugger` statement, breakpoints, and stepping.
    #[inline(never)]
    pub(crate) fn debug_check(&mut self, op_is_debugger: bool) {
        let Some(dbg) = self.debugger.as_ref() else {
            return;
        };
        if dbg.in_pause {
            return;
        }
        let depth = self.frames.len();
        if depth == 0 {
            return;
        }
        let frame = &self.frames[depth - 1];
        let url = &frame.code.source.name;
        if self.is_native_source(url) || url == "<prelude>" || url.starts_with("<devtools") {
            return;
        }

        let pc = frame.pc.saturating_sub(1);
        let pos = frame.code.pos_at(pc);
        let (line, _col) = frame.code.source.line_col(pos);
        let url_owned = url.clone();

        let pause_req = dbg.pause_requested.swap(false, Ordering::Relaxed);
        let mut reason: Option<PauseReason> = None;
        let mut bp_candidates: Vec<(u32, Option<String>)> = Vec::new();

        if op_is_debugger {
            reason = Some(PauseReason::DebuggerStatement);
        } else if pause_req {
            reason = Some(PauseReason::PauseRequest);
        } else {
            // Check stepping modes first.
            let step_hit = match &dbg.step_mode {
                StepMode::Continue => false,
                StepMode::StepInto { last_file, last_line } => url_owned != *last_file || line != *last_line,
                StepMode::StepOver { target_depth, last_file, last_line } => {
                    depth <= *target_depth && (url_owned != *last_file || line != *last_line || depth < *target_depth)
                }
                StepMode::StepOut { target_depth } => depth < *target_depth,
            };
            if step_hit {
                reason = Some(PauseReason::Step);
            } else if !dbg.breakpoints.is_empty() {
                let already_hit = dbg.last_hit.as_ref().is_some_and(|(f, l, d)| f == &url_owned && *l == line && *d == depth);
                if !already_hit {
                    for bp in &dbg.breakpoints {
                        if bp.enabled && bp.line == line && url_matches(&bp.url, &url_owned) {
                            bp_candidates.push((bp.id, bp.condition.clone()));
                        }
                    }
                }
            }
        }

        let checked_bp = !bp_candidates.is_empty();
        if reason.is_none() && checked_bp {
            for (bp_id, cond) in bp_candidates {
                let passes = match cond {
                    None => true,
                    Some(c) if c.trim().is_empty() => true,
                    Some(c) => self.eval_in_frame(0, &c).map(|v| self.to_boolean(&v)).unwrap_or(false),
                };
                if passes {
                    reason = Some(PauseReason::Breakpoint(bp_id));
                    break;
                }
            }
        }

        if let Some(dbg) = self.debugger.as_mut() {
            if reason.is_none() {
                if checked_bp {
                    // Remember we already evaluated breakpoints on this line entry.
                    dbg.last_hit = Some((url_owned, line, depth));
                } else if let Some((ref f, l, d)) = dbg.last_hit {
                    if f != &url_owned || l != line || d != depth {
                        dbg.last_hit = None;
                    }
                }
                return;
            }
            dbg.last_hit = Some((url_owned.clone(), line, depth));
        }

        if let Some(reason) = reason {
            self.trigger_pause(reason, url_owned, line, depth);
        }
    }

    /// Called when an exception is about to unwind, if debugger is active.
    #[inline(never)]
    pub(crate) fn debug_on_throw(&mut self, err: &Value) {
        let should_pause = self.debugger.as_ref().is_some_and(|d| !d.in_pause && d.pause_on_exceptions);
        if !should_pause || self.frames.is_empty() {
            return;
        }
        let depth = self.frames.len();
        let frame = &self.frames[depth - 1];
        let url = frame.code.source.name.clone();
        if self.is_native_source(&url) || url == "<prelude>" || url.starts_with("<devtools") {
            return;
        }
        let pc = frame.pc.saturating_sub(1);
        let pos = frame.code.pos_at(pc);
        let (line, _) = frame.code.source.line_col(pos);
        let msg = self.inspect(err, 0);
        self.trigger_pause(PauseReason::Exception(msg), url, line, depth);
    }

    fn trigger_pause(&mut self, reason: PauseReason, file: String, line: u32, depth: usize) {
        let frames = self.call_stack();
        let locals = self.frame_locals(0);
        let event = PauseEvent { reason, frames, locals };

        let mut handler = match self.debugger.as_mut() {
            Some(dbg) => {
                dbg.in_pause = true;
                dbg.handler.take()
            }
            None => return,
        };

        let action = if let Some(ref mut h) = handler {
            h(self, event)
        } else {
            DebugAction::Resume
        };

        if let Some(dbg) = self.debugger.as_mut() {
            dbg.in_pause = false;
            if dbg.handler.is_none() {
                dbg.handler = handler;
            }
            dbg.step_mode = match action {
                DebugAction::Resume => StepMode::Continue,
                DebugAction::StepInto => StepMode::StepInto { last_file: file, last_line: line },
                DebugAction::StepOver => StepMode::StepOver { target_depth: depth, last_file: file, last_line: line },
                DebugAction::StepOut => StepMode::StepOut { target_depth: depth },
            };
        }
    }

    /// Emits a pre-formatted line directly through the console sink (respecting group indent).
    pub(crate) fn console_emit_raw(&mut self, level: ConsoleLevel, text: &str) {
        let indent = "  ".repeat(self.console_state.group_depth.min(16));
        let line = if indent.is_empty() {
            text.to_string()
        } else {
            text.lines().map(|l| format!("{indent}{l}")).collect::<Vec<_>>().join("\n")
        };
        match self.console_sink.take() {
            Some(mut sink) => {
                sink(level, &line);
                if self.console_sink.is_none() {
                    self.console_sink = Some(sink);
                }
            }
            None => eprintln!("{}", line),
        }
    }
}

fn url_matches(bp_url: &str, script_url: &str) -> bool {
    if bp_url == script_url {
        return true;
    }
    if !bp_url.is_empty() && script_url.ends_with(bp_url) {
        return true;
    }
    false
}

fn js_type_name(v: &Value) -> &'static str {
    match v {
        Value::Undefined => "undefined",
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::BigInt(_) => "bigint",
        Value::String(_) => "string",
        Value::Symbol(_) => "symbol",
        Value::Object(_) => "object",
    }
}

fn is_simple_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else { return false };
    if !(first.is_ascii_alphabetic() || first == '_' || first == '$') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[test]
    fn debugger_statement_and_locals() {
        let mut rt = Runtime::new();
        let captured: Rc<RefCell<Vec<(PauseReason, Vec<CallFrameInfo>, Vec<LocalVar>, String)>>> = Rc::default();
        let cap = captured.clone();
        rt.set_debug_handler(move |rt, ev| {
            let evaled = rt.eval_in_frame(0, "a + b").map(|v| rt.to_string(&v)).unwrap_or_default();
            cap.borrow_mut().push((ev.reason, ev.frames, ev.locals, evaled));
            DebugAction::Resume
        });
        let src = "function add(a, b) {\n  let sum = a + b;\n  debugger;\n  return sum;\n}\nadd(19, 23);";
        let res = rt.eval(src, "test.js").unwrap();
        assert_eq!(res.as_number(), Some(42.0));
        let hits = captured.borrow();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, PauseReason::DebuggerStatement);
        assert_eq!(hits[0].1[0].function_name, "add");
        assert_eq!(hits[0].1[0].line, 3);
        assert!(hits[0].2.iter().any(|v| v.name == "sum" && v.value == "42"));
        assert_eq!(hits[0].3, "42");
        assert!(rt.scripts().iter().any(|s| s.url == "test.js" && s.line_count == 6));
    }

    #[test]
    fn line_breakpoint_and_step_over() {
        let mut rt = Runtime::new();
        let lines: Rc<RefCell<Vec<(PauseReason, u32)>>> = Rc::default();
        let l = lines.clone();
        let bp_id = rt.set_breakpoint("step.js", 2, None);
        rt.set_debug_handler(move |_rt, ev| {
            let line = ev.frames[0].line;
            let n = l.borrow().len();
            l.borrow_mut().push((ev.reason, line));
            if n < 2 { DebugAction::StepOver } else { DebugAction::Resume }
        });
        let src = "let x = 1;\nlet y = x + 2;\nlet z = y * 3;\nz;";
        let res = rt.eval(src, "step.js").unwrap();
        assert_eq!(res.as_number(), Some(9.0));
        let hits = lines.borrow();
        assert_eq!(hits.len(), 3);
        assert_eq!(hits[0], (PauseReason::Breakpoint(bp_id), 2));
        assert_eq!(hits[1], (PauseReason::Step, 3));
        assert_eq!(hits[2], (PauseReason::Step, 4));
    }

    #[test]
    fn conditional_breakpoint_and_console_apis() {
        let mut rt = Runtime::new();
        let logs: Rc<RefCell<Vec<(ConsoleLevel, String)>>> = Rc::default();
        let lg = logs.clone();
        rt.set_console_sink(move |lvl, s| lg.borrow_mut().push((lvl, s.to_string())));

        let hits: Rc<RefCell<Vec<String>>> = Rc::default();
        let h = hits.clone();
        rt.set_breakpoint("cond.js", 2, Some("i === 3".into()));
        rt.set_debug_handler(move |rt, _ev| {
            if let Ok(v) = rt.eval_in_frame(0, "i") {
                h.borrow_mut().push(rt.to_string(&v));
            }
            DebugAction::Resume
        });
        rt.eval("for (let i = 0; i < 5; i++) {\n  console.count('loop');\n}", "cond.js").unwrap();
        assert_eq!(&*hits.borrow(), &["3"]);

        rt.disable_debugger();
        rt.eval(
            r#"
            console.log("hello %s %d", "world", 42);
            console.group("G");
            console.time("t");
            console.timeEnd("t");
            console.groupEnd();
            console.table([{ a: 1, b: "x" }, { a: 2, b: "y" }]);
            console.trace("here");
            "#,
            "console.js",
        ).unwrap();
        let out: Vec<String> = logs.borrow().iter().map(|(_, s)| s.clone()).collect();
        assert!(out.iter().any(|s| s == "loop: 5"));
        assert!(out.iter().any(|s| s == "hello world 42"));
        assert!(out.iter().any(|s| s.contains("▾ G")));
        assert!(out.iter().any(|s| s.contains("t:") && s.contains("ms")));
        assert!(out.iter().any(|s| s.contains("(index)") && s.contains("| 0")));
        assert!(out.iter().any(|s| s.contains("Trace: here") && s.contains("console.js")));
    }
}
