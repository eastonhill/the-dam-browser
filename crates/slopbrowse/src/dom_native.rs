//! Native Rust implementations of the hottest DOM primitives (`Event`,
//! `CustomEvent`, `EventTarget` listener storage and fast-path `dispatchEvent`).
//!
//! Moving these out of interpreted `prelude.js` eliminates per-dispatch
//! `WeakMap`/`Map` lookups, JS `Event` object construction, JS array path
//! wrapping, and `Function.prototype.call` bounce frames while preserving
//! exact DOM / WebIDL semantics and falling back to `prelude.js` for shadow
//! DOM, capture passes, activation behaviors, and legacy handler attributes.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use slop_html::{Document, Namespace, NodeData, NodeId};
use slop_js::value::PropKey;
use slop_js::{HostHooks, JsStr, ObjectShape, PropertyKey, RootId, Runtime, Value};

use super::State;

pub(super) struct EventData {
    pub event_type: JsStr,
    pub bubbles: bool,
    pub cancelable: bool,
    pub composed: bool,
    pub default_prevented: bool,
    pub is_trusted: bool,
    pub ua_dispatch: bool,
    pub stop: bool,
    pub stop_now: bool,
    pub passive: bool,
    pub initialized: bool,
    pub dispatching: bool,
    pub no_activation: bool,
    pub event_phase: u8,
    pub time_stamp: f64,
    pub target: Value,
    pub current_target: Value,
    pub origin: Value,
    pub load_target: Value,
    /// Explicit JS path array set via `_path` in the JS fallback dispatcher.
    pub path_val: Value,
    /// Lazy path storage for the Rust fast-path dispatcher (materialized into
    /// a JS Array only if `composedPath()` or `_path` is actually read).
    pub path_nodes: Vec<Value>,
}

fn trace_event_data(data: &dyn Any, visit: &mut dyn FnMut(&Value)) {
    if let Some(cell) = data.downcast_ref::<RefCell<EventData>>() {
        if let Ok(ev) = cell.try_borrow() {
            visit(&ev.target);
            visit(&ev.current_target);
            visit(&ev.origin);
            visit(&ev.load_target);
            visit(&ev.path_val);
            for v in &ev.path_nodes {
                visit(v);
            }
        }
    }
}

pub(super) struct ListenerEntry {
    pub callback: Value,
    pub capture: bool,
    pub once: bool,
    pub passive: bool,
    pub removed: Cell<bool>,
    /// When it was added, from LISTENER_SEQ: a dispatch that took its
    /// list before this skips it (DOM §2.10 "inner invoke" clones the list).
    pub seq: u64,
}

thread_local! {
    static LISTENER_SEQ: Cell<u64> = const { Cell::new(0) };
}

pub(super) struct TargetHost {
    pub listeners: RefCell<HashMap<String, Vec<Rc<ListenerEntry>>>>,
}

fn trace_target_host(data: &dyn Any, visit: &mut dyn FnMut(&Value)) {
    if let Some(host) = data.downcast_ref::<TargetHost>() {
        if let Ok(map) = host.listeners.try_borrow() {
            for list in map.values() {
                for entry in list {
                    visit(&entry.callback);
                }
            }
        }
    }
}

struct NativeEventEnv {
    state: Rc<State>,
    any_handler_values: Cell<bool>,
    any_frame_realms: Cell<bool>,
    capture_listener_count: Cell<usize>,
    type_listener_counts: RefCell<std::collections::HashMap<String, usize>>,
    wrappers: Cell<Option<RootId>>,
    wrap_fn: Cell<Option<RootId>>,
    report_error_fn: Cell<Option<RootId>>,
    win_event_box: Cell<Option<RootId>>,
    is_trusted_getter: Cell<Option<RootId>>,
    /// Single-entry cache for `"on" + lower_type` -> `PropKey` to avoid per-dispatch `format!` and interner lookups.
    on_key_cache: RefCell<Option<(String, PropKey)>>,
}

impl NativeEventEnv {
    fn new(state: Rc<State>) -> Rc<Self> {
        Rc::new(Self {
            state,
            any_handler_values: Cell::new(false),
            any_frame_realms: Cell::new(false),
            capture_listener_count: Cell::new(0),
            type_listener_counts: RefCell::new(std::collections::HashMap::new()),
            wrappers: Cell::new(None),
            wrap_fn: Cell::new(None),
            report_error_fn: Cell::new(None),
            win_event_box: Cell::new(None),
            is_trusted_getter: Cell::new(None),
            on_key_cache: RefCell::new(None),
        })
    }

    #[inline]
    fn on_prop_key(&self, rt: &mut Runtime, ev_type: &str) -> PropKey {
        if let Some((ref cached_ty, key)) = *self.on_key_cache.borrow() {
            if cached_ty == ev_type {
                return key;
            }
        }
        let lower = if ev_type.starts_with("webkit") {
            ev_type.to_ascii_lowercase()
        } else {
            ev_type.to_string()
        };
        let on_name = format!("on{lower}");
        let key = rt.property_key(&PropertyKey::String(JsStr::new(&on_name)));
        *self.on_key_cache.borrow_mut() = Some((ev_type.to_string(), key));
        key
    }

    fn get_win_event(&self, rt: &Runtime) -> Value {
        self.win_event_box
            .get()
            .and_then(|id| rt.fast_array_get(&rt.rooted(id), 0))
            .unwrap_or(Value::Undefined)
    }

    fn set_win_event(&self, rt: &mut Runtime, v: Value) {
        if let Some(id) = self.win_event_box.get() {
            let box_v = rt.rooted(id);
            rt.fast_array_set(&box_v, 0, v);
        }
    }

    fn report_error(&self, rt: &mut Runtime, err: Value) {
        if let Some(id) = self.report_error_fn.get() {
            let f = rt.rooted(id);
            let _ = rt.call_value(&f, &Value::Undefined, &[err]);
        }
    }

    fn wrap_node(&self, rt: &mut Runtime, id: NodeId) -> Result<Value, Value> {
        if let Some(wr_id) = self.wrappers.get() {
            let wrappers = rt.rooted(wr_id);
            if let Some(w) = rt.fast_array_get(&wrappers, id) {
                if !w.is_undefined() && !w.is_null() {
                    return Ok(w);
                }
            }
        }
        if let Some(wf_id) = self.wrap_fn.get() {
            let wrap_fn = rt.rooted(wf_id);
            return rt.call_value(&wrap_fn, &Value::Undefined, &[Value::Number(id as f64)]);
        }
        Ok(Value::Null)
    }
}

fn event_data(rt: &mut Runtime, v: &Value) -> Result<Rc<RefCell<EventData>>, Value> {
    rt.host_data::<RefCell<EventData>>(v)
        .ok_or_else(|| rt.throw_type_error("Illegal invocation"))
}

fn is_legacy_event_type(t: &str) -> bool {
    matches!(t, "animationend" | "animationiteration" | "animationstart" | "transitionend")
}

fn init_event_instance(
    rt: &mut Runtime,
    env: &NativeEventEnv,
    this: &Value,
    args: &[Value],
    ctor_name: &str,
) -> Result<(), Value> {
    if !rt.is_constructing() {
        return Err(rt.throw_type_error(&format!(
            "Failed to construct '{ctor_name}': Please use the 'new' operator, this DOM object constructor cannot be called as a function."
        )));
    }
    if args.is_empty() {
        return Err(rt.throw_type_error(&format!(
            "Failed to construct '{ctor_name}': 1 argument required, but only 0 present."
        )));
    }
    let event_type = match &args[0] {
        Value::String(s) => s.clone(),
        other => rt.to_js_string(other)?,
    };
    let (bubbles, cancelable, composed) = match args.get(1) {
        Some(init) if !init.is_nullish() => {
            let b = rt.get_prop_raw(init, "bubbles")?;
            let c = rt.get_prop_raw(init, "cancelable")?;
            let m = rt.get_prop_raw(init, "composed")?;
            (rt.to_bool(&b), rt.to_bool(&c), rt.to_bool(&m))
        }
        _ => (false, false, false),
    };
    // HR Time Level 2 §5: coarsen Event.timeStamp to at least 5 microseconds.
    let raw_ms = env.state.started.elapsed().as_secs_f64() * 1000.0;
    let time_stamp = (raw_ms * 200.0).floor() / 200.0;
    let data = Rc::new(RefCell::new(EventData {
        event_type,
        bubbles,
        cancelable,
        composed,
        default_prevented: false,
        is_trusted: false,
        ua_dispatch: false,
        stop: false,
        stop_now: false,
        passive: false,
        initialized: true,
        dispatching: false,
        no_activation: false,
        event_phase: 0,
        time_stamp,
        target: Value::Null,
        current_target: Value::Null,
        origin: Value::Null,
        load_target: Value::Null,
        path_val: Value::Null,
        path_nodes: Vec::new(),
    }));
    rt.set_host_data_traced(this, data, trace_event_data);
    if let Some(g_id) = env.is_trusted_getter.get() {
        let g = rt.rooted(g_id);
        rt.define_accessor_with(this, "isTrusted", g, None, true, false);
    }
    Ok(())
}

fn target_host_get_or_init(rt: &mut Runtime, target: &Value) -> Option<Rc<TargetHost>> {
    if let Some(h) = rt.host_data::<TargetHost>(target) {
        return Some(h);
    }
    if target.as_object().is_none() {
        return None;
    }
    let h = Rc::new(TargetHost { listeners: RefCell::new(HashMap::new()) });
    rt.set_host_data_traced(target, h.clone(), trace_target_host);
    Some(h)
}

fn remove_listener_entry(
    rt: &Runtime,
    env: &NativeEventEnv,
    host: &TargetHost,
    ty: &str,
    callback: &Value,
    capture: bool,
) -> bool {
    let mut map = host.listeners.borrow_mut();
    let Some(list) = map.get_mut(ty) else { return false };
    let pos = list.iter().position(|e| e.capture == capture && rt.strict_equal(&e.callback, callback));
    if let Some(i) = pos {
        let entry = list.remove(i);
        entry.removed.set(true);
        if capture {
            let c = env.capture_listener_count.get();
            if c > 0 {
                env.capture_listener_count.set(c - 1);
            }
        }
        let mut counts = env.type_listener_counts.borrow_mut();
        if let Some(cnt) = counts.get_mut(ty) {
            if *cnt > 1 {
                *cnt -= 1;
            } else {
                counts.remove(ty);
            }
        }
        true
    } else {
        false
    }
}

fn invoke_listener_entry(
    rt: &mut Runtime,
    env: &NativeEventEnv,
    target: &Value,
    target_host: &TargetHost,
    ty: &str,
    entry: &Rc<ListenerEntry>,
    event: &Value,
    ev_rc: &Rc<RefCell<EventData>>,
    in_shadow: bool,
    outer_win_event: Option<&Value>,
    can_microtask: &mut bool,
) -> Result<(), Value> {
    if entry.once {
        remove_listener_entry(rt, env, target_host, ty, &entry.callback, entry.capture);
    }
    ev_rc.borrow_mut().passive = entry.passive;

    let saved_local = if outer_win_event.is_none() {
        let prev = env.get_win_event(rt);
        if !in_shadow {
            env.set_win_event(rt, event.clone());
        }
        Some(prev)
    } else {
        None
    };

    let call_res = if rt.is_function(&entry.callback) {
        rt.call_value(&entry.callback, target, std::slice::from_ref(event))
    } else if entry.callback.is_object() {
        match rt.get_prop_raw(&entry.callback, "handleEvent") {
            Ok(handler) => {
                if !rt.is_function(&handler) {
                    Err(rt.throw_type_error(
                        "Failed to execute 'handleEvent': the listener's handleEvent is not a function.",
                    ))
                } else {
                    rt.call_value(&handler, &entry.callback, std::slice::from_ref(event))
                }
            }
            Err(e) => Err(e),
        }
    } else {
        Ok(Value::Undefined)
    };

    ev_rc.borrow_mut().passive = false;
    if *can_microtask && !rt.microtask_checkpoint() {
        *can_microtask = false;
    }
    if let Err(err) = call_res {
        if rt.is_terminated() {
            if let Some(prev) = saved_local {
                env.set_win_event(rt, prev);
            }
            return Err(err);
        }
        if let Some(prev) = outer_win_event {
            env.set_win_event(rt, prev.clone());
        } else if let Some(prev) = &saved_local {
            env.set_win_event(rt, prev.clone());
        }
        env.report_error(rt, err);
        if outer_win_event.is_some() && !in_shadow {
            env.set_win_event(rt, event.clone());
        }
    } else if let Some(prev) = saved_local {
        env.set_win_event(rt, prev);
    }
    Ok(())
}

/// Installs native Event / CustomEvent / EventTarget helpers onto `dom`.
pub(super) fn install(rt: &mut Runtime, dom_obj: &Value, state: &Rc<State>) {
    let env = NativeEventEnv::new(state.clone());

    let env_init = env.clone();
    let init_fn = rt.new_function("initNativeEvents", 0, move |rt, _this, _args| {
        let out = rt.new_object();

        // Shared own `isTrusted` getter (non-configurable, enumerable on instances).
        let is_trusted_getter = rt.new_function("get isTrusted", 0, |rt, this, _args| {
            let trusted = rt.host_data::<RefCell<EventData>>(&this).is_some_and(|d| d.borrow().is_trusted);
            Ok(Value::Bool(trusted))
        });
        let g_root = rt.root(is_trusted_getter);
        env_init.is_trusted_getter.set(Some(g_root));

        // ---- Event constructor ----
        let env_ev = env_init.clone();
        let event_ctor = rt.new_constructor("Event", 1, move |rt, this, args| {
            init_event_instance(rt, &env_ev, &this, args, "Event")?;
            Ok(this)
        });
        let event_proto = rt.get_prop_raw(&event_ctor, "prototype")?;

        // Event constants on both constructor and prototype.
        for (i, name) in ["NONE", "CAPTURING_PHASE", "AT_TARGET", "BUBBLING_PHASE"].iter().enumerate() {
            let v = Value::Number(i as f64);
            rt.define_property(&event_proto, name, v.clone(), false, true, false);
            rt.define_property(&event_ctor, name, v, true, true, true);
        }

        // Event.prototype readonly getters.
        macro_rules! ev_getter {
            ($name:expr, $body:expr) => {{
                let g = rt.new_function(concat!("get ", $name), 0, move |rt, this, _args| {
                    let rc = event_data(rt, &this)?;
                    let ev = rc.borrow();
                    let f: fn(&EventData) -> Value = $body;
                    Ok(f(&ev))
                });
                rt.define_accessor_with(&event_proto, $name, g, None, false, true);
            }};
        }
        ev_getter!("type", |ev| Value::String(ev.event_type.clone()));
        ev_getter!("target", |ev| ev.target.clone());
        ev_getter!("currentTarget", |ev| ev.current_target.clone());
        ev_getter!("eventPhase", |ev| Value::Number(ev.event_phase as f64));
        ev_getter!("bubbles", |ev| Value::Bool(ev.bubbles));
        ev_getter!("cancelable", |ev| Value::Bool(ev.cancelable));
        ev_getter!("composed", |ev| Value::Bool(ev.composed));
        ev_getter!("defaultPrevented", |ev| Value::Bool(ev.default_prevented));
        ev_getter!("timeStamp", |ev| Value::Number(ev.time_stamp));
        ev_getter!("srcElement", |ev| ev.target.clone());

        // returnValue getter/setter.
        let rv_get = rt.new_function("get returnValue", 0, |rt, this, _args| {
            let rc = event_data(rt, &this)?;
            Ok(Value::Bool(!rc.borrow().default_prevented))
        });
        let rv_set = rt.new_function("set returnValue", 1, |rt, this, args| {
            let v = args.first().is_some_and(|v| rt.to_bool(v));
            if !v {
                let rc = event_data(rt, &this)?;
                let mut ev = rc.borrow_mut();
                if ev.cancelable && !ev.passive {
                    ev.default_prevented = true;
                }
            }
            Ok(Value::Undefined)
        });
        rt.define_accessor_with(&event_proto, "returnValue", rv_get, Some(rv_set), false, true);

        // cancelBubble getter/setter.
        let cb_get = rt.new_function("get cancelBubble", 0, |rt, this, _args| {
            let rc = event_data(rt, &this)?;
            Ok(Value::Bool(rc.borrow().stop))
        });
        let cb_set = rt.new_function("set cancelBubble", 1, |rt, this, args| {
            let v = args.first().is_some_and(|v| rt.to_bool(v));
            if v {
                let rc = event_data(rt, &this)?;
                rc.borrow_mut().stop = true;
            }
            Ok(Value::Undefined)
        });
        rt.define_accessor_with(&event_proto, "cancelBubble", cb_get, Some(cb_set), false, true);

        // Methods on Event.prototype.
        rt.define_method(&event_proto, "preventDefault", 0, |rt, this, _args| {
            let rc = event_data(rt, &this)?;
            let mut ev = rc.borrow_mut();
            if ev.cancelable && !ev.passive {
                ev.default_prevented = true;
            }
            Ok(Value::Undefined)
        });
        rt.define_method(&event_proto, "stopPropagation", 0, |rt, this, _args| {
            let rc = event_data(rt, &this)?;
            rc.borrow_mut().stop = true;
            Ok(Value::Undefined)
        });
        rt.define_method(&event_proto, "stopImmediatePropagation", 0, |rt, this, _args| {
            let rc = event_data(rt, &this)?;
            let mut ev = rc.borrow_mut();
            ev.stop = true;
            ev.stop_now = true;
            Ok(Value::Undefined)
        });
        rt.define_method(&event_proto, "composedPath", 0, |rt, this, _args| {
            let rc = event_data(rt, &this)?;
            let (has_ct, nodes, path_val) = {
                let ev = rc.borrow();
                (!ev.current_target.is_null() && !ev.current_target.is_undefined(), ev.path_nodes.clone(), ev.path_val.clone())
            };
            if !has_ct {
                return Ok(rt.new_array(Vec::new()));
            }
            if !nodes.is_empty() {
                return Ok(rt.new_array(nodes));
            }
            if rt.is_array_value(&path_val) {
                let slice_fn = rt.get_prop_raw(&path_val, "slice")?;
                return rt.call_value(&slice_fn, &path_val, &[]);
            }
            Ok(rt.new_array(Vec::new()))
        });
        rt.define_method(&event_proto, "initEvent", 1, |rt, this, args| {
            if args.is_empty() {
                return Err(rt.throw_type_error(
                    "Failed to execute 'initEvent' on 'Event': 1 argument required, but only 0 present.",
                ));
            }
            let rc = event_data(rt, &this)?;
            if rc.borrow().dispatching {
                return Ok(Value::Undefined);
            }
            let ty = match &args[0] {
                Value::String(s) => s.clone(),
                other => rt.to_js_string(other)?,
            };
            let bubbles = args.get(1).is_some_and(|v| rt.to_bool(v));
            let cancelable = args.get(2).is_some_and(|v| rt.to_bool(v));
            let mut ev = rc.borrow_mut();
            ev.initialized = true;
            ev.stop = false;
            ev.stop_now = false;
            ev.default_prevented = false;
            ev.is_trusted = false;
            ev.ua_dispatch = false;
            ev.target = Value::Null;
            ev.event_type = ty;
            ev.bubbles = bubbles;
            ev.cancelable = cancelable;
            Ok(Value::Undefined)
        });

        // Internal `_stop`, `_stopNow`, `_passive`, `_path`, `_origin`,
        // `_noActivation`, `_loadTarget` accessors on Event.prototype.
        macro_rules! internal_prop {
            ($key:expr, $get:expr, $set:expr) => {{
                let g = rt.new_function(concat!("get ", $key), 0, move |rt, this, _args| {
                    let Some(rc) = rt.host_data::<RefCell<EventData>>(&this) else {
                        return Ok(Value::Undefined);
                    };
                    let f: fn(&mut Runtime, &EventData) -> Value = $get;
                    let ev = rc.borrow();
                    Ok(f(rt, &ev))
                });
                let s = rt.new_function(concat!("set ", $key), 1, move |rt, this, args| {
                    let v = args.first().cloned().unwrap_or(Value::Undefined);
                    if let Some(rc) = rt.host_data::<RefCell<EventData>>(&this) {
                        let f: fn(&Runtime, &mut EventData, Value) = $set;
                        f(rt, &mut rc.borrow_mut(), v);
                    } else {
                        rt.define_property(&this, $key, v, true, false, true);
                    }
                    Ok(Value::Undefined)
                });
                rt.define_accessor_with(&event_proto, $key, g, Some(s), false, true);
            }};
        }
        internal_prop!("_stop", |_rt, ev| Value::Bool(ev.stop), |rt, ev, v| ev.stop = rt.to_bool(&v));
        internal_prop!("_stopNow", |_rt, ev| Value::Bool(ev.stop_now), |rt, ev, v| ev.stop_now = rt.to_bool(&v));
        internal_prop!("_passive", |_rt, ev| Value::Bool(ev.passive), |rt, ev, v| ev.passive = rt.to_bool(&v));
        internal_prop!(
            "_path",
            |rt, ev| {
                if !ev.path_nodes.is_empty() {
                    rt.new_array(ev.path_nodes.clone())
                } else {
                    ev.path_val.clone()
                }
            },
            |_rt, ev, v| {
                ev.path_nodes.clear();
                ev.path_val = v;
            }
        );
        internal_prop!("_origin", |_rt, ev| ev.origin.clone(), |_rt, ev, v| ev.origin = v);
        internal_prop!(
            "_noActivation",
            |_rt, ev| Value::Bool(ev.no_activation),
            |rt, ev, v| ev.no_activation = rt.to_bool(&v)
        );
        internal_prop!("_loadTarget", |_rt, ev| ev.load_target.clone(), |_rt, ev, v| ev.load_target = v);

        // ---- CustomEvent constructor (inherits Event directly in Rust!) ----
        let env_ce = env_init.clone();
        let custom_ctor = rt.new_constructor("CustomEvent", 1, move |rt, this, args| {
            init_event_instance(rt, &env_ce, &this, args, "CustomEvent")?;
            let detail = match args.get(1) {
                Some(init) if !init.is_nullish() => {
                    let d = rt.get_prop_raw(init, "detail")?;
                    if d.is_undefined() { Value::Null } else { d }
                }
                _ => Value::Null,
            };
            rt.define_property(&this, "detail", detail, true, true, true);
            Ok(this)
        });
        let custom_proto = rt.get_prop_raw(&custom_ctor, "prototype")?;
        rt.set_prototype(&custom_proto, &event_proto);
        rt.set_prototype(&custom_ctor, &event_ctor);
        rt.define_method(&custom_proto, "initCustomEvent", 1, |rt, this, args| {
            if args.is_empty() {
                return Err(rt.throw_type_error(
                    "Failed to execute 'initCustomEvent' on 'CustomEvent': 1 argument required, but only 0 present.",
                ));
            }
            let rc = event_data(rt, &this)?;
            if rc.borrow().dispatching {
                return Ok(Value::Undefined);
            }
            let ty = match &args[0] {
                Value::String(s) => s.clone(),
                other => rt.to_js_string(other)?,
            };
            let bubbles = args.get(1).is_some_and(|v| rt.to_bool(v));
            let cancelable = args.get(2).is_some_and(|v| rt.to_bool(v));
            let detail = match args.get(3) {
                Some(d) if !d.is_undefined() => d.clone(),
                _ => Value::Null,
            };
            {
                let mut ev = rc.borrow_mut();
                ev.initialized = true;
                ev.stop = false;
                ev.stop_now = false;
                ev.default_prevented = false;
                ev.is_trusted = false;
                ev.ua_dispatch = false;
                ev.target = Value::Null;
                ev.event_type = ty;
                ev.bubbles = bubbles;
                ev.cancelable = cancelable;
            }
            rt.define_property(&this, "detail", detail, true, true, true);
            Ok(Value::Undefined)
        });

        // ---- evSet(event, key, value) ----
        let ev_set_fn = rt.new_function("evSet", 3, |rt, _this, args| {
            let Some(ev_obj) = args.first() else { return Ok(Value::Undefined) };
            let key = args.get(1).map(|v| rt.to_string(v)).unwrap_or_default();
            let val = args.get(2).cloned().unwrap_or(Value::Undefined);
            if let Some(rc) = rt.host_data::<RefCell<EventData>>(ev_obj) {
                let mut ev = rc.borrow_mut();
                match key.as_str() {
                    "type" => ev.event_type = rt.to_js_string(&val)?,
                    "bubbles" => ev.bubbles = rt.to_bool(&val),
                    "cancelable" => ev.cancelable = rt.to_bool(&val),
                    "composed" => ev.composed = rt.to_bool(&val),
                    "defaultPrevented" => ev.default_prevented = rt.to_bool(&val),
                    "target" => ev.target = val,
                    "currentTarget" => ev.current_target = val,
                    "eventPhase" => ev.event_phase = rt.to_number(&val) as u8,
                    "timeStamp" => ev.time_stamp = rt.to_number(&val),
                    "isTrusted" => {
                        let b = rt.to_bool(&val);
                        ev.is_trusted = b;
                        if b {
                            ev.ua_dispatch = true;
                        }
                    }
                    "stop" => ev.stop = rt.to_bool(&val),
                    "stopNow" => ev.stop_now = rt.to_bool(&val),
                    "passive" => ev.passive = rt.to_bool(&val),
                    "path" => {
                        ev.path_nodes.clear();
                        ev.path_val = val;
                    }
                    "origin" => ev.origin = val,
                    "noActivation" => ev.no_activation = rt.to_bool(&val),
                    "loadTarget" => ev.load_target = val,
                    "initialized" => ev.initialized = rt.to_bool(&val),
                    "dispatching" => ev.dispatching = rt.to_bool(&val),
                    _ => {}
                }
            } else {
                let _ = rt.set(ev_obj, &key, val);
            }
            Ok(Value::Undefined)
        });

        let ev_dispatching_fn = rt.new_function("evDispatching", 1, |rt, _this, args| {
            let d = args
                .first()
                .and_then(|v| rt.host_data::<RefCell<EventData>>(v))
                .is_some_and(|rc| rc.borrow().dispatching);
            Ok(Value::Bool(d))
        });

        // ---- Runtime hook binding (called once from prelude.js) ----
        let env_bind = env_init.clone();
        let bind_fn = rt.new_function("bindEventRuntime", 4, move |rt, _this, args| {
            if let Some(v) = args.first() {
                env_bind.wrappers.set(Some(rt.root(v.clone())));
            }
            if let Some(v) = args.get(1) {
                env_bind.wrap_fn.set(Some(rt.root(v.clone())));
            }
            if let Some(v) = args.get(2) {
                env_bind.report_error_fn.set(Some(rt.root(v.clone())));
            }
            if let Some(v) = args.get(3) {
                env_bind.win_event_box.set(Some(rt.root(v.clone())));
            }
            Ok(Value::Undefined)
        });

        let env_ahv = env_init.clone();
        let set_ahv_fn = rt.new_function("setAnyHandlerValues", 0, move |_rt, _this, _args| {
            env_ahv.any_handler_values.set(true);
            Ok(Value::Undefined)
        });

        let env_afr = env_init.clone();
        let set_afr_fn = rt.new_function("setAnyFrameRealms", 0, move |_rt, _this, _args| {
            env_afr.any_frame_realms.set(true);
            Ok(Value::Undefined)
        });

        // ---- Native listener storage helpers ----
        let env_add = env_init.clone();
        let add_listener_fn = rt.new_function("targetAddListener", 6, move |rt, _this, args| {
            let Some(target) = args.first() else { return Ok(Value::Bool(false)) };
            let Some(host) = target_host_get_or_init(rt, target) else { return Ok(Value::Bool(false)) };
            let ty = args.get(1).map(|v| rt.to_string(v)).unwrap_or_default();
            let cb = args.get(2).cloned().unwrap_or(Value::Undefined);
            let capture = args.get(3).is_some_and(|v| rt.to_bool(v));
            let once = args.get(4).is_some_and(|v| rt.to_bool(v));
            let passive = args.get(5).is_some_and(|v| rt.to_bool(v));
            let mut map = host.listeners.borrow_mut();
            let list = map.entry(ty.clone()).or_default();
            if list.iter().any(|e| e.capture == capture && rt.strict_equal(&e.callback, &cb)) {
                return Ok(Value::Bool(false));
            }
            list.push(Rc::new(ListenerEntry {
                callback: cb,
                capture,
                once,
                passive,
                removed: Cell::new(false),
                seq: LISTENER_SEQ.with(|c| { c.set(c.get() + 1); c.get() }),
            }));
            if capture {
                env_add.capture_listener_count.set(env_add.capture_listener_count.get() + 1);
            }
            *env_add.type_listener_counts.borrow_mut().entry(ty).or_insert(0) += 1;
            Ok(Value::Bool(true))
        });

        let env_rem = env_init.clone();
        let rem_listener_fn = rt.new_function("targetRemoveListener", 4, move |rt, _this, args| {
            let Some(target) = args.first() else { return Ok(Value::Bool(false)) };
            let Some(host) = rt.host_data::<TargetHost>(target) else { return Ok(Value::Bool(false)) };
            let ty = args.get(1).map(|v| rt.to_string(v)).unwrap_or_default();
            let cb = args.get(2).cloned().unwrap_or(Value::Undefined);
            let capture = args.get(3).is_some_and(|v| rt.to_bool(v));
            Ok(Value::Bool(remove_listener_entry(rt, &env_rem, &host, &ty, &cb, capture)))
        });

        let has_listeners_fn = rt.new_function("targetHasListeners", 2, |rt, _this, args| {
            let Some(target) = args.first() else { return Ok(Value::Bool(false)) };
            let Some(host) = rt.host_data::<TargetHost>(target) else { return Ok(Value::Bool(false)) };
            let ty = args.get(1).map(|v| rt.to_string(v)).unwrap_or_default();
            let has = host.listeners.borrow().get(&ty).is_some_and(|l| !l.is_empty());
            Ok(Value::Bool(has))
        });

        let has_non_passive_fn = rt.new_function("targetHasNonPassive", 2, |rt, _this, args| {
            let Some(target) = args.first() else { return Ok(Value::Bool(false)) };
            let Some(host) = rt.host_data::<TargetHost>(target) else { return Ok(Value::Bool(false)) };
            let ty = args.get(1).map(|v| rt.to_string(v)).unwrap_or_default();
            let has = host.listeners.borrow().get(&ty).is_some_and(|l| l.iter().any(|e| !e.passive));
            Ok(Value::Bool(has))
        });

        let env_cap = env_init.clone();
        let cap_count_fn = rt.new_function("captureListenerCount", 0, move |_rt, _this, _args| {
            Ok(Value::Number(env_cap.capture_listener_count.get() as f64))
        });

        let env_type_cnt = env_init.clone();
        let has_type_listeners_fn = rt.new_function("hasTypeListeners", 1, move |rt, _this, args| {
            let ty = args.first().map(|v| rt.to_string(v)).unwrap_or_default();
            Ok(Value::Bool(env_type_cnt.type_listener_counts.borrow().get(&ty).copied().unwrap_or(0) > 0))
        });

        // Native listener loop for the fallback `_invokeType` path (handles
        // capture, shadow DOM, multiple listeners, once, removed, handleEvent,
        // window.event, reportError, microtaskCheckpoint).
        let env_inv = env_init.clone();
        let invoke_listeners_fn = rt.new_function("invokeTargetListeners", 5, move |rt, _this, args| {
            let Some(target) = args.first() else { return Ok(Value::Undefined) };
            let Some(host) = rt.host_data::<TargetHost>(target) else { return Ok(Value::Undefined) };
            let ty = args.get(1).map(|v| rt.to_string(v)).unwrap_or_default();
            let Some(event) = args.get(2) else { return Ok(Value::Undefined) };
            let Some(ev_rc) = rt.host_data::<RefCell<EventData>>(event) else { return Ok(Value::Undefined) };
            let phase = args.get(3).map(|v| rt.to_number(v) as u8).unwrap_or(0);
            let in_shadow = args.get(4).is_some_and(|v| rt.to_bool(v));

            let snap: Vec<Rc<ListenerEntry>> = {
                let map = host.listeners.borrow();
                let Some(list) = map.get(&ty) else { return Ok(Value::Undefined) };
                if list.is_empty() {
                    return Ok(Value::Undefined);
                }
                list.clone()
            };

            let hook = args.get(5).filter(|v| rt.is_function(v)).cloned();
            // The listeners there were when the dispatch reached this target,
            // before its event handler ran.
            let max_seq = args.get(6).filter(|v| matches!(v, Value::Number(_))).map(|v| rt.to_number(v) as u64);
            ev_rc.borrow_mut().current_target = target.clone();
            let mut can_mt = true;
            for entry in &snap {
                if max_seq.is_some_and(|m| entry.seq > m) {
                    continue;
                }
                if ev_rc.borrow().stop_now {
                    break;
                }
                if entry.removed.get() {
                    continue;
                }
                if phase == 1 && !entry.capture {
                    continue;
                }
                if phase == 3 && entry.capture {
                    continue;
                }
                if let Some(ref hook_fn) = hook {
                    if entry.once {
                        remove_listener_entry(rt, &env_inv, &host, &ty, &entry.callback, entry.capture);
                    }
                    ev_rc.borrow_mut().passive = entry.passive;
                    let hook_args = [
                        target.clone(),
                        entry.callback.clone(),
                        event.clone(),
                        Value::Bool(in_shadow),
                    ];
                    let res = rt.call_value(hook_fn, &Value::Undefined, &hook_args);
                    ev_rc.borrow_mut().passive = false;
                    if let Err(e) = res {
                        if rt.is_terminated() {
                            return Err(e);
                        }
                    }
                    if can_mt && !rt.microtask_checkpoint() {
                        can_mt = false;
                    }
                } else {
                    invoke_listener_entry(
                        rt, &env_inv, target, &host, &ty, entry, event, &ev_rc, in_shadow, None, &mut can_mt,
                    )?;
                }
            }
            Ok(Value::Undefined)
        });

        // ---- Native `EventTarget.prototype.dispatchEvent` ----
        let env_disp = env_init.clone();
        let key_kind = rt.property_key(&PropertyKey::String(JsStr::new("_kind")));
        let key_id = rt.property_key(&PropertyKey::String(JsStr::new("_id")));
        let key_related_target = rt.property_key(&PropertyKey::String(JsStr::new("relatedTarget")));
        let dispatch_fn = rt.new_function("dispatchEvent", 1, move |rt, this, args| {
            let this = if this.is_nullish() { rt.global() } else { this };
            let event = args.first().cloned().unwrap_or(Value::Undefined);
            let Some(ev_rc) = rt.host_data::<RefCell<EventData>>(&event) else {
                return Err(rt.throw_type_error(
                    "Failed to execute 'dispatchEvent' on 'EventTarget': parameter 1 is not of type 'Event'.",
                ));
            };
            let (ev_type_str, bubbles, is_trusted, load_target) = {
                let mut ev = ev_rc.borrow_mut();
                if ev.dispatching || !ev.initialized {
                    return Err(rt.throw_dom_exception(
                        "InvalidStateError",
                        "The event is already being dispatched, or was not initialized.",
                    ));
                }
                if !ev.ua_dispatch {
                    ev.is_trusted = false;
                }
                ev.ua_dispatch = false;
                ev.dispatching = true;
                (
                    ev.event_type.to_rust_string(),
                    ev.bubbles,
                    ev.is_trusted,
                    ev.load_target.clone(),
                )
            };

            // Check fast-path preconditions: Element target, no shadow DOM,
            // no inline/property handlers, not click activation, not trusted
            // legacy animation/transition. Capture listeners are handled
            // directly in the native capture loop below.
            let fast_node_id = if !env_disp.any_handler_values.get()
                && !env_disp.any_frame_realms.get()
                && !env_disp.state.has_inline_on_attr.get()
                && ev_type_str != "click"
                && !(is_trusted && matches!(ev_type_str.as_str(), "mousedown" | "mouseup" | "dblclick"))
                && !(is_trusted && is_legacy_event_type(&ev_type_str))
                && !rt.fast_get_own_data_key(&event, key_related_target).is_some_and(|v| !v.is_nullish())
            {
                match (rt.fast_get_own_data_key(&this, key_kind), rt.fast_get_own_data_key(&this, key_id)) {
                    (Some(Value::Number(k)), Some(Value::Number(id))) if k == 1.0 && id >= 0.0 => Some(id as NodeId),
                    _ => None,
                }
            } else {
                None
            };

            if let Some(start_id) = fast_node_id {
                // Walk DOM parent pointers directly in Rust; bail out to JS
                // fallback if any node is a shadow root or has a shadow root.
                let mut node_ids: Vec<NodeId> = Vec::with_capacity(14);
                let mut root_is_doc = false;
                let mut has_shadow = false;
                {
                    let dom = env_disp.state.dom.borrow();
                    if start_id < dom.nodes.len() {
                        let mut cur = start_id;
                        loop {
                            if dom.is_shadow_root(cur) {
                                has_shadow = true;
                                break;
                            }
                            node_ids.push(cur);
                            let Some(p) = dom.parent(cur) else {
                                if matches!(dom.nodes[cur].data, NodeData::Document) {
                                    root_is_doc = true;
                                }
                                break;
                            };
                            if dom.shadow_root(p).is_some() {
                                has_shadow = true;
                                break;
                            }
                            cur = p;
                        }
                    } else {
                        has_shadow = true;
                    }
                }

                if !has_shadow && !node_ids.is_empty() {
                    let has_win = root_is_doc && ev_type_str != "load";
                    let mut path: Vec<Value> = Vec::with_capacity(node_ids.len() + usize::from(has_win));
                    path.push(this.clone());
                    for &nid in &node_ids[1..] {
                        match env_disp.wrap_node(rt, nid) {
                            Ok(w) => path.push(w),
                            Err(e) => {
                                let mut ev = ev_rc.borrow_mut();
                                ev.dispatching = false;
                                ev.stop = false;
                                ev.stop_now = false;
                                return Err(e);
                            }
                        }
                    }
                    if ev_type_str != "load" {
                        if has_win {
                            // Fast path: when no inline-frame realms exist and the root is the main
                            // Document (`Document::ROOT`), its `defaultView` is always `rt.global()`.
                            // Avoids invoking the JS `Document.prototype.defaultView` getter on every event!
                            if !env_disp.any_frame_realms.get() && node_ids.last() == Some(&slop_html::Document::ROOT) {
                                path.push(rt.global());
                            } else if let Some(last) = path.last()
                                && let Ok(view) = rt.get_prop_raw(last, "defaultView")
                                && view.is_object()
                            {
                                path.push(view);
                            } else {
                                path.push(rt.global());
                            }
                        } else if let Some(last) = path.last()
                            && matches!(rt.fast_get_own_data_key(last, key_kind), Some(Value::Number(k)) if k == 9.0)
                            && let Ok(view) = rt.get_prop_raw(last, "defaultView")
                            && view.is_object()
                        {
                            path.push(view);
                        }
                    }

                    let path_len = path.len();
                    {
                        let mut ev = ev_rc.borrow_mut();
                        ev.origin = this.clone();
                        ev.target = if !load_target.is_null() && !load_target.is_undefined() {
                            load_target.clone()
                        } else {
                            this.clone()
                        };
                        ev.path_val = Value::Null;
                        ev.path_nodes = path;
                    }

                    let on_key = env_disp.on_prop_key(rt, &ev_type_str);
                    let outer_win_event = env_disp.get_win_event(rt);
                    env_disp.set_win_event(rt, event.clone());

                    let mut can_mt = true;
                    let mut loop_err: Option<Value> = None;

                    if env_disp.capture_listener_count.get() > 0 {
                        'cap: for i in (0..path_len).rev() {
                            if ev_rc.borrow().stop {
                                break;
                            }
                            let cur = ev_rc.borrow().path_nodes[i].clone();
                            let Some(host) = rt.host_data::<TargetHost>(&cur) else {
                                continue;
                            };
                            let snap: Vec<Rc<ListenerEntry>> = {
                                let map = host.listeners.borrow();
                                let Some(list) = map.get(&ev_type_str) else { continue };
                                if !list.iter().any(|e| e.capture && !e.removed.get()) {
                                    continue;
                                }
                                list.clone()
                            };
                            {
                                let mut ev = ev_rc.borrow_mut();
                                ev.event_phase = if i == 0 { 2 } else { 1 };
                                ev.current_target = cur.clone();
                            }
                            for entry in &snap {
                                if ev_rc.borrow().stop_now {
                                    break;
                                }
                                if entry.removed.get() || !entry.capture {
                                    continue;
                                }
                                if let Err(e) = invoke_listener_entry(
                                    rt, &env_disp, &cur, &host, &ev_type_str, entry, &event, &ev_rc, false, Some(&outer_win_event), &mut can_mt,
                                ) {
                                    loop_err = Some(e);
                                    break 'cap;
                                }
                            }
                        }
                    }

                    if loop_err.is_none() {
                    'outer: for i in 0..path_len {
                        if ev_rc.borrow().stop {
                            break;
                        }
                        if i != 0 && !bubbles {
                            break;
                        }
                        let cur = ev_rc.borrow().path_nodes[i].clone();
                        let need_js_invoke = env_disp.any_handler_values.get()
                            || env_disp.state.has_inline_on_attr.get()
                            || rt.has_own_prop_key(&cur, on_key);
                        if need_js_invoke {
                            let lower_type = if ev_type_str.starts_with("webkit") {
                                ev_type_str.to_ascii_lowercase()
                            } else {
                                ev_type_str.clone()
                            };
                            let on_type = format!("on{lower_type}");
                            env_disp.set_win_event(rt, outer_win_event.clone());
                            {
                                let mut ev = ev_rc.borrow_mut();
                                ev.event_phase = if i == 0 { 2 } else { 3 };
                                ev.current_target = cur.clone();
                            }
                            let any_inline = env_disp.state.has_inline_on_attr.get();
                            let inv = rt.get_prop_raw(&cur, "_invoke");
                            if let Ok(inv_fn) = inv {
                                let args_inv = [
                                    event.clone(),
                                    Value::Number(3.0),
                                    Value::Bool(false),
                                    Value::Bool(any_inline),
                                    Value::str(&lower_type),
                                    Value::str(&on_type),
                                    Value::Undefined,
                                ];
                                if let Err(e) = rt.call_value(&inv_fn, &cur, &args_inv) {
                                    if rt.is_terminated() {
                                        loop_err = Some(e);
                                        break 'outer;
                                    }
                                }
                            }
                            env_disp.set_win_event(rt, event.clone());
                            continue;
                        }

                        let Some(host) = rt.host_data::<TargetHost>(&cur) else { continue };
                        let single_or_many = {
                            let map = host.listeners.borrow();
                            match map.get(&ev_type_str) {
                                None => None,
                                Some(list) if list.is_empty() => None,
                                Some(list) if list.len() == 1 => Some((Some(list[0].clone()), Vec::new())),
                                Some(list) => Some((None, list.clone())),
                            }
                        };
                        let Some((single, many)) = single_or_many else { continue };

                        if let Some(entry) = single {
                            if entry.removed.get() || entry.capture || ev_rc.borrow().stop_now {
                                continue;
                            }
                            {
                                let mut ev = ev_rc.borrow_mut();
                                ev.event_phase = if i == 0 { 2 } else { 3 };
                                ev.current_target = cur.clone();
                            }
                            if let Err(e) = invoke_listener_entry(
                                rt,
                                &env_disp,
                                &cur,
                                &host,
                                &ev_type_str,
                                &entry,
                                &event,
                                &ev_rc,
                                false,
                                Some(&outer_win_event),
                                &mut can_mt,
                            ) {
                                loop_err = Some(e);
                                break 'outer;
                            }
                        } else {
                            {
                                let mut ev = ev_rc.borrow_mut();
                                ev.event_phase = if i == 0 { 2 } else { 3 };
                                ev.current_target = cur.clone();
                            }
                            for entry in &many {
                                if ev_rc.borrow().stop_now {
                                    break;
                                }
                                if entry.removed.get() || entry.capture {
                                    continue;
                                }
                                if let Err(e) = invoke_listener_entry(
                                    rt,
                                    &env_disp,
                                    &cur,
                                    &host,
                                    &ev_type_str,
                                    entry,
                                    &event,
                                    &ev_rc,
                                    false,
                                    Some(&outer_win_event),
                                    &mut can_mt,
                                ) {
                                    loop_err = Some(e);
                                    break 'outer;
                                }
                            }
                        }
                    }
                    }

                    env_disp.set_win_event(rt, outer_win_event);
                    let default_prevented = {
                        let mut ev = ev_rc.borrow_mut();
                        ev.event_phase = 0;
                        ev.current_target = Value::Null;
                        ev.dispatching = false;
                        ev.stop = false;
                        ev.stop_now = false;
                        ev.path_nodes.clear();
                        ev.default_prevented
                    };
                    if let Some(e) = loop_err {
                        return Err(e);
                    }
                    return Ok(Value::Bool(!default_prevented));
                }
            }

            // Fallback path: delegate to `this._dispatch(event)` in prelude.js,
            // guaranteeing flags are cleared even on throw.
            let res = match rt.get_prop_raw(&this, "_dispatch") {
                Ok(f) => rt.call_value(&f, &this, std::slice::from_ref(&event)),
                Err(e) => Err(e),
            };
            {
                let mut ev = ev_rc.borrow_mut();
                ev.dispatching = false;
                ev.stop = false;
                ev.stop_now = false;
            }
            res
        });

        let _ = rt.set(&out, "Event", event_ctor);
        let _ = rt.set(&out, "CustomEvent", custom_ctor);
        let _ = rt.set(&out, "evSet", ev_set_fn);
        let _ = rt.set(&out, "evDispatching", ev_dispatching_fn);
        let _ = rt.set(&out, "bindEventRuntime", bind_fn);
        let _ = rt.set(&out, "setAnyHandlerValues", set_ahv_fn);
        let _ = rt.set(&out, "setAnyFrameRealms", set_afr_fn);
        let _ = rt.set(&out, "targetAddListener", add_listener_fn);
        let _ = rt.set(&out, "targetRemoveListener", rem_listener_fn);
        let _ = rt.set(&out, "targetHasListeners", has_listeners_fn);
        let _ = rt.set(&out, "targetHasNonPassive", has_non_passive_fn);
        let _ = rt.set(&out, "captureListenerCount", cap_count_fn);
        let _ = rt.set(&out, "hasTypeListeners", has_type_listeners_fn);
        let _ = rt.set(&out, "invokeTargetListeners", invoke_listeners_fn);
        let seq_fn = rt.new_function("listenerSeq", 0, |_rt, _this, _args| Ok(Value::Number(LISTENER_SEQ.with(Cell::get) as f64)));
        let _ = rt.set(&out, "listenerSeq", seq_fn);
        let _ = rt.set(&out, "dispatchEvent", dispatch_fn);
        Ok(out)
    });

    rt.define_property(dom_obj, "initNativeEvents", init_fn, true, false, true);
    install_dom_fast_paths(rt, dom_obj, state);
}

// =========================================================================
// Part 2: Native Rust DOM hot paths (`createElement`, `appendChild`,
// `textContent` setter, `className` setter, `setAttribute`, `dataset` via
// `HostHooks`, and `DOMTokenList.{toggle,add,remove,contains}`).
// =========================================================================

struct DomFastFlags {
    dom_slow: Cell<bool>,
    dom_slow_no_docs: Cell<bool>,
    has_other_docs: Cell<bool>,
    has_ce: Cell<bool>,
    has_pending_scripts: Cell<bool>,
}

fn data_attr_name(key: &str) -> String {
    let mut out = String::with_capacity(5 + key.len() + 4);
    out.push_str("data-");
    for ch in key.chars() {
        if ch.is_ascii_uppercase() {
            out.push('-');
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

fn data_prop_name(suffix: &str) -> String {
    let mut out = String::with_capacity(suffix.len());
    let mut chars = suffix.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '-' {
            if let Some(&next) = chars.peek() {
                if next.is_ascii_lowercase() {
                    out.push(next.to_ascii_uppercase());
                    chars.next();
                    continue;
                }
            }
        }
        out.push(c);
    }
    out
}

fn has_hyphen_lower(s: &str) -> bool {
    s.as_bytes().windows(2).any(|w| w[0] == b'-' && w[1].is_ascii_lowercase())
}

fn is_valid_attr_local_name(s: &str) -> bool {
    !s.is_empty() && !s.bytes().any(|b| matches!(b, b'\t' | b'\n' | 0x0c | b'\r' | b' ' | 0 | b'/' | b'=' | b'>'))
}

fn with_dataset_attr<R>(key: &PropertyKey, f: impl FnOnce(Option<&str>) -> R) -> R {
    let PropertyKey::String(js) = key else { return f(None) };
    let units = js.as_slice();
    if units.len() <= 45 {
        let mut buf = [0u8; 96];
        buf[..5].copy_from_slice(b"data-");
        let mut pos = 5usize;
        let mut prev = 0u8;
        let mut ascii = true;
        for &u in units {
            if u >= 128 {
                ascii = false;
                break;
            }
            let b = u as u8;
            if prev == b'-' && b.is_ascii_lowercase() {
                return f(None);
            }
            if b.is_ascii_uppercase() {
                buf[pos] = b'-';
                buf[pos + 1] = b.to_ascii_lowercase();
                pos += 2;
            } else {
                buf[pos] = b;
                pos += 1;
            }
            prev = b;
        }
        if ascii {
            // SAFETY: all written bytes are ASCII.
            let attr = unsafe { std::str::from_utf8_unchecked(&buf[..pos]) };
            return f(Some(attr));
        }
    }
    let s = js.to_rust_string();
    if has_hyphen_lower(&s) {
        return f(None);
    }
    let attr = data_attr_name(&s);
    f(Some(&attr))
}

#[inline]
fn with_js_val_str<R>(rt: &mut Runtime, value: &Value, f: impl FnOnce(&mut Runtime, &str) -> Result<R, Value>) -> Result<R, Value> {
    if let Value::String(js) = value {
        let units = js.as_slice();
        if units.len() <= 128 {
            let mut buf = [0u8; 128];
            let mut ascii = true;
            for (i, &u) in units.iter().enumerate() {
                if u >= 128 {
                    ascii = false;
                    break;
                }
                buf[i] = u as u8;
            }
            if ascii {
                // SAFETY: all written bytes are ASCII.
                let s = unsafe { std::str::from_utf8_unchecked(&buf[..units.len()]) };
                return f(rt, s);
            }
        }
        let s = js.to_rust_string();
        return f(rt, &s);
    }
    let s = rt.to_js_string(value)?.to_rust_string();
    f(rt, &s)
}

struct DatasetHooks {
    state: Rc<State>,
    flags: Rc<DomFastFlags>,
    id: NodeId,
    wrappers: RootId,
}

impl HostHooks for DatasetHooks {
    fn get(&self, _rt: &mut Runtime, _this: &Value, key: &PropertyKey) -> Result<Option<Value>, Value> {
        Ok(with_dataset_attr(key, |attr| {
            let attr = attr?;
            let dom = self.state.dom.borrow();
            let el = dom.element(self.id)?;
            el.attr_null_ns(attr).map(Value::str)
        }))
    }

    fn set(&self, rt: &mut Runtime, _this: &Value, key: &PropertyKey, value: &Value) -> Result<bool, Value> {
        if !matches!(key, PropertyKey::String(_)) {
            return Ok(false);
        }
        with_dataset_attr(key, |attr| {
            let Some(attr) = attr else {
                return Err(rt.throw_dom_exception("SyntaxError", "Invalid dataset property name."));
            };
            if !is_valid_attr_local_name(attr) {
                return Err(rt.throw_dom_exception("InvalidCharacterError", &format!("'{attr}' is not a valid attribute name.")));
            }
            with_js_val_str(rt, value, |rt, val| {
                if !self.flags.dom_slow_no_docs.get() {
                    super::set_attr_raw(&self.state, self.id, attr, val);
                    return Ok(true);
                }
                let wrappers = rt.rooted(self.wrappers);
                if let Some(el) = rt.fast_array_get(&wrappers, self.id) {
                    if let Ok(f) = rt.get_prop_raw(&el, "setAttribute") {
                        rt.call_value(&f, &el, &[Value::str(attr), Value::str(val)])?;
                        return Ok(true);
                    }
                }
                super::set_attr_raw(&self.state, self.id, attr, val);
                Ok(true)
            })
        })
    }

    fn has(&self, _rt: &mut Runtime, _this: &Value, key: &PropertyKey) -> bool {
        with_dataset_attr(key, |attr| {
            let Some(attr) = attr else { return false };
            let dom = self.state.dom.borrow();
            dom.element(self.id).is_some_and(|el| el.attr_null_ns(attr).is_some())
        })
    }

    fn delete(&self, rt: &mut Runtime, _this: &Value, key: &PropertyKey) -> Option<bool> {
        if !matches!(key, PropertyKey::String(_)) {
            return Some(true);
        }
        with_dataset_attr(key, |attr| {
            let Some(attr) = attr else { return Some(true) };
            let exists = self.state.dom.borrow().element(self.id).is_some_and(|el| el.attr_null_ns(attr).is_some());
            if !exists {
                return Some(true);
            }
            if !self.flags.dom_slow_no_docs.get() {
                super::remove_attr_raw(&self.state, self.id, attr);
                return Some(true);
            }
            let wrappers = rt.rooted(self.wrappers);
            if let Some(el) = rt.fast_array_get(&wrappers, self.id) {
                if let Ok(f) = rt.get_prop_raw(&el, "removeAttribute") {
                    let _ = rt.call_value(&f, &el, &[Value::str(attr)]);
                    return Some(true);
                }
            }
            super::remove_attr_raw(&self.state, self.id, attr);
            Some(true)
        })
    }

    fn own_keys(&self, _rt: &mut Runtime, _this: &Value) -> Vec<PropertyKey> {
        let dom = self.state.dom.borrow();
        let Some(el) = dom.element(self.id) else { return Vec::new() };
        el.attrs
            .iter()
            .filter(|a| a.ns.is_none() && !a.name.bytes().any(|b| b.is_ascii_uppercase()))
            .filter_map(|a| a.name.strip_prefix("data-").map(|rest| PropertyKey::String(JsStr::new(&data_prop_name(rest)))))
            .collect()
    }
}

struct DocumentNamedCache {
    version: u64,
    map: HashMap<JsStr, Vec<NodeId>>,
    order: Vec<JsStr>,
}

impl DocumentNamedCache {
    fn new() -> Self {
        Self { version: u64::MAX, map: HashMap::new(), order: Vec::new() }
    }
}

/// HTML §3.1.4 `Document` named property getter (`nameditem`): resolves
/// `<embed>`, `<form>`, `<iframe>`, `<img>`, and `<object>` elements by `id`/`name`.
struct DocumentNamedHooks {
    state: Rc<State>,
    doc_id: NodeId,
    wrap_ctx: Rc<WrapCtx>,
    named_collection_fn: RootId,
    cache: RefCell<DocumentNamedCache>,
}

impl DocumentNamedHooks {
    #[inline]
    fn current_version(&self) -> u64 {
        if self.doc_id == Document::ROOT {
            self.state.main_named_items_version.get()
        } else {
            self.state.detached_named_items_version.get()
        }
    }

    fn refresh(&self) {
        let ver = self.current_version();
        if self.cache.borrow().version == ver {
            return;
        }
        let mut map: HashMap<JsStr, Vec<NodeId>> = HashMap::new();
        let mut order: Vec<JsStr> = Vec::new();
        let mut push_entry = |key: &str, nid: NodeId| {
            let js_key = JsStr::new(key);
            if let Some(list) = map.get_mut(&js_key) {
                if !list.contains(&nid) {
                    list.push(nid);
                }
            } else {
                order.push(js_key.clone());
                map.insert(js_key, vec![nid]);
            }
        };
        {
            let dom = self.state.dom.borrow();
            if self.doc_id < dom.nodes.len() {
                for nid in dom.descendants(self.doc_id) {
                    let Some(e) = dom.element(nid) else { continue };
                    if e.namespace != Namespace::Html {
                        continue;
                    }
                    let tag = e.name.as_str();
                    if !matches!(tag, "embed" | "form" | "iframe" | "img" | "object") {
                        continue;
                    }
                    let name = e.attr_null_ns("name").filter(|s| !s.is_empty());
                    let id_attr = e.attr_null_ns("id").filter(|s| !s.is_empty());
                    // HTML §3.1.4: id values precede name values from the same element.
                    if tag == "object" || (tag == "img" && name.is_some()) {
                        if let Some(id_val) = id_attr {
                            push_entry(id_val, nid);
                        }
                    }
                    if let Some(n_val) = name {
                        push_entry(n_val, nid);
                    }
                }
            }
        }
        let mut c = self.cache.borrow_mut();
        c.version = ver;
        c.map = map;
        c.order = order;
    }
}

impl HostHooks for DocumentNamedHooks {
    fn get(&self, rt: &mut Runtime, this: &Value, key: &PropertyKey) -> Result<Option<Value>, Value> {
        let PropertyKey::String(js) = key else { return Ok(None) };
        if js.as_slice().is_empty() {
            return Ok(None);
        }
        self.refresh();
        let found = {
            let c = self.cache.borrow();
            if c.map.is_empty() {
                return Ok(None);
            }
            c.map.get(js).map(|list| (list.len(), list.first().copied()))
        };
        let Some((len, first)) = found else { return Ok(None) };
        let s = js.to_rust_string();
        if rt.fast_get_own_data(this, &s).is_some() {
            return Ok(None);
        }
        if len == 1 {
            let nid = first.unwrap();
            let is_iframe = self.state.dom.borrow().element(nid).is_some_and(|e| e.is_html("iframe"));
            let el = self.wrap_ctx.wrap_node(rt, nid)?;
            if is_iframe {
                if let Ok(cw) = rt.get_prop_raw(&el, "contentWindow") {
                    if !cw.is_nullish() {
                        return Ok(Some(cw));
                    }
                }
            }
            return Ok(Some(el));
        }
        let f = rt.rooted(self.named_collection_fn);
        let col = rt.call_value(&f, &Value::Undefined, &[this.clone(), Value::String(js.clone())])?;
        Ok(Some(col))
    }

    fn has(&self, _rt: &mut Runtime, _this: &Value, key: &PropertyKey) -> bool {
        let PropertyKey::String(js) = key else { return false };
        if js.as_slice().is_empty() {
            return false;
        }
        self.refresh();
        let c = self.cache.borrow();
        !c.map.is_empty() && c.map.contains_key(js)
    }

    fn own_keys(&self, rt: &mut Runtime, this: &Value) -> Vec<PropertyKey> {
        self.refresh();
        let c = self.cache.borrow();
        if c.order.is_empty() {
            return Vec::new();
        }
        c.order
            .iter()
            .filter(|k| rt.fast_get_own_data(this, &k.to_rust_string()).is_none())
            .map(|k| PropertyKey::String(k.clone()))
            .collect()
    }
}

fn is_html_space(b: u8) -> bool {
    matches!(b, b'\t' | b'\n' | 0x0c | b'\r' | b' ')
}

fn validate_dom_token(rt: &mut Runtime, v: &Value) -> Result<String, Value> {
    let s = match v {
        Value::String(js) => js.to_rust_string(),
        other => rt.to_js_string(other)?.to_rust_string(),
    };
    if s.is_empty() {
        return Err(rt.throw_dom_exception("SyntaxError", "The token provided must not be empty."));
    }
    if s.bytes().any(is_html_space) {
        return Err(rt.throw_dom_exception(
            "InvalidCharacterError",
            &format!("The token provided ('{s}') contains HTML space characters, which are not valid in tokens."),
        ));
    }
    Ok(s)
}

fn split_dedup_tokens(s: &str) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::new();
    for tok in s.split(|c: char| matches!(c, '\t' | '\n' | '\x0c' | '\r' | ' ')) {
        if !tok.is_empty() && !out.contains(&tok) {
            out.push(tok);
        }
    }
    out
}

fn class_list_node_read(rt: &mut Runtime, this: &Value) -> Option<NodeId> {
    let Some(Value::String(attr)) = rt.fast_get_own_data(this, "_attr") else { return None };
    if attr.as_slice() != [b'c' as u16, b'l' as u16, b'a' as u16, b's' as u16, b's' as u16] {
        return None;
    }
    let el = rt.fast_get_own_data(this, "_el")?;
    match (rt.fast_get_own_data(&el, "_kind"), rt.fast_get_own_data(&el, "_id")) {
        (Some(Value::Number(k)), Some(Value::Number(id))) if k == 1.0 && id >= 0.0 => Some(id as NodeId),
        _ => None,
    }
}

fn class_list_node(rt: &mut Runtime, this: &Value, flags: &DomFastFlags) -> Option<NodeId> {
    if flags.dom_slow_no_docs.get() {
        return None;
    }
    class_list_node_read(rt, this)
}

struct WrapCtx {
    state: Rc<State>,
    flags: Rc<DomFastFlags>,
    wrappers: RootId,
    wrap_fn: RootId,
    tag_cache: Rc<RefCell<HashMap<String, (RootId, JsStr)>>>,
    svg_tag_cache: Rc<RefCell<HashMap<String, (RootId, JsStr)>>>,
    html_proto: RootId,
    html_unknown_proto: RootId,
    svg_elem_proto: RootId,
    text_proto: RootId,
    comment_proto: RootId,
    elem_shape: ObjectShape,
    node_shape: ObjectShape,
    html_ns: JsStr,
    svg_ns: JsStr,
}

impl WrapCtx {
    fn try_wrap_fast(&self, rt: &mut Runtime, id: NodeId, allow_text: bool) -> Option<Value> {
        let wrappers = rt.rooted(self.wrappers);
        if let Some(w) = rt.fast_array_get(&wrappers, id) {
            if !w.is_undefined() && !w.is_null() {
                return Some(w);
            }
        }
        let has_ce = self.flags.has_ce.get();
        enum FastNode {
            Html(String),
            Svg(String),
            Text,
            Comment,
        }
        let kind: Option<FastNode> = {
            let dom = self.state.dom.borrow();
            if id < dom.nodes.len() {
                match &dom.nodes[id].data {
                    NodeData::Element(e) if !self.state.foreign.borrow().contains(&id) => match e.namespace {
                        Namespace::Html => {
                            if (has_ce && (e.name.contains('-') || e.attr("is").is_some()))
                                || e.name == "select"
                                || e.name == "form"
                            {
                                None
                            } else {
                                Some(FastNode::Html(e.name.clone()))
                            }
                        }
                        Namespace::Svg => Some(FastNode::Svg(e.name.clone())),
                        _ => None,
                    },
                    NodeData::Text(_) if allow_text => Some(FastNode::Text),
                    NodeData::Comment(_) => Some(FastNode::Comment),
                    _ => None,
                }
            } else {
                None
            }
        };
        let w = match kind? {
            FastNode::Html(tag) => {
                let (proto_root, tag_js) = {
                    let mut tc = self.tag_cache.borrow_mut();
                    if let Some((pr, s)) = tc.get(&tag) {
                        (*pr, s.clone())
                    } else {
                        let pr = if tag.contains('-') { self.html_proto } else { self.html_unknown_proto };
                        let js_s = JsStr::new(&tag);
                        if tc.len() < 256 {
                            tc.insert(tag, (pr, js_s.clone()));
                        }
                        (pr, js_s)
                    }
                };
                let proto = rt.rooted(proto_root);
                rt.new_object_with_shape_hidden(
                    &proto,
                    &self.elem_shape,
                    vec![
                        Value::Number(id as f64),
                        Value::Number(1.0),
                        Value::String(tag_js),
                        Value::String(self.html_ns.clone()),
                    ],
                )
            }
            FastNode::Svg(tag) => {
                let (proto_root, tag_js) = {
                    let mut tc = self.svg_tag_cache.borrow_mut();
                    if let Some((pr, s)) = tc.get(&tag) {
                        (*pr, s.clone())
                    } else {
                        let js_s = JsStr::new(&tag);
                        if tc.len() < 256 {
                            tc.insert(tag, (self.svg_elem_proto, js_s.clone()));
                        }
                        (self.svg_elem_proto, js_s)
                    }
                };
                let proto = rt.rooted(proto_root);
                rt.new_object_with_shape_hidden(
                    &proto,
                    &self.elem_shape,
                    vec![
                        Value::Number(id as f64),
                        Value::Number(1.0),
                        Value::String(tag_js),
                        Value::String(self.svg_ns.clone()),
                    ],
                )
            }
            FastNode::Text => {
                let proto = rt.rooted(self.text_proto);
                rt.new_object_with_shape_hidden(&proto, &self.node_shape, vec![Value::Number(id as f64), Value::Number(3.0)])
            }
            FastNode::Comment => {
                let proto = rt.rooted(self.comment_proto);
                rt.new_object_with_shape_hidden(&proto, &self.node_shape, vec![Value::Number(id as f64), Value::Number(8.0)])
            }
        };
        rt.fast_array_set(&wrappers, id, w.clone());
        Some(w)
    }

    fn wrap_node(&self, rt: &mut Runtime, id: NodeId) -> Result<Value, Value> {
        if let Some(w) = self.try_wrap_fast(rt, id, false) {
            return Ok(w);
        }
        let wrap_fn = rt.rooted(self.wrap_fn);
        rt.call_value(&wrap_fn, &Value::Undefined, &[Value::Number(id as f64)])
    }
}

struct StaticNodeListHooks {
    ids: Vec<NodeId>,
    wrap: Rc<WrapCtx>,
}

impl HostHooks for StaticNodeListHooks {
    fn get(&self, rt: &mut Runtime, _this: &Value, key: &PropertyKey) -> Result<Option<Value>, Value> {
        let PropertyKey::Index(i) = *key else { return Ok(None) };
        let Some(&id) = self.ids.get(i as usize) else { return Ok(None) };
        let wrappers = rt.rooted(self.wrap.wrappers);
        if let Some(w) = rt.fast_array_get(&wrappers, id) {
            return Ok(Some(w));
        }
        Ok(Some(self.wrap.wrap_node(rt, id)?))
    }

    fn has(&self, _rt: &mut Runtime, _this: &Value, key: &PropertyKey) -> bool {
        matches!(*key, PropertyKey::Index(i) if (i as usize) < self.ids.len())
    }

    fn own_keys(&self, _rt: &mut Runtime, _this: &Value) -> Vec<PropertyKey> {
        (0..self.ids.len()).map(|i| PropertyKey::Index(i as u32)).collect()
    }
}

fn install_dom_fast_paths(rt: &mut Runtime, dom_obj: &Value, state: &Rc<State>) {
    let flags = Rc::new(DomFastFlags {
        dom_slow: Cell::new(false),
        dom_slow_no_docs: Cell::new(false),
        has_other_docs: Cell::new(false),
        has_ce: Cell::new(false),
        has_pending_scripts: Cell::new(false),
    });

    let f_set = flags.clone();
    let st_geo = state.clone();
    let set_flags_fn = rt.new_function("setDomFlags", 6, move |rt, _this, args| {
        let slow = args.first().is_some_and(|v| rt.to_bool(v));
        if args.first().is_some() {
            f_set.dom_slow.set(slow);
        }
        if let Some(v) = args.get(1) {
            f_set.has_ce.set(rt.to_bool(v));
        }
        if let Some(v) = args.get(2) {
            f_set.has_pending_scripts.set(rt.to_bool(v));
        }
        if let Some(v) = args.get(3) {
            f_set.dom_slow_no_docs.set(rt.to_bool(v));
        } else if args.first().is_some() {
            f_set.dom_slow_no_docs.set(slow);
        }
        if let Some(v) = args.get(4) {
            f_set.has_other_docs.set(rt.to_bool(v));
        }
        if let Some(v) = args.get(5) {
            let active = rt.to_bool(v);
            st_geo.has_geo.set(active);
            if !active {
                st_geo.geo_dirty.set(false);
            }
        }
        Ok(Value::Undefined)
    });
    rt.define_property(dom_obj, "setDomFlags", set_flags_fn, true, false, true);

    let st_od = state.clone();
    let set_other_doc_fn = rt.new_function("setOtherDoc", 2, move |rt, _this, args| {
        if let Some(Value::Number(id_f)) = args.first() {
            if *id_f >= 0.0 {
                let id = *id_f as NodeId;
                let flag = args.get(1).is_some_and(|v| rt.to_bool(v));
                let mut set = st_od.other_doc_nodes.borrow_mut();
                if flag {
                    set.insert(id);
                } else {
                    set.remove(&id);
                }
            }
        }
        Ok(Value::Undefined)
    });
    rt.define_property(dom_obj, "setOtherDoc", set_other_doc_fn, true, false, true);

    let st_install = state.clone();
    let flags_install = flags.clone();
    let install_fn = rt.new_function("installNativeDom", 1, move |rt, _this, args| {
        let Some(cfg) = args.first() else { return Ok(Value::Undefined) };
        let doc_obj = rt.get_prop_raw(cfg, "document")?;
        let wrappers_val = rt.get_prop_raw(cfg, "wrappers")?;
        let element_protos = rt.get_prop_raw(cfg, "elementProtos")?;
        let html_elem_proto = rt.get_prop_raw(cfg, "htmlElemProto")?;
        let doc_proto = rt.get_prop_raw(cfg, "docProto")?;
        let node_proto = rt.get_prop_raw(cfg, "nodeProto")?;
        let elem_proto = rt.get_prop_raw(cfg, "elemProto")?;
        let frag_proto = rt.get_prop_raw(cfg, "fragProto")?;
        let node_list_proto = rt.get_prop_raw(cfg, "nodeListProto")?;
        let wrap_fn_val = rt.get_prop_raw(cfg, "wrapFn")?;
        let dom_obj_val = rt.get_prop_raw(cfg, "domObj")?;
        let token_list_proto = rt.get_prop_raw(cfg, "tokenListProto")?;
        let run_insert_hooks = rt.get_prop_raw(cfg, "runInsertHooks")?;
        let get_text_content = rt.get_prop_raw(cfg, "getTextContent")?;
        let fb_set_text_content = rt.get_prop_raw(cfg, "setTextContent")?;
        let get_class_name = rt.get_prop_raw(cfg, "getClassName")?;
        let fb_set_class_name = rt.get_prop_raw(cfg, "setClassName")?;
        let css_style_proto = rt.get_prop_raw(cfg, "cssStyleProto")?;
        let set_style_fn = rt.get_prop_raw(cfg, "setStyle")?;
        let char_data_proto = rt.get_prop_raw(cfg, "charDataProto")?;
        let html_unknown_proto = rt.get_prop_raw(cfg, "htmlUnknownProto")?;
        let svg_protos = rt.get_prop_raw(cfg, "svgProtos")?;
        let svg_elem_proto = rt.get_prop_raw(cfg, "svgElemProto")?;
        let text_proto = rt.get_prop_raw(cfg, "textProto")?;
        let comment_proto = rt.get_prop_raw(cfg, "commentProto")?;
        let dom_string_map_proto = rt.get_prop_raw(cfg, "domStringMapProto")?;
        let doc_named_collection_fn = rt.get_prop_raw(cfg, "docNamedCollection")?;

        let doc_is_xml = rt.fast_get_own_data(&doc_obj, "_xml").is_some_and(|v| rt.to_bool(&v));
        let doc_root = rt.root(doc_obj);
        let wrappers_root = rt.root(wrappers_val);
        let html_proto_root = rt.root(html_elem_proto);
        let html_unknown_proto_root = rt.root(html_unknown_proto);
        let svg_elem_proto_root = rt.root(svg_elem_proto);
        let text_proto_root = rt.root(text_proto);
        let comment_proto_root = rt.root(comment_proto);
        let dom_string_map_proto_root = rt.root(dom_string_map_proto);
        let doc_named_collection_root = rt.root(doc_named_collection_fn);
        let run_hooks_root = rt.root(run_insert_hooks);
        let node_list_proto_root = rt.root(node_list_proto);
        let wrap_fn_root = rt.root(wrap_fn_val);

        // Cache every known HTML element prototype + JsStr tag name in Rust.
        let mut tag_map: HashMap<String, (RootId, JsStr)> = HashMap::new();
        for key in rt.keys(&element_protos) {
            if let Ok(p) = rt.get_prop_raw(&element_protos, &key) {
                if p.is_object() {
                    let pr = rt.root(p);
                    let js_tag = JsStr::new(&key);
                    tag_map.insert(key, (pr, js_tag));
                }
            }
        }
        let mut svg_tag_map: HashMap<String, (RootId, JsStr)> = HashMap::new();
        for key in rt.keys(&svg_protos) {
            if let Ok(p) = rt.get_prop_raw(&svg_protos, &key) {
                if p.is_object() {
                    let pr = rt.root(p);
                    let js_tag = JsStr::new(&key);
                    svg_tag_map.insert(key, (pr, js_tag));
                }
            }
        }
        let tag_cache = Rc::new(RefCell::new(tag_map));
        let svg_tag_cache = Rc::new(RefCell::new(svg_tag_map));
        let elem_shape = rt.shape_for(&["_id", "_kind", "_localName", "_ns"]);
        let node_shape = rt.shape_for(&["_id", "_kind"]);
        let html_ns = JsStr::new("http://www.w3.org/1999/xhtml");
        let svg_ns = JsStr::new("http://www.w3.org/2000/svg");
        let key_id = rt.property_key(&PropertyKey::String(JsStr::new("_id")));
        let key_kind = rt.property_key(&PropertyKey::String(JsStr::new("_kind")));
        let key_style = rt.property_key(&PropertyKey::String(JsStr::new("_style")));
        let key_dataset = rt.property_key(&PropertyKey::String(JsStr::new("_dataset")));

        // ---- 1. Document.prototype.createElement ----
        let fb_create = rt.get_prop_raw(&doc_proto, "createElement")?;
        let fb_create_root = rt.root(fb_create);
        let st_ce = st_install.clone();
        let fl_ce = flags_install.clone();
        let tc_ce = tag_cache.clone();
        let sh_ce = elem_shape.clone();
        let ns_ce = html_ns.clone();
        rt.define_method(&doc_proto, "createElement", 1, move |rt, this, args| {
            if !doc_is_xml && !fl_ce.has_ce.get() && args.len() < 2 {
                let doc_v = rt.rooted(doc_root);
                if rt.strict_equal(&this, &doc_v) {
                    if let Some(Value::String(raw_name)) = args.first() {
                        let units = raw_name.as_slice();
                        let len = units.len();
                        if len > 0 && len <= 64 {
                            let mut buf = [0u8; 64];
                            let mut valid = true;
                            for (i, &u) in units.iter().enumerate() {
                                if u >= 128 {
                                    valid = false;
                                    break;
                                }
                                let b = u as u8;
                                let ok = if i == 0 {
                                    b.is_ascii_alphabetic()
                                } else {
                                    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
                                };
                                if !ok {
                                    valid = false;
                                    break;
                                }
                                buf[i] = b.to_ascii_lowercase();
                            }
                            if valid {
                                // SAFETY: all bytes are verified ASCII.
                                let lower = unsafe { std::str::from_utf8_unchecked(&buf[..len]) };
                                if lower != "script" && lower != "link" && lower != "select" && lower != "form" && (!fl_ce.has_ce.get() || !lower.contains('-')) {
                                    let found = {
                                        let tc = tc_ce.borrow();
                                        tc.get(lower).map(|(pr, s)| (*pr, s.clone()))
                                    };
                                    if let Some((proto_root, tag_js)) = found {
                                        let id = st_ce.dom.borrow_mut().create_element_ns(lower, Namespace::Html);
                                        let proto = rt.rooted(proto_root);
                                        let w = rt.new_object_with_shape_hidden(
                                            &proto,
                                            &sh_ce,
                                            vec![
                                                Value::Number(id as f64),
                                                Value::Number(1.0),
                                                Value::String(tag_js),
                                                Value::String(ns_ce.clone()),
                                            ],
                                        );
                                        let wrappers = rt.rooted(wrappers_root);
                                        rt.fast_array_set(&wrappers, id, w.clone());
                                        return Ok(w);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            let fb = rt.rooted(fb_create_root);
            rt.call_value(&fb, &this, args)
        });

        // ---- 2. Node.prototype.appendChild ----
        let fb_append = rt.get_prop_raw(&node_proto, "appendChild")?;
        let fb_append_root = rt.root(fb_append);
        let st_ap = st_install.clone();
        let fl_ap = flags_install.clone();
        rt.define_method(&node_proto, "appendChild", 1, move |rt, this, args| {
            if !fl_ap.dom_slow_no_docs.get() && !fl_ap.has_pending_scripts.get() {
                if let Some(child) = args.first() {
                    if let (
                        Some(Value::Number(pk)),
                        Some(Value::Number(pid)),
                        Some(Value::Number(ck)),
                        Some(Value::Number(cid)),
                    ) = (
                        rt.fast_get_own_data_key(&this, key_kind),
                        rt.fast_get_own_data_key(&this, key_id),
                        rt.fast_get_own_data_key(child, key_kind),
                        rt.fast_get_own_data_key(child, key_id),
                    ) {
                        if (pk == 1.0 || pk == 11.0) && ck == 1.0 && pid >= 0.0 && cid >= 0.0 {
                            let parent_id = pid as NodeId;
                            let child_id = cid as NodeId;
                            if !fl_ap.has_other_docs.get()
                                || (!st_ap.is_other_doc_node(parent_id) && !st_ap.is_other_doc_node(child_id))
                            {
                                let wrappers = rt.rooted(wrappers_root);
                                if rt.fast_array_get(&wrappers, child_id).is_some_and(|w| rt.strict_equal(&w, child)) {
                                    let hooks = super::insert_before_raw(rt, &st_ap, parent_id, child_id, None)?;
                                    if !matches!(hooks, Value::Null | Value::Bool(false)) {
                                        let run_hooks = rt.rooted(run_hooks_root);
                                        rt.call_value(&run_hooks, &Value::Undefined, &[hooks])?;
                                    }
                                    return Ok(child.clone());
                                }
                            }
                        }
                    }
                }
            }
            let fb = rt.rooted(fb_append_root);
            rt.call_value(&fb, &this, args)
        });

        // ---- 2b. Node.prototype.removeChild ----
        let fb_remove = rt.get_prop_raw(&node_proto, "removeChild")?;
        let fb_remove_root = rt.root(fb_remove);
        let st_rc = st_install.clone();
        let fl_rc = flags_install.clone();
        rt.define_method(&node_proto, "removeChild", 1, move |rt, this, args| {
            if !fl_rc.dom_slow_no_docs.get() && !fl_rc.has_pending_scripts.get() {
                if let Some(child) = args.first() {
                    if let (
                        Some(Value::Number(pk)),
                        Some(Value::Number(pid)),
                        Some(Value::Number(ck)),
                        Some(Value::Number(cid)),
                    ) = (
                        rt.fast_get_own_data_key(&this, key_kind),
                        rt.fast_get_own_data_key(&this, key_id),
                        rt.fast_get_own_data_key(child, key_kind),
                        rt.fast_get_own_data_key(child, key_id),
                    ) {
                        if (pk == 1.0 || pk == 11.0)
                            && (ck == 1.0 || ck == 3.0 || ck == 8.0)
                            && pid >= 0.0
                            && cid >= 0.0
                        {
                            let parent_id = pid as NodeId;
                            let child_id = cid as NodeId;
                            if child_id != Document::ROOT
                                && (!fl_rc.has_other_docs.get()
                                    || (!st_rc.is_other_doc_node(parent_id)
                                        && !st_rc.is_other_doc_node(child_id)))
                                && st_rc.fullscreen_stack.borrow().is_empty()
                            {
                                let wrappers = rt.rooted(wrappers_root);
                                if rt
                                    .fast_array_get(&wrappers, child_id)
                                    .is_some_and(|w| rt.strict_equal(&w, child))
                                {
                                    let removed = {
                                        let mut dom = st_rc.dom.borrow_mut();
                                        let can_fast = parent_id < dom.nodes.len()
                                            && child_id < dom.nodes.len()
                                            && dom.focused_node.is_none()
                                            && dom.parent(child_id) == Some(parent_id)
                                            && !matches!(
                                                &dom.nodes[parent_id].data,
                                                NodeData::Element(pe)
                                                    if matches!(
                                                        pe.name.as_str(),
                                                        "video" | "audio" | "style" | "script"
                                                    )
                                            )
                                            && !matches!(
                                                &dom.nodes[child_id].data,
                                                NodeData::Element(ce)
                                                    if matches!(
                                                        ce.name.as_str(),
                                                        "style"
                                                            | "link"
                                                            | "script"
                                                            | "iframe"
                                                            | "frame"
                                                            | "video"
                                                            | "audio"
                                                            | "base"
                                                            | "object"
                                                            | "embed"
                                                    )
                                            );
                                        if can_fast {
                                            let connected = State::in_main_doc(&dom, child_id);
                                            let is_comment =
                                                matches!(dom.nodes[child_id].data, NodeData::Comment(_));
                                            let is_text =
                                                matches!(dom.nodes[child_id].data, NodeData::Text(_));
                                            let has_sheet = connected
                                                && !is_comment
                                                && !is_text
                                                && super::has_style_or_link(&dom, child_id);
                                            let has_content = |d: &Document, p: NodeId| {
                                                d.children(p).iter().any(|&c| match &d.nodes[c].data {
                                                    NodeData::Element(_) => true,
                                                    NodeData::Text(t) => !t.is_empty(),
                                                    _ => false,
                                                })
                                            };
                                            let was_empty = !has_content(&dom, parent_id);
                                            dom.remove_child(child_id);
                                            st_rc.bump_style_rev(&dom, parent_id);
                                            if connected {
                                                let empty_changed =
                                                    was_empty != !has_content(&dom, parent_id);
                                                st_rc.touch_tree_change(
                                                    &dom,
                                                    parent_id,
                                                    None,
                                                    Some(child_id),
                                                    is_comment,
                                                    is_text,
                                                    has_sheet,
                                                    empty_changed,
                                                );
                                            } else {
                                                if !is_comment && !is_text && super::subtree_has_doc_named_tag(&dom, child_id) {
                                                    st_rc.bump_detached_named_items();
                                                }
                                                st_rc.bump_tree_only();
                                                st_rc.touch_detached();
                                            }
                                            true
                                        } else {
                                            false
                                        }
                                    };
                                    if removed {
                                        return Ok(child.clone());
                                    }
                                }
                            }
                        }
                    }
                }
            }
            let fb = rt.rooted(fb_remove_root);
            rt.call_value(&fb, &this, args)
        });

        // ---- 2c. Node.prototype.insertBefore ----
        let fb_ib = rt.get_prop_raw(&node_proto, "insertBefore")?;
        let fb_ib_root = rt.root(fb_ib);
        let st_ib = st_install.clone();
        let fl_ib = flags_install.clone();
        rt.define_method(&node_proto, "insertBefore", 2, move |rt, this, args| {
            if !fl_ib.dom_slow_no_docs.get()
                && !fl_ib.has_pending_scripts.get()
                && args.len() >= 2
            {
                let child = &args[0];
                let ref_arg = &args[1];
                if let (
                    Some(Value::Number(pk)),
                    Some(Value::Number(pid)),
                    Some(Value::Number(ck)),
                    Some(Value::Number(cid)),
                ) = (
                    rt.fast_get_own_data_key(&this, key_kind),
                    rt.fast_get_own_data_key(&this, key_id),
                    rt.fast_get_own_data_key(child, key_kind),
                    rt.fast_get_own_data_key(child, key_id),
                ) {
                    if (pk == 1.0 || pk == 11.0)
                        && (ck == 1.0 || ck == 3.0 || ck == 8.0)
                        && pid >= 0.0
                        && cid >= 0.0
                    {
                        let parent_id = pid as NodeId;
                        let child_id = cid as NodeId;
                        let wrappers = rt.rooted(wrappers_root);
                        let ref_id_opt = if ref_arg.is_nullish() {
                            Some(None)
                        } else if let Some(Value::Number(rid)) =
                            rt.fast_get_own_data_key(ref_arg, key_id)
                        {
                            if rid >= 0.0 {
                                let rid = rid as NodeId;
                                if rt
                                    .fast_array_get(&wrappers, rid)
                                    .is_some_and(|w| rt.strict_equal(&w, ref_arg))
                                {
                                    Some(Some(rid))
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        if let Some(ref_id) = ref_id_opt {
                            if (!fl_ib.has_other_docs.get()
                                || (!st_ib.is_other_doc_node(parent_id)
                                    && !st_ib.is_other_doc_node(child_id)
                                    && ref_id.is_none_or(|r| !st_ib.is_other_doc_node(r))))
                                && rt
                                    .fast_array_get(&wrappers, child_id)
                                    .is_some_and(|w| rt.strict_equal(&w, child))
                            {
                                let can_fast = {
                                    let dom = st_ib.dom.borrow();
                                    let mut ok = parent_id < dom.nodes.len()
                                        && child_id < dom.nodes.len()
                                        && child_id != parent_id
                                        && dom.parent(child_id).is_none()
                                        && ref_id.is_none_or(|r| {
                                            r < dom.nodes.len() && dom.parent(r) == Some(parent_id)
                                        })
                                        && !matches!(
                                            &dom.nodes[parent_id].data,
                                            NodeData::Element(pe)
                                                if matches!(
                                                    pe.name.as_str(),
                                                    "video" | "audio" | "style" | "script"
                                                )
                                        )
                                        && !matches!(
                                            &dom.nodes[child_id].data,
                                            NodeData::Element(ce)
                                                if matches!(
                                                    ce.name.as_str(),
                                                    "style"
                                                        | "link"
                                                        | "meta"
                                                        | "script"
                                                        | "iframe"
                                                        | "frame"
                                                        | "video"
                                                        | "audio"
                                                        | "base"
                                                        | "details"
                                                        | "object"
                                                        | "embed"
                                                ) || ce.attr("nonce").is_some()
                                        );
                                    if ok {
                                        let mut cur = dom.parent(parent_id);
                                        while let Some(p) = cur {
                                            if p == child_id {
                                                ok = false;
                                                break;
                                            }
                                            cur = dom.parent(p);
                                        }
                                    }
                                    ok
                                };
                                if can_fast {
                                    let hooks = super::insert_before_raw(
                                        rt, &st_ib, parent_id, child_id, ref_id,
                                    )?;
                                    if !matches!(hooks, Value::Null | Value::Bool(false)) {
                                        let run_hooks = rt.rooted(run_hooks_root);
                                        rt.call_value(&run_hooks, &Value::Undefined, &[hooks])?;
                                    }
                                    return Ok(child.clone());
                                }
                            }
                        }
                    }
                }
            }
            let fb = rt.rooted(fb_ib_root);
            rt.call_value(&fb, &this, args)
        });

        // ---- 3. Node.prototype.textContent setter ----
        let fb_tc_root = rt.root(fb_set_text_content);
        let st_tc = st_install.clone();
        let fl_tc = flags_install.clone();
        let set_tc_fn = rt.new_function("set textContent", 1, move |rt, this, args| {
            if !fl_tc.dom_slow_no_docs.get() && !fl_tc.has_pending_scripts.get() {
                if let (Some(Value::Number(k)), Some(Value::Number(id))) =
                    (rt.fast_get_own_data_key(&this, key_kind), rt.fast_get_own_data_key(&this, key_id))
                {
                    if (k == 1.0 || k == 11.0 || k == 3.0 || k == 4.0 || k == 7.0 || k == 8.0) && id >= 0.0 {
                        let nid = id as NodeId;
                        let safe_docs = !fl_tc.has_other_docs.get()
                            || st_tc.dom.borrow().nodes.get(nid).is_some_and(|n| n.children.is_empty());
                        if safe_docs {
                            let val = match args.first() {
                                None | Some(Value::Null | Value::Undefined) => String::new(),
                                Some(Value::String(s)) => s.to_rust_string(),
                                Some(other) => rt.to_js_string(other)?.to_rust_string(),
                            };
                            super::set_text_content_raw(&st_tc, nid, val);
                            return Ok(Value::Undefined);
                        }
                    }
                }
            }
            let fb = rt.rooted(fb_tc_root);
            rt.call_value(&fb, &this, args)
        });
        rt.define_accessor_with(&node_proto, "textContent", get_text_content, Some(set_tc_fn), false, true);

        // ---- 4. Element.prototype.className setter ----
        let fb_cn_root = rt.root(fb_set_class_name);
        let st_cn = st_install.clone();
        let fl_cn = flags_install.clone();
        let set_cn_fn = rt.new_function("set className", 1, move |rt, this, args| {
            if !fl_cn.dom_slow_no_docs.get() {
                if let (Some(Value::Number(k)), Some(Value::Number(id))) =
                    (rt.fast_get_own_data_key(&this, key_kind), rt.fast_get_own_data_key(&this, key_id))
                {
                    if k == 1.0 && id >= 0.0 {
                        let val = match args.first() {
                            Some(Value::String(s)) => s.to_rust_string(),
                            Some(other) => rt.to_js_string(other)?.to_rust_string(),
                            None => "undefined".to_string(),
                        };
                        super::set_attr_raw(&st_cn, id as NodeId, "class", &val);
                        return Ok(Value::Undefined);
                    }
                }
            }
            let fb = rt.rooted(fb_cn_root);
            rt.call_value(&fb, &this, args)
        });
        rt.define_accessor_with(&elem_proto, "className", get_class_name, Some(set_cn_fn), false, true);

        // ---- 5. Element.prototype.setAttribute ----
        let fb_sa = rt.get_prop_raw(&elem_proto, "setAttribute")?;
        let fb_sa_root = rt.root(fb_sa);
        let st_sa = st_install.clone();
        let fl_sa = flags_install.clone();
        rt.define_method(&elem_proto, "setAttribute", 2, move |rt, this, args| {
            if !fl_sa.dom_slow_no_docs.get() && args.len() >= 2 {
                if let (Some(Value::Number(k)), Some(Value::Number(id))) =
                    (rt.fast_get_own_data_key(&this, key_kind), rt.fast_get_own_data_key(&this, key_id))
                {
                    if k == 1.0 && id >= 0.0 {
                        if let Value::String(ns) = &args[0] {
                            let name = ns.to_rust_string();
                            let is_aria_ref = matches!(
                                name.as_str(),
                                "aria-activedescendant"
                                    | "aria-controls"
                                    | "aria-describedby"
                                    | "aria-details"
                                    | "aria-errormessage"
                                    | "aria-flowto"
                                    | "aria-labelledby"
                                    | "aria-owns"
                            );
                            let fast_name = (name == "class" || name.starts_with("data-") || (name.starts_with("aria-") && !is_aria_ref))
                                && name.is_ascii()
                                && !name.bytes().any(|b| b.is_ascii_whitespace() || matches!(b, b'=' | b'>' | b'/' | 0));
                            if fast_name {
                                let val = match &args[1] {
                                    Value::String(s) => s.to_rust_string(),
                                    other => rt.to_js_string(other)?.to_rust_string(),
                                };
                                super::set_attr_raw(&st_sa, id as NodeId, &name, &val);
                                return Ok(Value::Undefined);
                            }
                        }
                    }
                }
            }
            let fb = rt.rooted(fb_sa_root);
            rt.call_value(&fb, &this, args)
        });

        // ---- 6. Element.prototype.dataset (native HostHooks, zero Proxy!) ----
        let st_ds = st_install.clone();
        let fl_ds = flags_install.clone();
        let get_ds_fn = rt.new_function("get dataset", 0, move |rt, this, _args| {
            if let Some(existing) = rt.fast_get_own_data_key(&this, key_dataset) {
                if existing.is_object() {
                    return Ok(existing);
                }
            }
            let Some(Value::Number(id)) = rt.fast_get_own_data_key(&this, key_id) else {
                return Err(rt.throw_type_error("Illegal invocation"));
            };
            let dsm_proto = rt.rooted(dom_string_map_proto_root);
            let ds = if dsm_proto.is_object() { rt.new_object_with_prototype(&dsm_proto) } else { rt.new_object() };
            rt.set_host_hooks(
                &ds,
                Rc::new(DatasetHooks {
                    state: st_ds.clone(),
                    flags: fl_ds.clone(),
                    id: id as NodeId,
                    wrappers: wrappers_root,
                }),
            );
            rt.define_property(&this, "_dataset", ds.clone(), true, false, true);
            Ok(ds)
        });
        rt.define_accessor_with(&elem_proto, "dataset", get_ds_fn, None, false, true);

        // ---- 7. DOMTokenList.{contains, toggle, add, remove} ----
        let fb_contains_v = rt.get_prop_raw(&token_list_proto, "contains")?;
        let fb_contains = rt.root(fb_contains_v);
        let st_ct = st_install.clone();
        rt.define_method(&token_list_proto, "contains", 1, move |rt, this, args| {
            if let Some(id) = class_list_node_read(rt, &this) {
                let tok = match args.first() {
                    Some(Value::String(s)) => s.to_rust_string(),
                    Some(other) => rt.to_js_string(other)?.to_rust_string(),
                    None => "undefined".to_string(),
                };
                if tok.is_empty() || tok.bytes().any(is_html_space) {
                    return Ok(Value::Bool(false));
                }
                let dom = st_ct.dom.borrow();
                let found = dom.attribute(id, "class").is_some_and(|c| {
                    c.split(|ch: char| matches!(ch, '\t' | '\n' | '\x0c' | '\r' | ' ')).any(|t| t == tok)
                });
                return Ok(Value::Bool(found));
            }
            let fb = rt.rooted(fb_contains);
            rt.call_value(&fb, &this, args)
        });

        let fb_toggle_v = rt.get_prop_raw(&token_list_proto, "toggle")?;
        let fb_toggle = rt.root(fb_toggle_v);
        let st_tg = st_install.clone();
        let fl_tg = flags_install.clone();
        rt.define_method(&token_list_proto, "toggle", 1, move |rt, this, args| {
            if let Some(id) = class_list_node(rt, &this, &fl_tg) {
                let tok = validate_dom_token(rt, args.first().unwrap_or(&Value::Undefined))?;
                let force = args.get(1).filter(|v| !v.is_undefined()).map(|v| rt.to_bool(v));
                let cur_opt = st_tg.dom.borrow().attribute(id, "class").map(str::to_string);
                let cur_str = cur_opt.as_deref().unwrap_or("");
                let mut toks = split_dedup_tokens(cur_str);
                let pos = toks.iter().position(|&t| t == tok);
                let (changed, result) = match (pos, force) {
                    (Some(i), None) | (Some(i), Some(false)) => {
                        toks.remove(i);
                        (true, false)
                    }
                    (None, None) | (None, Some(true)) => {
                        toks.push(tok.as_str());
                        (true, true)
                    }
                    (Some(_), Some(true)) => (false, true),
                    (None, Some(false)) => (false, false),
                };
                if changed && (!toks.is_empty() || cur_opt.is_some()) {
                    let next = toks.join(" ");
                    super::set_attr_raw(&st_tg, id, "class", &next);
                    rt.fast_set_own_data(&this, "_text", Value::Null);
                }
                return Ok(Value::Bool(result));
            }
            let fb = rt.rooted(fb_toggle);
            rt.call_value(&fb, &this, args)
        });

        let fb_add_v = rt.get_prop_raw(&token_list_proto, "add")?;
        let fb_add = rt.root(fb_add_v);
        let st_ad = st_install.clone();
        let fl_ad = flags_install.clone();
        rt.define_method(&token_list_proto, "add", 0, move |rt, this, args| {
            if let Some(id) = class_list_node(rt, &this, &fl_ad) {
                let mut to_add = Vec::with_capacity(args.len());
                for a in args {
                    to_add.push(validate_dom_token(rt, a)?);
                }
                let cur_opt = st_ad.dom.borrow().attribute(id, "class").map(str::to_string);
                let cur_str = cur_opt.as_deref().unwrap_or("");
                let mut toks: Vec<&str> = split_dedup_tokens(cur_str);
                for t in &to_add {
                    if !toks.contains(&t.as_str()) {
                        toks.push(t.as_str());
                    }
                }
                if !toks.is_empty() || cur_opt.is_some() {
                    let next = toks.join(" ");
                    super::set_attr_raw(&st_ad, id, "class", &next);
                    rt.fast_set_own_data(&this, "_text", Value::Null);
                }
                return Ok(Value::Undefined);
            }
            let fb = rt.rooted(fb_add);
            rt.call_value(&fb, &this, args)
        });

        let fb_rem_v = rt.get_prop_raw(&token_list_proto, "remove")?;
        let fb_rem = rt.root(fb_rem_v);
        let st_rm = st_install.clone();
        let fl_rm = flags_install.clone();
        rt.define_method(&token_list_proto, "remove", 0, move |rt, this, args| {
            if let Some(id) = class_list_node(rt, &this, &fl_rm) {
                let mut to_drop = Vec::with_capacity(args.len());
                for a in args {
                    to_drop.push(validate_dom_token(rt, a)?);
                }
                let cur_opt = st_rm.dom.borrow().attribute(id, "class").map(str::to_string);
                if let Some(cur_str) = cur_opt {
                    let mut toks: Vec<&str> = split_dedup_tokens(&cur_str);
                    toks.retain(|t| !to_drop.iter().any(|d| d == t));
                    let next = toks.join(" ");
                    super::set_attr_raw(&st_rm, id, "class", &next);
                    rt.fast_set_own_data(&this, "_text", Value::Null);
                }
                return Ok(Value::Undefined);
            }
            let fb = rt.rooted(fb_rem);
            rt.call_value(&fb, &this, args)
        });

        // ---- 8. Native querySelectorAll -> StaticNodeListHooks + dom.tableRows ----
        let wrap_ctx = Rc::new(WrapCtx {
            state: st_install.clone(),
            flags: flags_install.clone(),
            wrappers: wrappers_root,
            wrap_fn: wrap_fn_root,
            tag_cache: tag_cache.clone(),
            svg_tag_cache: svg_tag_cache.clone(),
            html_proto: html_proto_root,
            html_unknown_proto: html_unknown_proto_root,
            svg_elem_proto: svg_elem_proto_root,
            text_proto: text_proto_root,
            comment_proto: comment_proto_root,
            elem_shape: elem_shape.clone(),
            node_shape: node_shape.clone(),
            html_ns: html_ns.clone(),
            svg_ns: svg_ns.clone(),
        });

        // Attach Document named-property hooks (HTML §3.1.4) to the main document
        // and expose `dom.attachDocumentHooks(doc, docId)` for secondary documents.
        {
            let main_doc = rt.rooted(doc_root);
            rt.set_host_hooks(
                &main_doc,
                Rc::new(DocumentNamedHooks {
                    state: st_install.clone(),
                    doc_id: slop_html::Document::ROOT,
                    wrap_ctx: wrap_ctx.clone(),
                    named_collection_fn: doc_named_collection_root,
                    cache: RefCell::new(DocumentNamedCache::new()),
                }),
            );
            let st_dh = st_install.clone();
            let wc_dh = wrap_ctx.clone();
            rt.define_method(&dom_obj_val, "attachDocumentHooks", 2, move |rt, _this, args| {
                let Some(doc_val) = args.first() else { return Ok(Value::Undefined) };
                let Some(Value::Number(id_f)) = args.get(1) else { return Ok(Value::Undefined) };
                if doc_val.is_object() && *id_f >= 0.0 {
                    rt.set_host_hooks(
                        doc_val,
                        Rc::new(DocumentNamedHooks {
                            state: st_dh.clone(),
                            doc_id: *id_f as NodeId,
                            wrap_ctx: wc_dh.clone(),
                            named_collection_fn: doc_named_collection_root,
                            cache: RefCell::new(DocumentNamedCache::new()),
                        }),
                    );
                }
                Ok(Value::Undefined)
            });
        }

        // Fast native wrapper helpers exposed on `dom`:
        // - `wrapFast(id)`: wraps HTML/SVG elements, Text, Comment in Rust without JS setter traps.
        // - `elementsByTagWrapped(id, name, isHtmlDoc)`: DFS + wrap in one Rust pass (no CSS selector parser).
        // - `elementChildrenWrapped(id)` / `childrenWrapped(id)`: live-list compute in one Rust pass.
        {
            let wc_wf = wrap_ctx.clone();
            rt.define_method(&dom_obj_val, "wrapFast", 1, move |rt, _this, args| {
                let Some(Value::Number(id_f)) = args.first() else { return Ok(Value::Undefined) };
                if *id_f < 0.0 {
                    return Ok(Value::Null);
                }
                Ok(wc_wf.try_wrap_fast(rt, *id_f as NodeId, true).unwrap_or(Value::Undefined))
            });

            let wc_ebt = wrap_ctx.clone();
            rt.define_method(&dom_obj_val, "elementsByTagWrapped", 3, move |rt, _this, args| {
                let Some(Value::Number(id_f)) = args.first() else { return Ok(rt.new_array(Vec::new())) };
                if *id_f < 0.0 {
                    return Ok(rt.new_array(Vec::new()));
                }
                let root_id = *id_f as NodeId;
                let wanted = match args.get(1) {
                    Some(Value::String(s)) => s.to_rust_string(),
                    Some(other) => rt.to_js_string(other)?.to_rust_string(),
                    None => String::new(),
                };
                let is_html_doc = args.get(2).is_none_or(|v| rt.to_bool(v));
                let matched_ids: Vec<NodeId> = {
                    let dom = wc_ebt.state.dom.borrow();
                    if root_id >= dom.nodes.len() {
                        return Ok(rt.new_array(Vec::new()));
                    }
                    let mut out = Vec::new();
                    if wanted == "*" {
                        for n in dom.descendants(root_id) {
                            if matches!(dom.nodes[n].data, NodeData::Element(_)) {
                                out.push(n);
                            }
                        }
                    } else {
                        let lower = if is_html_doc { wanted.to_ascii_lowercase() } else { String::new() };
                        for n in dom.descendants(root_id) {
                            if let NodeData::Element(e) = &dom.nodes[n].data {
                                let ok = if is_html_doc && e.namespace == Namespace::Html {
                                    e.name == lower
                                } else {
                                    e.name == wanted
                                };
                                if ok {
                                    out.push(n);
                                }
                            }
                        }
                    }
                    out
                };
                let mut wrapped = Vec::with_capacity(matched_ids.len());
                for id in matched_ids {
                    if let Some(w) = wc_ebt.try_wrap_fast(rt, id, false) {
                        wrapped.push(w);
                    } else {
                        wrapped.push(wc_ebt.wrap_node(rt, id)?);
                    }
                }
                Ok(rt.new_array(wrapped))
            });

            let wc_ec = wrap_ctx.clone();
            rt.define_method(&dom_obj_val, "elementChildrenWrapped", 1, move |rt, _this, args| {
                let Some(Value::Number(id_f)) = args.first() else { return Ok(rt.new_array(Vec::new())) };
                if *id_f < 0.0 {
                    return Ok(rt.new_array(Vec::new()));
                }
                let root_id = *id_f as NodeId;
                let child_ids: Vec<NodeId> = {
                    let dom = wc_ec.state.dom.borrow();
                    if root_id >= dom.nodes.len() {
                        return Ok(rt.new_array(Vec::new()));
                    }
                    dom.nodes[root_id]
                        .children
                        .iter()
                        .copied()
                        .filter(|&c| matches!(dom.nodes[c].data, NodeData::Element(_)))
                        .collect()
                };
                let mut wrapped = Vec::with_capacity(child_ids.len());
                for id in child_ids {
                    if let Some(w) = wc_ec.try_wrap_fast(rt, id, false) {
                        wrapped.push(w);
                    } else {
                        wrapped.push(wc_ec.wrap_node(rt, id)?);
                    }
                }
                Ok(rt.new_array(wrapped))
            });

            let wc_nth = wrap_ctx.clone();
            rt.define_method(&dom_obj_val, "nthElementChildWrapped", 2, move |rt, _this, args| {
                let (Some(Value::Number(id_f)), Some(Value::Number(idx_f))) = (args.first(), args.get(1)) else {
                    return Ok(Value::Undefined);
                };
                if *id_f < 0.0 || *idx_f < 0.0 {
                    return Ok(Value::Undefined);
                }
                let root_id = *id_f as NodeId;
                let target_idx = *idx_f as usize;
                let found: Option<NodeId> = {
                    let dom = wc_nth.state.dom.borrow();
                    if root_id >= dom.nodes.len() {
                        return Ok(Value::Undefined);
                    }
                    let mut count = 0usize;
                    let mut hit = None;
                    for &c in &dom.nodes[root_id].children {
                        if matches!(dom.nodes[c].data, NodeData::Element(_)) {
                            if count == target_idx {
                                hit = Some(c);
                                break;
                            }
                            count += 1;
                        }
                    }
                    hit
                };
                let Some(id) = found else { return Ok(Value::Undefined) };
                if let Some(w) = wc_nth.try_wrap_fast(rt, id, false) {
                    Ok(w)
                } else {
                    wc_nth.wrap_node(rt, id)
                }
            });

            let wc_ch = wrap_ctx.clone();
            rt.define_method(&dom_obj_val, "childrenWrapped", 2, move |rt, _this, args| {
                let Some(Value::Number(id_f)) = args.first() else { return Ok(rt.new_array(Vec::new())) };
                if *id_f < 0.0 {
                    return Ok(rt.new_array(Vec::new()));
                }
                let allow_text = args.get(1).is_none_or(|v| rt.to_bool(v));
                let root_id = *id_f as NodeId;
                let child_ids: Vec<NodeId> = {
                    let dom = wc_ch.state.dom.borrow();
                    if root_id >= dom.nodes.len() {
                        return Ok(rt.new_array(Vec::new()));
                    }
                    dom.nodes[root_id].children.clone()
                };
                let mut wrapped = Vec::with_capacity(child_ids.len());
                for id in child_ids {
                    if let Some(w) = wc_ch.try_wrap_fast(rt, id, allow_text) {
                        wrapped.push(w);
                    } else {
                        wrapped.push(wc_ch.wrap_node(rt, id)?);
                    }
                }
                Ok(rt.new_array(wrapped))
            });
        }

        // Native configurable `NodeList.prototype.length` getter: avoids JS
        // getter frame overhead in tight loops while staying spec-configurable.
        let key_len = rt.property_key(&PropertyKey::String(JsStr::new("_len")));
        let nl_len_get = rt.new_function("get length", 0, move |rt, this, _args| {
            if let Some(v) = rt.fast_get_own_data_key(&this, key_len) {
                return Ok(v);
            }
            Ok(Value::Number(0.0))
        });
        let nl_proto_init = rt.rooted(node_list_proto_root);
        rt.define_accessor_with(&nl_proto_init, "length", nl_len_get, None, true, true);

        let fb_qsa_v = rt.get_prop_raw(&elem_proto, "querySelectorAll")?;
        let fb_qsa_root = rt.root(fb_qsa_v);
        let st_qsa = st_install.clone();
        let wc_qsa = wrap_ctx.clone();
        let qsa_fn = rt.new_function("querySelectorAll", 1, move |rt, this, args| {
            if !args.is_empty() {
                if let Some(Value::Number(id_f)) = rt.fast_get_own_data_key(&this, key_id) {
                    let sel = match &args[0] {
                        Value::String(s) => s.to_rust_string(),
                        other => rt.to_js_string(other)?.to_rust_string(),
                    };
                    if !sel.contains(":scope") && id_f >= 0.0 {
                        let ids = super::query_nodes_raw(rt, &st_qsa, id_f as NodeId, &sel, true)?;
                        let len = ids.len();
                        let nl_proto = rt.rooted(node_list_proto_root);
                        let nl = rt.new_object_with_prototype(&nl_proto);
                        rt.define_property(&nl, "_len", Value::Number(len as f64), false, false, false);
                        if len <= 512 {
                            // Small static NodeLists store own indexed properties directly (no HostHooks),
                            // avoiding per-read HostHooks dispatch in tight JS loops.
                            let wrappers = rt.rooted(wrappers_root);
                            for (i, &id) in ids.iter().enumerate() {
                                let w = if let Some(cached) = rt.fast_array_get(&wrappers, id) {
                                    if cached.is_object() {
                                        cached
                                    } else {
                                        wc_qsa.wrap_node(rt, id)?
                                    }
                                } else {
                                    wc_qsa.wrap_node(rt, id)?
                                };
                                rt.set_index(&nl, i as u32, w)?;
                            }
                        } else {
                            rt.set_host_hooks(&nl, Rc::new(StaticNodeListHooks { ids, wrap: wc_qsa.clone() }));
                        }
                        return Ok(nl);
                    }
                }
            }
            let fb = rt.rooted(fb_qsa_root);
            rt.call_value(&fb, &this, args)
        });
        rt.define_property(&elem_proto, "querySelectorAll", qsa_fn.clone(), true, false, true);
        rt.define_property(&doc_proto, "querySelectorAll", qsa_fn.clone(), true, false, true);
        rt.define_property(&frag_proto, "querySelectorAll", qsa_fn, true, false, true);

        let st_tr = st_install.clone();
        let wc_tr = wrap_ctx.clone();
        rt.define_method(&dom_obj_val, "tableRows", 1, move |rt, _this, args| {
            let Some(Value::Number(id_f)) = args.first() else { return Ok(rt.new_array(Vec::new())) };
            if *id_f < 0.0 {
                return Ok(rt.new_array(Vec::new()));
            }
            let id = *id_f as NodeId;
            let row_ids: Vec<NodeId> = {
                let dom = st_tr.dom.borrow();
                if id >= dom.nodes.len() {
                    return Ok(rt.new_array(Vec::new()));
                }
                let mut ids = Vec::new();
                let push_sec = |sec: NodeId, ids: &mut Vec<NodeId>| {
                    for &r in dom.children(sec) {
                        if dom.element(r).is_some_and(|e| e.is_html("tr")) {
                            ids.push(r);
                        }
                    }
                };
                for &c in dom.children(id) {
                    if dom.element(c).is_some_and(|e| e.is_html("thead")) {
                        push_sec(c, &mut ids);
                    }
                }
                for &c in dom.children(id) {
                    if let Some(e) = dom.element(c) {
                        if e.is_html("tr") {
                            ids.push(c);
                        } else if e.is_html("tbody") {
                            push_sec(c, &mut ids);
                        }
                    }
                }
                for &c in dom.children(id) {
                    if dom.element(c).is_some_and(|e| e.is_html("tfoot")) {
                        push_sec(c, &mut ids);
                    }
                }
                ids
            };
            let mut out = Vec::with_capacity(row_ids.len());
            for rid in row_ids {
                out.push(wc_tr.wrap_node(rt, rid)?);
            }
            Ok(rt.new_array(out))
        });

        // ---- 9. Native querySelector ----
        let fb_qs_v = rt.get_prop_raw(&elem_proto, "querySelector")?;
        let fb_qs_root = rt.root(fb_qs_v);
        let st_qs = st_install.clone();
        let wc_qs = wrap_ctx.clone();
        let qs_fn = rt.new_function("querySelector", 1, move |rt, this, args| {
            if !args.is_empty() {
                if let Some(Value::Number(id_f)) = rt.fast_get_own_data_key(&this, key_id) {
                    let sel = match &args[0] {
                        Value::String(s) => s.to_rust_string(),
                        other => rt.to_js_string(other)?.to_rust_string(),
                    };
                    if !sel.contains(":scope") && id_f >= 0.0 {
                        let ids = super::query_nodes_raw(rt, &st_qs, id_f as NodeId, &sel, false)?;
                        return match ids.first() {
                            Some(&hit) => wc_qs.wrap_node(rt, hit),
                            None => Ok(Value::Null),
                        };
                    }
                }
            }
            let fb = rt.rooted(fb_qs_root);
            rt.call_value(&fb, &this, args)
        });
        rt.define_property(&elem_proto, "querySelector", qs_fn.clone(), true, false, true);
        rt.define_property(&doc_proto, "querySelector", qs_fn.clone(), true, false, true);
        rt.define_property(&frag_proto, "querySelector", qs_fn, true, false, true);

        // ---- 10. Hot Node/Element tree-walk getters ----
        macro_rules! node_wrap_getter {
            ($proto:expr, $name:literal, |$dom:ident, $id:ident| $lookup:expr) => {{
                let wc = wrap_ctx.clone();
                let g = rt.new_function(concat!("get ", $name), 0, move |rt, this, _args| {
                    let Some(Value::Number(id_f)) = rt.fast_get_own_data_key(&this, key_id) else {
                        return Ok(Value::Null);
                    };
                    if id_f < 0.0 {
                        return Ok(Value::Null);
                    }
                    let $id = id_f as NodeId;
                    let target: Option<NodeId> = {
                        let $dom = wc.state.dom.borrow();
                        if $id >= $dom.nodes.len() {
                            None
                        } else {
                            (|| -> Option<NodeId> { $lookup })()
                        }
                    };
                    match target {
                        Some(t) => wc.wrap_node(rt, t),
                        None => Ok(Value::Null),
                    }
                });
                rt.define_accessor_with($proto, $name, g, None, false, true);
            }};
        }

        node_wrap_getter!(&node_proto, "firstChild", |dom, id| dom.nodes[id].children.first().copied());
        node_wrap_getter!(&node_proto, "lastChild", |dom, id| dom.nodes[id].children.last().copied());
        node_wrap_getter!(&node_proto, "nextSibling", |dom, id| {
            let parent = dom.parent(id)?;
            let idx = dom.index_in_parent(id)?;
            dom.nodes[parent].children.get(idx + 1).copied()
        });
        node_wrap_getter!(&node_proto, "previousSibling", |dom, id| {
            let parent = dom.parent(id)?;
            let idx = dom.index_in_parent(id)?;
            idx.checked_sub(1).and_then(|j| dom.nodes[parent].children.get(j).copied())
        });
        node_wrap_getter!(&node_proto, "parentNode", |dom, id| dom.parent(id));
        node_wrap_getter!(&node_proto, "parentElement", |dom, id| {
            dom.parent(id).filter(|&p| matches!(dom.nodes[p].data, NodeData::Element(_)))
        });
        // ParentNode getters live on Element, Document, and DocumentFragment (not Node).
        {
            let wc_fec = wrap_ctx.clone();
            let fec_get = rt.new_function("get firstElementChild", 0, move |rt, this, _args| {
                let Some(Value::Number(id_f)) = rt.fast_get_own_data_key(&this, key_id) else {
                    return Ok(Value::Null);
                };
                if id_f < 0.0 {
                    return Ok(Value::Null);
                }
                let id = id_f as NodeId;
                let target = {
                    let dom = wc_fec.state.dom.borrow();
                    if id >= dom.nodes.len() {
                        None
                    } else {
                        dom.nodes[id].children.iter().copied().find(|&c| matches!(dom.nodes[c].data, NodeData::Element(_)))
                    }
                };
                match target {
                    Some(t) => wc_fec.wrap_node(rt, t),
                    None => Ok(Value::Null),
                }
            });
            rt.define_accessor_with(&elem_proto, "firstElementChild", fec_get.clone(), None, false, true);
            rt.define_accessor_with(&doc_proto, "firstElementChild", fec_get.clone(), None, false, true);
            rt.define_accessor_with(&frag_proto, "firstElementChild", fec_get, None, false, true);

            let wc_lec = wrap_ctx.clone();
            let lec_get = rt.new_function("get lastElementChild", 0, move |rt, this, _args| {
                let Some(Value::Number(id_f)) = rt.fast_get_own_data_key(&this, key_id) else {
                    return Ok(Value::Null);
                };
                if id_f < 0.0 {
                    return Ok(Value::Null);
                }
                let id = id_f as NodeId;
                let target = {
                    let dom = wc_lec.state.dom.borrow();
                    if id >= dom.nodes.len() {
                        None
                    } else {
                        dom.nodes[id].children.iter().rev().copied().find(|&c| matches!(dom.nodes[c].data, NodeData::Element(_)))
                    }
                };
                match target {
                    Some(t) => wc_lec.wrap_node(rt, t),
                    None => Ok(Value::Null),
                }
            });
            rt.define_accessor_with(&elem_proto, "lastElementChild", lec_get.clone(), None, false, true);
            rt.define_accessor_with(&doc_proto, "lastElementChild", lec_get.clone(), None, false, true);
            rt.define_accessor_with(&frag_proto, "lastElementChild", lec_get, None, false, true);

            let st_cec = st_install.clone();
            let cec_get = rt.new_function("get childElementCount", 0, move |rt, this, _args| {
                let Some(Value::Number(id_f)) = rt.fast_get_own_data_key(&this, key_id) else {
                    return Ok(Value::Number(0.0));
                };
                if id_f < 0.0 {
                    return Ok(Value::Number(0.0));
                }
                let id = id_f as NodeId;
                let dom = st_cec.dom.borrow();
                let count = if id < dom.nodes.len() {
                    dom.nodes[id].children.iter().filter(|&&c| matches!(dom.nodes[c].data, NodeData::Element(_))).count()
                } else {
                    0
                };
                Ok(Value::Number(count as f64))
            });
            rt.define_accessor_with(&elem_proto, "childElementCount", cec_get.clone(), None, false, true);
            rt.define_accessor_with(&doc_proto, "childElementCount", cec_get.clone(), None, false, true);
            rt.define_accessor_with(&frag_proto, "childElementCount", cec_get, None, false, true);

            let st_hcn = st_install.clone();
            rt.define_method(&node_proto, "hasChildNodes", 0, move |rt, this, _args| {
                let Some(Value::Number(id_f)) = rt.fast_get_own_data_key(&this, key_id) else {
                    return Ok(Value::Bool(false));
                };
                if id_f < 0.0 {
                    return Ok(Value::Bool(false));
                }
                let id = id_f as NodeId;
                let dom = st_hcn.dom.borrow();
                Ok(Value::Bool(id < dom.nodes.len() && !dom.nodes[id].children.is_empty()))
            });
        }

        // nextElementSibling & previousElementSibling on both Element.prototype and CharacterData.prototype.
        let wc_nes = wrap_ctx.clone();
        let nes_get = rt.new_function("get nextElementSibling", 0, move |rt, this, _args| {
            let Some(Value::Number(id_f)) = rt.fast_get_own_data_key(&this, key_id) else {
                return Ok(Value::Null);
            };
            if id_f < 0.0 {
                return Ok(Value::Null);
            }
            let id = id_f as NodeId;
            let target = {
                let dom = wc_nes.state.dom.borrow();
                if id >= dom.nodes.len() {
                    None
                } else if let (Some(parent), Some(idx)) = (dom.parent(id), dom.index_in_parent(id)) {
                    dom.nodes[parent].children.get(idx + 1..).and_then(|rest| {
                        rest.iter().copied().find(|&c| matches!(dom.nodes[c].data, NodeData::Element(_)))
                    })
                } else {
                    None
                }
            };
            match target {
                Some(t) => wc_nes.wrap_node(rt, t),
                None => Ok(Value::Null),
            }
        });
        rt.define_accessor_with(&elem_proto, "nextElementSibling", nes_get.clone(), None, false, true);
        rt.define_accessor_with(&char_data_proto, "nextElementSibling", nes_get, None, false, true);

        let wc_pes = wrap_ctx.clone();
        let pes_get = rt.new_function("get previousElementSibling", 0, move |rt, this, _args| {
            let Some(Value::Number(id_f)) = rt.fast_get_own_data_key(&this, key_id) else {
                return Ok(Value::Null);
            };
            if id_f < 0.0 {
                return Ok(Value::Null);
            }
            let id = id_f as NodeId;
            let target = {
                let dom = wc_pes.state.dom.borrow();
                if id >= dom.nodes.len() {
                    None
                } else if let (Some(parent), Some(idx)) = (dom.parent(id), dom.index_in_parent(id)) {
                    dom.nodes[parent].children[..idx]
                        .iter()
                        .rev()
                        .copied()
                        .find(|&c| matches!(dom.nodes[c].data, NodeData::Element(_)))
                } else {
                    None
                }
            };
            match target {
                Some(t) => wc_pes.wrap_node(rt, t),
                None => Ok(Value::Null),
            }
        });
        rt.define_accessor_with(&elem_proto, "previousElementSibling", pes_get.clone(), None, false, true);
        rt.define_accessor_with(&char_data_proto, "previousElementSibling", pes_get, None, false, true);

        // ---- 11. Hot Element.{getAttribute, hasAttribute, removeAttribute, matches} ----
        let fb_ga_v = rt.get_prop_raw(&elem_proto, "getAttribute")?;
        let fb_ga_root = rt.root(fb_ga_v);
        let st_ga = st_install.clone();
        rt.define_method(&elem_proto, "getAttribute", 1, move |rt, this, args| {
            if let Some(Value::Number(id_f)) = rt.fast_get_own_data_key(&this, key_id) {
                if id_f >= 0.0 {
                    let id = id_f as NodeId;
                    let dom = st_ga.dom.borrow();
                    if let Some(el) = dom.element(id) {
                        let html = el.namespace == Namespace::Html
                            && { let f = st_ga.foreign.borrow(); f.is_empty() || !f.contains(&id) };
                        if let Some(Value::String(js)) = args.first() {
                            let units = js.as_slice();
                            if units.len() <= 64 && units.iter().all(|&u| u < 128) {
                                let mut buf = [0u8; 64];
                                for (i, &u) in units.iter().enumerate() {
                                    let b = u as u8;
                                    buf[i] = if html { b.to_ascii_lowercase() } else { b };
                                }
                                // SAFETY: all bytes are verified ASCII.
                                let name = unsafe { std::str::from_utf8_unchecked(&buf[..units.len()]) };
                                return Ok(match el.attr(name) {
                                    Some(v) => Value::str(v),
                                    None => Value::Null,
                                });
                            }
                        }
                        let raw = match args.first() {
                            Some(Value::String(s)) => s.to_rust_string(),
                            Some(other) => rt.to_js_string(other)?.to_rust_string(),
                            None => "undefined".to_string(),
                        };
                        let name = if html { raw.to_ascii_lowercase() } else { raw };
                        return Ok(match el.attr(&name) {
                            Some(v) => Value::str(v),
                            None => Value::Null,
                        });
                    }
                }
            }
            let fb = rt.rooted(fb_ga_root);
            rt.call_value(&fb, &this, args)
        });

        let fb_ha_v = rt.get_prop_raw(&elem_proto, "hasAttribute")?;
        let fb_ha_root = rt.root(fb_ha_v);
        let st_ha = st_install.clone();
        rt.define_method(&elem_proto, "hasAttribute", 1, move |rt, this, args| {
            if let Some(Value::Number(id_f)) = rt.fast_get_own_data_key(&this, key_id) {
                if id_f >= 0.0 {
                    let id = id_f as NodeId;
                    let dom = st_ha.dom.borrow();
                    if let Some(el) = dom.element(id) {
                        let html = el.namespace == Namespace::Html
                            && { let f = st_ha.foreign.borrow(); f.is_empty() || !f.contains(&id) };
                        if let Some(Value::String(js)) = args.first() {
                            let units = js.as_slice();
                            if units.len() <= 64 && units.iter().all(|&u| u < 128) {
                                let mut buf = [0u8; 64];
                                for (i, &u) in units.iter().enumerate() {
                                    let b = u as u8;
                                    buf[i] = if html { b.to_ascii_lowercase() } else { b };
                                }
                                // SAFETY: all bytes are verified ASCII.
                                let name = unsafe { std::str::from_utf8_unchecked(&buf[..units.len()]) };
                                return Ok(Value::Bool(el.attr(name).is_some()));
                            }
                        }
                        let raw = match args.first() {
                            Some(Value::String(s)) => s.to_rust_string(),
                            Some(other) => rt.to_js_string(other)?.to_rust_string(),
                            None => "undefined".to_string(),
                        };
                        let name = if html { raw.to_ascii_lowercase() } else { raw };
                        return Ok(Value::Bool(el.attr(&name).is_some()));
                    }
                }
            }
            let fb = rt.rooted(fb_ha_root);
            rt.call_value(&fb, &this, args)
        });

        let fb_ra_v = rt.get_prop_raw(&elem_proto, "removeAttribute")?;
        let fb_ra_root = rt.root(fb_ra_v);
        let st_ra = st_install.clone();
        let fl_ra = flags_install.clone();
        rt.define_method(&elem_proto, "removeAttribute", 1, move |rt, this, args| {
            if !fl_ra.dom_slow_no_docs.get() && !args.is_empty() {
                if let (Some(Value::Number(k)), Some(Value::Number(id_f))) =
                    (rt.fast_get_own_data_key(&this, key_kind), rt.fast_get_own_data_key(&this, key_id))
                {
                    if k == 1.0 && id_f >= 0.0 {
                        if let Value::String(ns) = &args[0] {
                            let name = ns.to_rust_string();
                            let is_aria_ref = matches!(
                                name.as_str(),
                                "aria-activedescendant"
                                    | "aria-controls"
                                    | "aria-describedby"
                                    | "aria-details"
                                    | "aria-errormessage"
                                    | "aria-flowto"
                                    | "aria-labelledby"
                                    | "aria-owns"
                            );
                            let fast_name = (name == "class" || name == "style" || name.starts_with("data-") || (name.starts_with("aria-") && !is_aria_ref))
                                && name.is_ascii();
                            if fast_name {
                                super::remove_attr_raw(&st_ra, id_f as NodeId, &name);
                                return Ok(Value::Undefined);
                            }
                        }
                    }
                }
            }
            let fb = rt.rooted(fb_ra_root);
            rt.call_value(&fb, &this, args)
        });

        let fb_mt_v = rt.get_prop_raw(&elem_proto, "matches")?;
        let fb_mt_root = rt.root(fb_mt_v);
        let st_mt = st_install.clone();
        rt.define_method(&elem_proto, "matches", 1, move |rt, this, args| {
            if !args.is_empty() {
                if let Some(Value::Number(id_f)) = rt.fast_get_own_data_key(&this, key_id) {
                    if id_f >= 0.0 {
                        let sel = match &args[0] {
                            Value::String(s) => s.to_rust_string(),
                            other => rt.to_js_string(other)?.to_rust_string(),
                        };
                        if !sel.contains(":scope") {
                            return Ok(Value::Bool(super::matches_raw(rt, &st_mt, id_f as NodeId, &sel)?));
                        }
                    }
                }
            }
            let fb = rt.rooted(fb_mt_root);
            rt.call_value(&fb, &this, args)
        });

        let fb_cl_v = rt.get_prop_raw(&elem_proto, "closest")?;
        let fb_cl_root = rt.root(fb_cl_v);
        let wc_cl = wrap_ctx.clone();
        rt.define_method(&elem_proto, "closest", 1, move |rt, this, args| {
            if !args.is_empty() {
                if let (Some(Value::Number(k)), Some(Value::Number(id_f))) = (
                    rt.fast_get_own_data_key(&this, key_kind),
                    rt.fast_get_own_data_key(&this, key_id),
                ) {
                    if k == 1.0 && id_f >= 0.0 {
                        let start_id = id_f as NodeId;
                        let sel = match &args[0] {
                            Value::String(s) => s.to_rust_string(),
                            other => rt.to_js_string(other)?.to_rust_string(),
                        };
                        if sel.trim() == ":fullscreen" {
                            let target = {
                                let dom = wc_cl.state.dom.borrow();
                                let fs = wc_cl.state.fullscreen_stack.borrow();
                                let mut cur = Some(start_id);
                                let mut found = None;
                                while let Some(c) = cur {
                                    if c >= dom.nodes.len()
                                        || !matches!(dom.nodes[c].data, NodeData::Element(_))
                                    {
                                        break;
                                    }
                                    if fs.contains(&c) {
                                        found = Some(c);
                                        break;
                                    }
                                    cur = dom.parent(c);
                                }
                                found
                            };
                            return match target {
                                Some(t) if t == start_id => Ok(this.clone()),
                                Some(t) => wc_cl.wrap_node(rt, t),
                                None => Ok(Value::Null),
                            };
                        }
                        let selectors = {
                            let mut cache = wc_cl.state.selector_cache.borrow_mut();
                            if let Some(entry) = cache.get(&sel) {
                                entry.clone()
                            } else {
                                let parsed =
                                    slop_css::selector::parse_selector(&sel).ok().map(Rc::new);
                                if cache.len() >= 512 {
                                    cache.clear();
                                }
                                cache.insert(sel.clone(), parsed.clone());
                                parsed
                            }
                        };
                        let Some(selectors) = selectors else {
                            return Err(rt.throw_dom_exception(
                                "SyntaxError",
                                &format!("'{sel}' is not a valid selector"),
                            ));
                        };
                        let target = {
                            let dom = wc_cl.state.dom.borrow();
                            if start_id >= dom.nodes.len() {
                                None
                            } else {
                                let (target_el, is_xml) =
                                    super::match_context_for(&wc_cl.state, &dom, start_id);
                                slop_css::selector::with_match_context(target_el, is_xml, || {
                                    slop_css::selector::with_scope(Some(start_id), || {
                                        let mut cur = Some(start_id);
                                        while let Some(c) = cur {
                                            if !matches!(dom.nodes[c].data, NodeData::Element(_)) {
                                                break;
                                            }
                                            if selectors
                                                .iter()
                                                .any(|s| slop_css::matches(s, &dom, c))
                                            {
                                                return Some(c);
                                            }
                                            cur = dom.parent(c);
                                        }
                                        None
                                    })
                                })
                            }
                        };
                        return match target {
                            Some(t) if t == start_id => Ok(this.clone()),
                            Some(t) => wc_cl.wrap_node(rt, t),
                            None => Ok(Value::Null),
                        };
                    }
                }
            }
            let fb = rt.rooted(fb_cl_root);
            rt.call_value(&fb, &this, args)
        });

        // ---- 12. Native CSSStyleDeclaration (`el.style`) via HostHooks ----
        install_native_style(
            rt,
            &elem_proto,
            &css_style_proto,
            &dom_obj_val,
            set_style_fn,
            st_install.clone(),
            flags_install.clone(),
            wrappers_root,
            key_id,
            key_style,
        );

        Ok(Value::Undefined)
    });
    rt.define_property(dom_obj, "installNativeDom", install_fn, true, false, true);
}

// =========================================================================
// Part 3: Native Rust CSSStyleDeclaration (`el.style` via `HostHooks`)
// =========================================================================

#[derive(Clone)]
struct StyleDecl {
    name: String,
    name_js: JsStr,
    value: String,
    value_js: JsStr,
    important: bool,
    raw: Option<String>,
}

enum PropKind {
    CssText,
    Length,
    ParentRule,
    ProtoProp,
    CssProp {
        css_name: String,
        css_name_js: JsStr,
        is_custom: bool,
        is_known: bool,
        looks_like_style: bool,
        side_shorthand: Option<(&'static str, usize)>,
        box_sides: Option<[&'static str; 4]>,
        longhands: Vec<String>,
    },
}

struct StyleEnv {
    state: Rc<State>,
    flags: Rc<DomFastFlags>,
    wrappers: RootId,
    css_style_proto: RootId,
    empty_js: JsStr,
    important_js: JsStr,
    prop_cache: RefCell<HashMap<JsStr, Rc<PropKind>>>,
    val_cache: RefCell<HashMap<(String, String), super::CssValResult>>,
    ser_buf: RefCell<String>,
}

struct StyleHost {
    env: Rc<StyleEnv>,
    id: NodeId,
    rev: Cell<u64>,
    decls: RefCell<Vec<StyleDecl>>,
    has_expando: Cell<bool>,
}

struct StyleHooks(Rc<StyleHost>);

struct StyleProtoHooks(Rc<StyleEnv>);

fn unalias_css_name(name: &str) -> &str {
    match name {
        "font-stretch" => "font-width",
        "-webkit-appearance" => "appearance",
        "word-wrap" => "overflow-wrap",
        "grid-gap" => "gap",
        "grid-row-gap" => "row-gap",
        "grid-column-gap" => "column-gap",
        "-moz-transform" => "transform",
        "-webkit-align-content" => "align-content",
        "-webkit-align-items" => "align-items",
        "-webkit-align-self" => "align-self",
        "-webkit-flex" => "flex",
        "-webkit-flex-basis" => "flex-basis",
        "-webkit-flex-direction" => "flex-direction",
        "-webkit-flex-flow" => "flex-flow",
        "-webkit-flex-grow" => "flex-grow",
        "-webkit-flex-shrink" => "flex-shrink",
        "-webkit-flex-wrap" => "flex-wrap",
        "-webkit-justify-content" => "justify-content",
        "-webkit-order" => "order",
        "-webkit-transform" => "transform",
        "-webkit-transform-origin" => "transform-origin",
        "-webkit-transform-style" => "transform-style",
        "-webkit-perspective" => "perspective",
        "-webkit-perspective-origin" => "perspective-origin",
        "-webkit-backface-visibility" => "backface-visibility",
        "-webkit-transition" => "transition",
        "-webkit-transition-delay" => "transition-delay",
        "-webkit-transition-duration" => "transition-duration",
        "-webkit-transition-property" => "transition-property",
        "-webkit-transition-timing-function" => "transition-timing-function",
        "-webkit-animation" => "animation",
        "-webkit-animation-delay" => "animation-delay",
        "-webkit-animation-direction" => "animation-direction",
        "-webkit-animation-duration" => "animation-duration",
        "-webkit-animation-fill-mode" => "animation-fill-mode",
        "-webkit-animation-iteration-count" => "animation-iteration-count",
        "-webkit-animation-name" => "animation-name",
        "-webkit-animation-play-state" => "animation-play-state",
        "-webkit-animation-timing-function" => "animation-timing-function",
        _ => name,
    }
}

fn kebab_css_key(key: &str) -> String {
    if key == "cssFloat" {
        return "float".to_string();
    }
    if key.starts_with("--") || key.contains('-') {
        return key.to_string();
    }
    if !key.bytes().any(|b| b.is_ascii_uppercase()) {
        return key.to_string();
    }
    let mut out = String::with_capacity(key.len() + 4);
    let has_vendor = (key.starts_with("webkit") && key.as_bytes().get(6).is_some_and(u8::is_ascii_uppercase))
        || (key.starts_with("moz") && key.as_bytes().get(3).is_some_and(u8::is_ascii_uppercase))
        || (key.starts_with("ms") && key.as_bytes().get(2).is_some_and(u8::is_ascii_uppercase));
    if has_vendor {
        out.push('-');
    }
    for ch in key.chars() {
        if ch.is_ascii_uppercase() {
            out.push('-');
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

fn looks_like_style_prop(key: &str) -> bool {
    let b = key.as_bytes();
    if b.is_empty() {
        return false;
    }
    // /^[A-Za-z][A-Za-z0-9]*$/ (note optional webkit|Webkit|moz|Moz|ms prefix is a subset of this)
    if b[0].is_ascii_alphabetic() && b[1..].iter().all(|c| c.is_ascii_alphanumeric()) {
        return true;
    }
    // /^-?[a-z][a-z0-9-]*$/
    let start = if b[0] == b'-' { 1 } else { 0 };
    b.get(start).is_some_and(u8::is_ascii_lowercase)
        && b[start + 1..].iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

fn side_shorthand_info(name: &str) -> Option<(&'static str, usize)> {
    Some(match name {
        "top" => ("inset", 0),
        "right" => ("inset", 1),
        "bottom" => ("inset", 2),
        "left" => ("inset", 3),
        "margin-top" => ("margin", 0),
        "margin-right" => ("margin", 1),
        "margin-bottom" => ("margin", 2),
        "margin-left" => ("margin", 3),
        "padding-top" => ("padding", 0),
        "padding-right" => ("padding", 1),
        "padding-bottom" => ("padding", 2),
        "padding-left" => ("padding", 3),
        "inset-top" => ("inset", 0),
        "inset-right" => ("inset", 1),
        "inset-bottom" => ("inset", 2),
        "inset-left" => ("inset", 3),
        "scroll-margin-top" => ("scroll-margin", 0),
        "scroll-margin-right" => ("scroll-margin", 1),
        "scroll-margin-bottom" => ("scroll-margin", 2),
        "scroll-margin-left" => ("scroll-margin", 3),
        "scroll-padding-top" => ("scroll-padding", 0),
        "scroll-padding-right" => ("scroll-padding", 1),
        "scroll-padding-bottom" => ("scroll-padding", 2),
        "scroll-padding-left" => ("scroll-padding", 3),
        "border-top-width" => ("border-width", 0),
        "border-right-width" => ("border-width", 1),
        "border-bottom-width" => ("border-width", 2),
        "border-left-width" => ("border-width", 3),
        "border-top-style" => ("border-style", 0),
        "border-right-style" => ("border-style", 1),
        "border-bottom-style" => ("border-style", 2),
        "border-left-style" => ("border-style", 3),
        "border-top-color" => ("border-color", 0),
        "border-right-color" => ("border-color", 1),
        "border-bottom-color" => ("border-color", 2),
        "border-left-color" => ("border-color", 3),
        _ => return None,
    })
}

fn box_shorthand_sides(name: &str) -> Option<[&'static str; 4]> {
    Some(match name {
        "margin" => ["margin-top", "margin-right", "margin-bottom", "margin-left"],
        "padding" => ["padding-top", "padding-right", "padding-bottom", "padding-left"],
        "inset" => ["top", "right", "bottom", "left"],
        "scroll-margin" => ["scroll-margin-top", "scroll-margin-right", "scroll-margin-bottom", "scroll-margin-left"],
        "scroll-padding" => ["scroll-padding-top", "scroll-padding-right", "scroll-padding-bottom", "scroll-padding-left"],
        "border-width" => ["border-top-width", "border-right-width", "border-bottom-width", "border-left-width"],
        "border-style" => ["border-top-style", "border-right-style", "border-bottom-style", "border-left-style"],
        "border-color" => ["border-top-color", "border-right-color", "border-bottom-color", "border-left-color"],
        _ => return None,
    })
}

fn normalize_leading_dot(v: &str) -> Option<String> {
    if !v.as_bytes().contains(&b'.') {
        return None;
    }
    let bytes = v.as_bytes();
    let mut needs = false;
    for i in 0..bytes.len() {
        if bytes[i] == b'.' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
            let prev = if i == 0 {
                None
            } else if bytes[i - 1] == b'-' {
                if i == 1 { None } else { Some(bytes[i - 2]) }
            } else {
                Some(bytes[i - 1])
            };
            if prev.is_none_or(|p| p.is_ascii_whitespace() || p == b',' || p == b'(') {
                needs = true;
                break;
            }
        }
    }
    if !needs {
        return None;
    }
    let mut out = String::with_capacity(v.len() + 4);
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'.' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
            let prev = if i == 0 {
                None
            } else if bytes[i - 1] == b'-' {
                if i == 1 { None } else { Some(bytes[i - 2]) }
            } else {
                Some(bytes[i - 1])
            };
            if prev.is_none_or(|p| p.is_ascii_whitespace() || p == b',' || p == b'(') {
                out.push('0');
            }
        }
        let ch = v[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    Some(out)
}

fn make_val_js(val: &str, reuse: Option<&JsStr>) -> JsStr {
    if let Some(norm) = normalize_leading_dot(val) {
        JsStr::new(&norm)
    } else if let Some(js) = reuse {
        js.clone()
    } else {
        JsStr::new(val)
    }
}

fn trim_css_ws(s: &str) -> &str {
    s.trim_matches(|c: char| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0c'))
}

fn split_css_value(v: &str) -> Vec<&str> {
    let s = v.trim();
    let mut parts = Vec::new();
    let mut depth = 0u32;
    let mut start: Option<usize> = None;
    for (i, c) in s.char_indices() {
        if c == '(' {
            depth += 1;
        } else if c == ')' && depth > 0 {
            depth -= 1;
        }
        if c.is_whitespace() && depth == 0 {
            if let Some(st) = start.take() {
                parts.push(&s[st..i]);
            }
            continue;
        }
        if start.is_none() {
            start = Some(i);
        }
    }
    if let Some(st) = start {
        parts.push(&s[st..]);
    }
    parts
}

fn split_css_declarations(text: &str) -> Vec<&str> {
    if !text.bytes().any(|b| matches!(b, b'(' | b'\'' | b'"' | b'\\' | b'/' | b'{' | b'}' | b'@')) {
        return text.split(';').collect();
    }
    let bytes = text.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut depth = 0i32;
    let mut quote = 0u8;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            i += 2;
            continue;
        }
        if quote != 0 {
            if b == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        if b == b'"' || b == b'\'' {
            quote = b;
        } else if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            if let Some(rel) = text[i + 2..].find("*/") {
                i = i + 2 + rel + 2;
                continue;
            } else {
                break;
            }
        } else if matches!(b, b'(' | b'[' | b'{') {
            depth += 1;
        } else if matches!(b, b')' | b']' | b'}') && depth > 0 {
            depth -= 1;
            if depth == 0 && b == b'}' && text[start..i].trim_start().starts_with('@') {
                parts.push("");
                start = i + 1;
            }
        } else if b == b';' && depth == 0 {
            parts.push(&text[start..i]);
            start = i + 1;
        }
        i += 1;
    }
    parts.push(&text[start..]);
    parts
}

fn is_valid_css_ident_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(c0) = chars.next() else { return false };
    if name.starts_with("--") {
        return name.len() > 2 && name[2..].chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || (c as u32) >= 0x80);
    }
    let first = if c0 == '-' {
        let Some(c1) = chars.next() else { return false };
        c1
    } else {
        c0
    };
    if !(first.is_ascii_alphabetic() || first == '_' || (first as u32) >= 0x80) {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || (c as u32) >= 0x80)
}

fn strip_important(val: &str) -> (&str, bool) {
    if !val.as_bytes().contains(&b'!') {
        return (val, false);
    }
    let trimmed = val.trim_end();
    if trimmed.len() >= 9 {
        let tail_start = trimmed.len() - 9;
        if trimmed.is_char_boundary(tail_start) && trimmed[tail_start..].eq_ignore_ascii_case("important") {
            let before = trimmed[..tail_start].trim_end();
            if let Some(rest) = before.strip_suffix('!') {
                return (rest.trim_end(), true);
            }
        }
    }
    (val, false)
}

impl StyleEnv {
    fn parse_value_cached(&self, name: &str, value: &str) -> super::CssValResult {
        {
            let cache = self.val_cache.borrow();
            // Lookup without allocation when possible by scanning? HashMap<(String, String)> needs owned lookup or Borrow.
            // Most values are short; cache hit avoids full CSS tokenizer + grammar validation (~1-3 us).
            if let Some(r) = cache.get(&(name.to_string(), value.to_string())) {
                return r.clone();
            }
        }
        let res = super::css_parse_value_raw(name, value);
        let mut cache = self.val_cache.borrow_mut();
        if cache.len() >= 1024 {
            cache.clear();
        }
        cache.insert((name.to_string(), value.to_string()), res.clone());
        res
    }

    fn prop_meta(&self, rt: &mut Runtime, js_key: &JsStr) -> Rc<PropKind> {
        if let Some(hit) = self.prop_cache.borrow().get(js_key) {
            return hit.clone();
        }
        let key = js_key.to_rust_string();
        let meta = match key.as_str() {
            "cssText" => PropKind::CssText,
            "length" => PropKind::Length,
            "parentRule" => PropKind::ParentRule,
            "getPropertyValue" | "getPropertyPriority" | "setProperty" | "removeProperty" | "item" => PropKind::ProtoProp,
            _ => {
                let proto = rt.rooted(self.css_style_proto);
                let obj_proto = rt.prototype_of(&proto);
                let is_custom = key.starts_with("--");
                let looks = looks_like_style_prop(&key);
                let raw_css = kebab_css_key(&key);
                let css_name = if is_custom {
                    raw_css
                } else {
                    let lower = raw_css.to_ascii_lowercase();
                    unalias_css_name(&lower).to_string()
                };
                let is_known = if is_custom {
                    false
                } else if looks {
                    super::css_property_known_raw(&css_name)
                } else {
                    false
                };
                if !is_known && !is_custom && (rt.has_own_prop(&proto, &key) || rt.has_own_prop(&obj_proto, &key)) {
                    PropKind::ProtoProp
                } else {
                    let side_shorthand = if is_custom { None } else { side_shorthand_info(&css_name) };
                    let box_sides = if is_custom { None } else { box_shorthand_sides(&css_name) };
                    let longhands = if is_custom || !is_known {
                        Vec::new()
                    } else {
                        super::css_longhands_raw(&css_name)
                    };
                    let css_name_js = JsStr::new(&css_name);
                    PropKind::CssProp {
                        css_name,
                        css_name_js,
                        is_custom,
                        is_known,
                        looks_like_style: looks,
                        side_shorthand,
                        box_sides,
                        longhands,
                    }
                }
            }
        };
        let rc = Rc::new(meta);
        let mut cache = self.prop_cache.borrow_mut();
        if cache.len() >= 1024 {
            cache.clear();
        }
        cache.insert(js_key.clone(), rc.clone());
        rc
    }
}

fn parse_style_decls(env: &StyleEnv, text: &str) -> Vec<StyleDecl> {
    let mut raw_list: Vec<StyleDecl> = Vec::new();
    for part in split_css_declarations(text) {
        let Some(colon) = part.find(':') else { continue };
        let name_raw = part[..colon].trim();
        let val_raw = part[colon + 1..].trim();
        let is_custom = name_raw.starts_with("--");
        if name_raw.is_empty() || (!is_custom && val_raw.is_empty()) || !is_valid_css_ident_name(name_raw) {
            continue;
        }
        let (val_no_imp, important) = strip_important(val_raw);
        let name = if is_custom {
            name_raw.to_string()
        } else {
            name_raw.to_ascii_lowercase()
        };
        let (value, raw) = if is_custom {
            (if val_no_imp.is_empty() { " ".to_string() } else { val_no_imp.to_string() }, None)
        } else {
            let unaliased = unalias_css_name(&name);
            match env.parse_value_cached(unaliased, val_no_imp) {
                super::CssValResult::Canonical(c) if c != val_no_imp => (c, Some(val_no_imp.to_string())),
                _ => (val_no_imp.to_string(), None),
            }
        };
        let name_js = JsStr::new(&name);
        let value_js = make_val_js(&value, None);
        raw_list.push(StyleDecl { name, name_js, value, value_js, important, raw });
    }
    if raw_list.len() <= 1 {
        return raw_list;
    }
    let mut kept: Vec<StyleDecl> = Vec::with_capacity(raw_list.len());
    for d in raw_list {
        if !d.important {
            let blocked = kept.iter().any(|e| {
                e.important
                    && (e.name == d.name
                        || (!e.name.starts_with("--") && super::css_longhands_raw(&e.name).iter().any(|l| l == &d.name)))
            });
            if blocked {
                continue;
            }
        }
        if let Some(pos) = kept.iter().position(|e| e.name == d.name) {
            kept.remove(pos);
        }
        kept.push(d);
    }
    kept
}

fn find_side_from_shorthand(decls: &[StyleDecl], name: &str, side_info: (&str, usize)) -> Option<(String, bool)> {
    let (shorthand, side_idx) = side_info;
    for d in decls.iter().rev() {
        if d.name == name {
            return Some((d.value.clone(), d.important));
        }
        if d.name == shorthand {
            if d.value.to_ascii_lowercase().contains("var(") {
                return Some((String::new(), d.important));
            }
            let parts = split_css_value(&d.value);
            if parts.is_empty() || parts.len() > 4 {
                return None;
            }
            const PICK: [[usize; 4]; 4] = [
                [0, 0, 0, 0],
                [0, 1, 0, 1],
                [0, 1, 2, 1],
                [0, 1, 2, 3],
            ];
            return Some((parts[PICK[parts.len() - 1][side_idx]].to_string(), d.important));
        }
    }
    None
}

fn find_longhand_from_shorthand(decls: &[StyleDecl], name: &str) -> Option<(String, bool)> {
    if name.starts_with("--") {
        return None;
    }
    let mut best: Option<(String, bool)> = None;
    for d in decls.iter().rev() {
        let cand = if d.name == name {
            Some((d.value.clone(), d.important))
        } else if !d.name.starts_with("--") {
            super::css_longhand_of_raw(&d.name, &d.value, name).map(|v| (v, d.important))
        } else {
            None
        };
        let Some(c) = cand else { continue };
        match &best {
            None => {
                if c.1 {
                    return Some(c);
                }
                best = Some(c);
            }
            Some(_) => {
                if c.1 {
                    return Some(c);
                }
            }
        }
    }
    best
}

impl StyleHost {
    fn sync(&self) {
        let cur_rev = self.env.state.external_style_rev.get();
        if self.rev.get() == cur_rev {
            return;
        }
        let attr_opt: Option<String> = {
            let dom = self.env.state.dom.borrow();
            if self.id < dom.nodes.len() {
                dom.attribute_ns(self.id, None, "style").map(|a| a.value.clone())
            } else {
                None
            }
        };
        let mut decls = self.decls.borrow_mut();
        match attr_opt.as_deref() {
            None | Some("") => decls.clear(),
            Some(text) => *decls = parse_style_decls(&self.env, text),
        }
        self.rev.set(cur_rev);
    }

    fn get_property_value_fast(&self, css_name: &str, is_custom: bool, side_shorthand: Option<(&'static str, usize)>) -> Value {
        self.sync();
        let decls = self.decls.borrow();
        if decls.is_empty() {
            return Value::String(self.env.empty_js.clone());
        }
        // Fast path: check direct exact match at the tail when no shorthand can shadow it.
        if is_custom {
            for d in decls.iter().rev() {
                if d.name == css_name {
                    return Value::String(d.value_js.clone());
                }
            }
            return Value::String(self.env.empty_js.clone());
        }
        if css_name == "flex" {
            // If the latest `flex` or `flex-*` declaration is a `flex` shorthand
            // containing a `var(...)` substitution (pending-substitution value),
            // return it verbatim instead of expanding it into `1 1 var(...)`.
            for d in decls.iter().rev() {
                if d.name == "flex" {
                    if d.value.to_ascii_lowercase().contains("var(") {
                        return Value::String(d.value_js.clone());
                    }
                    break;
                } else if matches!(d.name.as_str(), "flex-grow" | "flex-shrink" | "flex-basis") {
                    break;
                }
            }
            let g = find_longhand_from_shorthand(&decls, "flex-grow");
            let sh = find_longhand_from_shorthand(&decls, "flex-shrink");
            let b = find_longhand_from_shorthand(&decls, "flex-basis");
            if let (Some((gv, gi)), Some((sv, si)), Some((bv, bi))) = (g, sh, b) {
                if gi == si && si == bi {
                    if gv == sv && sv == bv && matches!(gv.as_str(), "inherit" | "initial" | "unset" | "revert" | "revert-layer") {
                        return Value::str(&gv);
                    }
                    let combined = format!("{gv} {sv} {bv}");
                    if let Some(parsed) = super::css_canonical_raw("flex", &combined) {
                        return Value::str(&parsed);
                    }
                    return Value::str(&combined);
                }
            }
            if !decls.iter().any(|d| d.name == "flex") {
                return Value::String(self.env.empty_js.clone());
            }
        }
        if css_name == "mask" || css_name == "-webkit-mask" {
            let mut mask_idx: Option<usize> = None;
            let mut has_mask_lh_after = false;
            for (i, d) in decls.iter().enumerate() {
                if d.name == css_name {
                    mask_idx = Some(i);
                    has_mask_lh_after = false;
                } else if mask_idx.is_some() && d.name.starts_with("mask-") {
                    has_mask_lh_after = true;
                }
            }
            if has_mask_lh_after {
                let get = |p: &str| find_longhand_from_shorthand(&decls, p).map(|x| x.0).unwrap_or_default();
                let border_defaults = [
                    ("mask-border-mode", "alpha"),
                    ("mask-border-outset", "0"),
                    ("mask-border-repeat", "stretch"),
                    ("mask-border-slice", "0"),
                    ("mask-border-source", "none"),
                    ("mask-border-width", "auto"),
                ];
                if border_defaults.iter().all(|&(p, def)| {
                    let v = get(p);
                    v.is_empty() || v == def
                }) {
                    let img = { let v = get("mask-image"); if v.is_empty() { "none".to_string() } else { v } };
                    let pos = { let v = get("mask-position"); if v.is_empty() { "0% 0%".to_string() } else { v } };
                    let sz = { let v = get("mask-size"); if v.is_empty() { "auto".to_string() } else { v } };
                    let rep = { let v = get("mask-repeat"); if v.is_empty() { "repeat".to_string() } else { v } };
                    let orig = { let v = get("mask-origin"); if v.is_empty() { "border-box".to_string() } else { v } };
                    let clip = { let v = get("mask-clip"); if v.is_empty() { "border-box".to_string() } else { v } };
                    let comp = { let v = get("mask-composite"); if v.is_empty() { "add".to_string() } else { v } };
                    let mode = { let v = get("mask-mode"); if v.is_empty() { "match-source".to_string() } else { v } };
                    let pos_sz = if sz != "auto" { format!("{pos} / {sz}") } else { pos };
                    let combined = format!("{img} {pos_sz} {rep} {orig} {clip} {comp} {mode}");
                    if let Some(parsed) = super::css_canonical_raw("mask", &combined) {
                        return Value::str(&parsed);
                    }
                }
            }
        }
        // Super-fast common path: if the last matching decl is at the very end, or no other decl is a shorthand
        // (e.g. `opacity` and `margin-left` in tight animation/benchmark loops), avoid calling css_longhand_of_raw!
        if let Some(last_pos) = decls.iter().rposition(|d| d.name == css_name) {
            let mut shadowed_by_important = false;
            if !decls[last_pos].important {
                for d in decls.iter() {
                    if d.important && d.name != css_name && !d.name.starts_with("--") {
                        shadowed_by_important = true;
                        break;
                    }
                }
            }
            if !shadowed_by_important {
                let mut has_later_shorthand = false;
                for d in &decls[last_pos + 1..] {
                    if !d.name.starts_with("--")
                        && (box_shorthand_sides(&d.name).is_some() || !super::css_longhands_raw(&d.name).is_empty())
                    {
                        has_later_shorthand = true;
                        break;
                    }
                }
                if !has_later_shorthand {
                    let cur = &decls[last_pos];
                    if !css_name.starts_with("--") && cur.value.to_ascii_lowercase().contains("var(") {
                        let lhs = super::css_longhands_raw(css_name);
                        let box_sides = box_shorthand_sides(css_name);
                        let overridden = decls[last_pos + 1..].iter().any(|later| {
                            (!cur.important || later.important)
                                && (box_sides.is_some_and(|sides| sides.contains(&later.name.as_str()))
                                    || lhs.iter().any(|l| l == &later.name))
                        });
                        if overridden {
                            return Value::String(self.env.empty_js.clone());
                        }
                    }
                    return Value::String(cur.value_js.clone());
                }
            }
        }
        if let Some(si) = side_shorthand {
            if let Some((v, _)) = find_side_from_shorthand(&decls, css_name, si) {
                return Value::String(make_val_js(&v, None));
            }
        }
        if let Some((v, _)) = find_longhand_from_shorthand(&decls, css_name) {
            return Value::String(make_val_js(&v, None));
        }
        for d in decls.iter().rev() {
            if d.name == css_name {
                return Value::String(d.value_js.clone());
            }
        }
        Value::String(self.env.empty_js.clone())
    }

    fn get_property_priority(&self, raw_name: &str) -> Value {
        self.sync();
        let name = unalias_css_name(raw_name);
        let decls = self.decls.borrow();
        for d in decls.iter().rev() {
            if d.name == name {
                return if d.important {
                    Value::String(self.env.important_js.clone())
                } else {
                    Value::String(self.env.empty_js.clone())
                };
            }
        }
        Value::String(self.env.empty_js.clone())
    }

    fn get_css_text(&self) -> Value {
        self.sync();
        let decls = self.decls.borrow();
        if decls.is_empty() {
            return Value::String(self.env.empty_js.clone());
        }
        let mut kept: Vec<&StyleDecl> = Vec::with_capacity(decls.len());
        for d in decls.iter() {
            if let Some(at) = kept.iter().position(|x| x.name == d.name) {
                if kept[at].important && !d.important {
                    continue;
                }
                kept.remove(at);
            }
            kept.push(d);
        }
        let mut buf = self.env.ser_buf.borrow_mut();
        buf.clear();
        for (i, p) in kept.iter().enumerate() {
            if i > 0 {
                buf.push(' ');
            }
            buf.push_str(&p.name);
            buf.push_str(": ");
            buf.push_str(&p.value);
            if p.important {
                buf.push_str(" !important");
            }
            buf.push(';');
        }
        Value::str(&buf)
    }

    fn flush_to_dom(&self, rt: &mut Runtime, force_empty_attr: bool) -> Result<(), Value> {
        let is_empty = self.decls.borrow().is_empty();
        if is_empty && !force_empty_attr {
            if !self.env.flags.dom_slow_no_docs.get() {
                super::remove_style_attr_fast(&self.env.state, self.id);
                return Ok(());
            }
            let wrappers = rt.rooted(self.env.wrappers);
            if let Some(el) = rt.fast_array_get(&wrappers, self.id) {
                if let Ok(f) = rt.get_prop_raw(&el, "removeAttributeNS") {
                    rt.call_value(&f, &el, &[Value::Null, Value::str("style")])?;
                    self.rev.set(self.env.state.external_style_rev.get());
                    return Ok(());
                }
            }
            super::remove_style_attr_fast(&self.env.state, self.id);
            return Ok(());
        }
        let mut buf = self.env.ser_buf.borrow_mut();
        buf.clear();
        {
            let decls = self.decls.borrow();
            for (i, p) in decls.iter().enumerate() {
                if i > 0 {
                    buf.push_str("; ");
                }
                buf.push_str(&p.name);
                buf.push_str(": ");
                buf.push_str(&p.value);
                if p.important {
                    buf.push_str(" !important");
                }
            }
            if !decls.is_empty() {
                buf.push(';');
            }
        }
        if !self.env.flags.dom_slow_no_docs.get() {
            super::set_style_attr_fast(&self.env.state, self.id, &buf);
            return Ok(());
        }
        let text = buf.clone();
        drop(buf);
        let wrappers = rt.rooted(self.env.wrappers);
        if let Some(el) = rt.fast_array_get(&wrappers, self.id) {
            if let Ok(f) = rt.get_prop_raw(&el, "setAttributeNS") {
                rt.call_value(&f, &el, &[Value::Null, Value::str("style"), Value::str(&text)])?;
                self.rev.set(self.env.state.external_style_rev.get());
                return Ok(());
            }
        }
        super::set_style_attr_fast(&self.env.state, self.id, &text);
        Ok(())
    }

    fn set_css_text(&self, rt: &mut Runtime, value: &Value) -> Result<(), Value> {
        let raw_s = match value {
            Value::Null | Value::Undefined => String::new(),
            Value::String(s) => s.to_rust_string(),
            other => rt.to_js_string(other)?.to_rust_string(),
        };
        let parsed = parse_style_decls(&self.env, &raw_s);
        let mut dedup: Vec<StyleDecl> = Vec::with_capacity(parsed.len());
        for d in parsed {
            if let Some(at) = dedup.iter().position(|x| x.name == d.name) {
                dedup.remove(at);
            }
            dedup.push(d);
        }
        *self.decls.borrow_mut() = dedup;
        self.rev.set(self.env.state.external_style_rev.get());
        self.flush_to_dom(rt, true)
    }

    fn set_property_core(
        &self,
        rt: &mut Runtime,
        css_name: &str,
        css_name_js: Option<&JsStr>,
        is_custom: bool,
        box_sides: Option<[&'static str; 4]>,
        longhands: &[String],
        value: &Value,
        priority: Option<&Value>,
    ) -> Result<(), Value> {
        let mut imp = false;
        if let Some(p) = priority {
            if !p.is_undefined() && !p.is_null() {
                let ps = match p {
                    Value::String(s) => s.to_rust_string(),
                    other => rt.to_js_string(other)?.to_rust_string(),
                };
                if !ps.is_empty() {
                    if !ps.eq_ignore_ascii_case("important") {
                        return Ok(());
                    }
                    imp = true;
                }
            }
        }
        let (given_str, reuse_js) = match value {
            Value::Null => (String::new(), None),
            Value::String(js) => {
                let s = js.to_rust_string();
                (s, Some(js))
            }
            other => (rt.to_js_string(other)?.to_rust_string(), None),
        };
        let trimmed = trim_css_ws(&given_str);
        let is_exact_js = reuse_js.filter(|_| trimmed.len() == given_str.len());
        let mut str_val = if is_custom && trimmed.is_empty() && !given_str.is_empty() {
            " ".to_string()
        } else {
            trimmed.to_string()
        };
        let raw_val = str_val.clone();
        let mut val_reuse_js = is_exact_js;
        if !str_val.is_empty() {
            match self.env.parse_value_cached(css_name, &str_val) {
                super::CssValResult::Invalid => return Ok(()),
                super::CssValResult::ValidAsIs => {}
                super::CssValResult::Canonical(c) => {
                    if c != str_val {
                        str_val = c;
                        val_reuse_js = None;
                    }
                }
            }
        }

        self.sync();

        // Fast path: replacing an existing non-shorthand property with exact same value at end.
        if box_sides.is_none() && !str_val.is_empty() {
            let decls = self.decls.borrow();
            let mut hit: Option<usize> = None;
            let mut count = 0usize;
            for (i, d) in decls.iter().enumerate() {
                if d.name == css_name {
                    hit = Some(i);
                    count += 1;
                }
            }
            if count == 1 && hit == Some(decls.len() - 1) && decls[decls.len() - 1].value == str_val && decls[decls.len() - 1].important == imp {
                return Ok(());
            }
        }

        // Removing a longhand that only a shorthand set splits the shorthand into its other longhands.
        if str_val.is_empty() && !is_custom && box_sides.is_none() {
            let has_direct = self.decls.borrow().iter().any(|d| d.name == css_name);
            if !has_direct {
                let split_idx: Option<(usize, Vec<StyleDecl>)> = {
                    let old = self.decls.borrow();
                    let mut found = None;
                    for i in (0..old.len()).rev() {
                        let d = &old[i];
                        if d.name.starts_with("--") || super::css_longhand_of_raw(&d.name, &d.value, css_name).is_none() {
                            continue;
                        }
                        let mut rest = Vec::new();
                        for l in super::css_longhands_raw(&d.name) {
                            if l == css_name || old[i + 1..].iter().any(|x| x.name == l) {
                                continue;
                            }
                            if let Some(v) = super::css_longhand_of_raw(&d.name, &d.value, &l) {
                                let name_js = JsStr::new(&l);
                                let value_js = make_val_js(&v, None);
                                rest.push(StyleDecl {
                                    name: l,
                                    name_js,
                                    value: v,
                                    value_js,
                                    important: d.important,
                                    raw: None,
                                });
                            }
                        }
                        found = Some((i, rest));
                        break;
                    }
                    found
                };
                if let Some((idx, rest)) = split_idx {
                    {
                        let mut decls = self.decls.borrow_mut();
                        let tail = decls.split_off(idx + 1);
                        decls.pop();
                        decls.extend(rest);
                        decls.extend(tail);
                    }
                    return self.flush_to_dom(rt, false);
                }
            }
        }

        {
            let mut decls = self.decls.borrow_mut();
            let covers = |n: &str| -> bool {
                if n == css_name {
                    return true;
                }
                if let Some(sides) = box_sides {
                    return sides.contains(&n);
                }
                if !longhands.is_empty() {
                    return longhands.iter().any(|l| l == n);
                }
                false
            };
            decls.retain(|p| !covers(&p.name) || (p.important && !imp && p.name != css_name));
            if !str_val.is_empty() {
                let raw = if raw_val != str_val { Some(raw_val) } else { None };
                let name_js = css_name_js.cloned().unwrap_or_else(|| JsStr::new(css_name));
                let value_js = make_val_js(&str_val, val_reuse_js);
                decls.push(StyleDecl {
                    name: css_name.to_string(),
                    name_js,
                    value: str_val,
                    value_js,
                    important: imp,
                    raw,
                });
            }
        }
        self.flush_to_dom(rt, false)
    }
}

impl HostHooks for StyleHooks {
    fn get(&self, rt: &mut Runtime, this: &Value, key: &PropertyKey) -> Result<Option<Value>, Value> {
        match key {
            PropertyKey::Symbol(_) => Ok(None),
            PropertyKey::Index(i) => {
                self.0.sync();
                let decls = self.0.decls.borrow();
                Ok(decls.get(*i as usize).map(|d| Value::String(d.name_js.clone())))
            }
            PropertyKey::String(js_key) => {
                let meta = self.0.env.prop_meta(rt, js_key);
                match &*meta {
                    PropKind::CssText => Ok(Some(self.0.get_css_text())),
                    PropKind::Length => {
                        self.0.sync();
                        Ok(Some(Value::Number(self.0.decls.borrow().len() as f64)))
                    }
                    PropKind::ParentRule => Ok(Some(Value::Null)),
                    PropKind::ProtoProp => Ok(None),
                    PropKind::CssProp { css_name, is_custom, is_known, looks_like_style, side_shorthand, .. } => {
                        if !*is_known && !*is_custom {
                            if self.0.has_expando.get() && rt.has_own_prop(this, &js_key.to_rust_string()) {
                                return Ok(None);
                            }
                            if !*looks_like_style {
                                return Ok(None);
                            }
                        }
                        Ok(Some(self.0.get_property_value_fast(css_name, *is_custom, *side_shorthand)))
                    }
                }
            }
        }
    }

    fn set(&self, rt: &mut Runtime, _this: &Value, key: &PropertyKey, value: &Value) -> Result<bool, Value> {
        let PropertyKey::String(js_key) = key else { return Ok(false) };
        let meta = self.0.env.prop_meta(rt, js_key);
        match &*meta {
            PropKind::CssText => {
                self.0.set_css_text(rt, value)?;
                Ok(true)
            }
            PropKind::Length | PropKind::ParentRule => Ok(true),
            PropKind::ProtoProp => {
                self.0.has_expando.set(true);
                Ok(false)
            }
            PropKind::CssProp { css_name, css_name_js, is_custom, is_known, looks_like_style, box_sides, longhands, .. } => {
                if !*is_custom && (!*looks_like_style || !*is_known) {
                    self.0.has_expando.set(true);
                    return Ok(false);
                }
                self.0.set_property_core(
                    rt,
                    css_name,
                    Some(css_name_js),
                    *is_custom,
                    *box_sides,
                    longhands,
                    value,
                    None,
                )?;
                Ok(true)
            }
        }
    }

    fn has(&self, _rt: &mut Runtime, _this: &Value, key: &PropertyKey) -> bool {
        match key {
            PropertyKey::Index(i) => {
                self.0.sync();
                (*i as usize) < self.0.decls.borrow().len()
            }
            _ => false,
        }
    }

    fn own_keys(&self, _rt: &mut Runtime, _this: &Value) -> Vec<PropertyKey> {
        self.0.sync();
        let len = self.0.decls.borrow().len();
        (0..len).map(|i| PropertyKey::Index(i as u32)).collect()
    }
}

impl HostHooks for StyleProtoHooks {
    fn has(&self, rt: &mut Runtime, _this: &Value, key: &PropertyKey) -> bool {
        let PropertyKey::String(js_key) = key else { return false };
        let meta = self.0.prop_meta(rt, js_key);
        match &*meta {
            PropKind::CssText | PropKind::Length | PropKind::ParentRule => true,
            PropKind::CssProp { looks_like_style, is_known, .. } => *looks_like_style && *is_known,
            PropKind::ProtoProp => false,
        }
    }
}

fn install_native_style(
    rt: &mut Runtime,
    elem_proto: &Value,
    css_style_proto: &Value,
    dom_obj: &Value,
    set_style_fn: Value,
    state: Rc<State>,
    flags: Rc<DomFastFlags>,
    wrappers: RootId,
    key_id: PropKey,
    key_style: PropKey,
) {
    let css_style_proto_root = rt.root(css_style_proto.clone());
    let env = Rc::new(StyleEnv {
        state,
        flags,
        wrappers,
        css_style_proto: css_style_proto_root,
        empty_js: JsStr::empty(),
        important_js: JsStr::new("important"),
        prop_cache: RefCell::new(HashMap::new()),
        val_cache: RefCell::new(HashMap::new()),
        ser_buf: RefCell::new(String::with_capacity(128)),
    });

    // Prototype hooks so `'display' in el.style` is true while `el.style.hasOwnProperty('x')` is false.
    rt.set_host_hooks(css_style_proto, Rc::new(StyleProtoHooks(env.clone())));

    // Prototype methods on CSSStyleDeclaration.prototype.
    rt.define_method(css_style_proto, "getPropertyValue", 1, |rt, this, args| {
        let Some(host) = rt.host_data::<StyleHost>(&this) else {
            return Err(rt.throw_type_error("Illegal invocation"));
        };
        let raw = match args.first() {
            Some(Value::String(s)) => s.to_rust_string(),
            Some(other) => rt.to_js_string(other)?.to_rust_string(),
            None => "undefined".to_string(),
        };
        let is_custom = raw.starts_with("--");
        let name = if is_custom {
            raw
        } else {
            let lower = raw.to_ascii_lowercase();
            unalias_css_name(&lower).to_string()
        };
        let side = if is_custom { None } else { side_shorthand_info(&name) };
        Ok(host.get_property_value_fast(&name, is_custom, side))
    });

    rt.define_method(css_style_proto, "getPropertyPriority", 1, |rt, this, args| {
        let Some(host) = rt.host_data::<StyleHost>(&this) else {
            return Err(rt.throw_type_error("Illegal invocation"));
        };
        let raw = match args.first() {
            Some(Value::String(s)) => s.to_rust_string(),
            Some(other) => rt.to_js_string(other)?.to_rust_string(),
            None => "undefined".to_string(),
        };
        Ok(host.get_property_priority(&raw))
    });

    rt.define_method(css_style_proto, "setProperty", 2, |rt, this, args| {
        let Some(host) = rt.host_data::<StyleHost>(&this) else {
            return Err(rt.throw_type_error("Illegal invocation"));
        };
        let raw = match args.first() {
            Some(Value::String(s)) => s.to_rust_string(),
            Some(other) => rt.to_js_string(other)?.to_rust_string(),
            None => "undefined".to_string(),
        };
        let is_custom = raw.starts_with("--");
        let name = if is_custom {
            raw
        } else {
            let lower = raw.to_ascii_lowercase();
            unalias_css_name(&lower).to_string()
        };
        let box_sides = if is_custom { None } else { box_shorthand_sides(&name) };
        let longhands = if is_custom { Vec::new() } else { super::css_longhands_raw(&name) };
        let val = args.get(1).unwrap_or(&Value::Undefined);
        let prio = args.get(2);
        host.set_property_core(rt, &name, None, is_custom, box_sides, &longhands, val, prio)?;
        Ok(Value::Undefined)
    });

    rt.define_method(css_style_proto, "removeProperty", 1, |rt, this, args| {
        let Some(host) = rt.host_data::<StyleHost>(&this) else {
            return Err(rt.throw_type_error("Illegal invocation"));
        };
        let raw = match args.first() {
            Some(Value::String(s)) => s.to_rust_string(),
            Some(other) => rt.to_js_string(other)?.to_rust_string(),
            None => "undefined".to_string(),
        };
        let is_custom = raw.starts_with("--");
        let name = if is_custom {
            raw
        } else {
            let lower = raw.to_ascii_lowercase();
            unalias_css_name(&lower).to_string()
        };
        let side = if is_custom { None } else { side_shorthand_info(&name) };
        let old = host.get_property_value_fast(&name, is_custom, side);
        let box_sides = if is_custom { None } else { box_shorthand_sides(&name) };
        let longhands = if is_custom { Vec::new() } else { super::css_longhands_raw(&name) };
        let empty = Value::String(host.env.empty_js.clone());
        host.set_property_core(rt, &name, None, is_custom, box_sides, &longhands, &empty, None)?;
        Ok(old)
    });

    rt.define_method(css_style_proto, "item", 1, |rt, this, args| {
        let Some(host) = rt.host_data::<StyleHost>(&this) else {
            return Err(rt.throw_type_error("Illegal invocation"));
        };
        let idx = args.first().map(|v| rt.to_number(v) as usize).unwrap_or(0);
        host.sync();
        let decls = host.decls.borrow();
        Ok(match decls.get(idx) {
            Some(d) => Value::String(d.name_js.clone()),
            None => Value::String(host.env.empty_js.clone()),
        })
    });

    // Helper for `getComputedStyle` CSS Color 4 raw inline value lookup.
    rt.define_method(dom_obj, "styleRawValue", 2, |rt, _this, args| {
        let Some(el) = args.first() else { return Ok(Value::Null) };
        let name = args.get(1).map(|v| rt.to_string(v)).unwrap_or_default();
        if let Some(style_obj) = rt.fast_get_own_data(el, "_style") {
            if let Some(host) = rt.host_data::<StyleHost>(&style_obj) {
                host.sync();
                let decls = host.decls.borrow();
                for d in decls.iter().rev() {
                    if d.name == name {
                        return Ok(match &d.raw {
                            Some(r) => Value::str(r),
                            None => Value::Null,
                        });
                    }
                }
            }
        }
        Ok(Value::Null)
    });

    // Element.prototype.style getter (preserves existing setter).
    let env_get = env.clone();
    let get_style_fn = rt.new_function("get style", 0, move |rt, this, _args| {
        if let Some(existing) = rt.fast_get_own_data_key(&this, key_style) {
            if existing.is_object() {
                return Ok(existing);
            }
        }
        let Some(Value::Number(id_f)) = rt.fast_get_own_data_key(&this, key_id) else {
            return Err(rt.throw_type_error("Illegal invocation"));
        };
        let proto = rt.rooted(env_get.css_style_proto);
        let obj = rt.new_object_with_prototype(&proto);
        let host = Rc::new(StyleHost {
            env: env_get.clone(),
            id: id_f as NodeId,
            rev: Cell::new(u64::MAX),
            decls: RefCell::new(Vec::new()),
            has_expando: Cell::new(false),
        });
        rt.set_host_data(&obj, host.clone());
        rt.set_host_hooks(&obj, Rc::new(StyleHooks(host)));
        rt.define_property(&this, "_style", obj.clone(), true, false, true);
        Ok(obj)
    });
    rt.define_accessor_with(elem_proto, "style", get_style_fn, Some(set_style_fn), false, true);
}
