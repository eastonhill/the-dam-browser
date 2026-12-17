//! Promise and the job queue (ECMA-262 §27.2). Jobs only run when the host
//! calls `Runtime::run_jobs`.

use super::R;
use crate::heap::*;
use crate::interner::atoms;
use crate::interp::{ErrKind, Job, Runtime};
use crate::ops::arg;
use crate::value::{ObjId, PropKey, Value};

pub(crate) fn init(rt: &mut Runtime) {
    let op = rt.intr.object_proto;
    let proto = rt.heap.alloc(Object::new(Some(op), Kind::Ordinary));
    rt.intr.promise_proto = proto;
    let ctor = rt.make_ctor("Promise", 1, promise_ctor, proto);
    rt.intr.promise_ctor = ctor;
    rt.def_global("Promise", Value::Object(ctor));
    rt.intr.promise_then = rt.def_fn(proto, "then", 2, then);
    rt.def_fn(proto, "catch", 1, catch);
    rt.def_fn(proto, "finally", 1, finally);
    rt.def_tag(proto, "Promise");
    rt.intr.promise_resolve_fn = rt.def_fn(ctor, "resolve", 1, resolve);
    rt.def_fn(ctor, "reject", 1, reject);
    rt.def_fn(ctor, "all", 1, all);
    rt.def_fn(ctor, "allSettled", 1, all_settled);
    rt.def_fn(ctor, "race", 1, race);
    rt.def_fn(ctor, "any", 1, any);
    rt.def_fn(ctor, "withResolvers", 0, with_resolvers);
    rt.def_fn(ctor, "try", 1, promise_try);
    rt.def_getter_sym(ctor, crate::interner::sym::SPECIES, "[Symbol.species]", species);
}

pub(crate) fn species(_rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    Ok(this.clone())
}

impl Runtime {
    pub(crate) fn new_promise(&mut self) -> ObjId {
        let p = self.intr.promise_proto;
        self.alloc(Object::new(Some(p), Kind::Promise(Box::new(PromiseData { state: PromiseState::Pending, value: Value::Undefined, reactions: Vec::new(), handled: false }))))
    }

    fn settle(&mut self, p: ObjId, state: PromiseState, value: Value) {
        let reactions = match &mut self.heap.get_mut(p).kind {
            Kind::Promise(d) => {
                if d.state != PromiseState::Pending {
                    return;
                }
                d.state = state;
                d.value = value.clone();
                if state == PromiseState::Rejected && !d.handled {
                    self.unhandled.push(p);
                }
                std::mem::take(&mut d.reactions)
            }
            _ => return,
        };
        let want_reject = state == PromiseState::Rejected;
        for r in reactions {
            if r.is_reject == want_reject {
                self.jobs.push_back(Job::Reaction { reaction: r, arg: value.clone() });
            }
        }
    }

    pub(crate) fn fulfill_promise(&mut self, p: ObjId, v: Value) {
        self.settle(p, PromiseState::Fulfilled, v);
    }
    pub(crate) fn reject_promise(&mut self, p: ObjId, v: Value) {
        self.settle(p, PromiseState::Rejected, v);
    }

    /// The promise resolve function's algorithm (§27.2.1.3.2).
    pub(crate) fn resolve_promise(&mut self, p: ObjId, resolution: Value) {
        let ro = match &resolution {
            Value::Object(o) => *o,
            _ => return self.fulfill_promise(p, resolution),
        };
        if ro == p {
            let e = self.type_error("Chaining cycle detected for promise");
            return self.reject_promise(p, e);
        }
        let then = match self.get_o(ro, PropKey::Atom(atoms::THEN)) {
            Ok(t) => t,
            Err(e) => return self.reject_promise(p, e),
        };
        if !self.is_callable(&then) {
            return self.fulfill_promise(p, resolution);
        }
        self.jobs.push_back(Job::Thenable { promise: p, thenable: resolution, then });
    }

    /// CreateResolvingFunctions (§27.2.1.3).
    pub(crate) fn resolving_functions(&mut self, p: ObjId) -> (Value, Value) {
        let flag = self.alloc(Object::new(None, Kind::Boolean(false)));
        let res = self.new_native_with("", 1, resolve_fn, vec![Value::Object(p), Value::Object(flag)]);
        let rej = self.new_native_with("", 1, reject_fn, vec![Value::Object(p), Value::Object(flag)]);
        (Value::Object(res), Value::Object(rej))
    }

    /// NewPromiseCapability (§27.2.1.5).
    pub(crate) fn new_promise_capability(&mut self, c: &Value) -> Result<Capability, Value> {
        if matches!(c, Value::Object(o) if *o == self.intr.promise_ctor) {
            let p = self.new_promise();
            let (resolve, reject) = self.resolving_functions(p);
            return Ok(Capability { promise: Value::Object(p), resolve, reject });
        }
        if !self.is_constructor(c) {
            return Err(self.type_error("Promise capability constructor is not a constructor"));
        }
        let holder = self.new_array_from(vec![Value::Undefined, Value::Undefined]);
        let exec = self.new_native_with("", 2, capability_executor, vec![Value::Object(holder)]);
        let promise = self.construct_value(c, &[Value::Object(exec)], None)?;
        let resolve = self.get_o(holder, PropKey::Index(0))?;
        let reject = self.get_o(holder, PropKey::Index(1))?;
        if !self.is_callable(&resolve) || !self.is_callable(&reject) {
            return Err(self.type_error("Promise resolve or reject function is not callable"));
        }
        Ok(Capability { promise, resolve, reject })
    }

    fn cap_settle(&mut self, cap: &Capability, r: Result<Value, Value>) -> Result<(), Value> {
        if cap.resolve.is_undefined() {
            if let Value::Object(p) = &cap.promise {
                match r {
                    Ok(v) => self.resolve_promise(*p, v),
                    Err(e) => self.reject_promise(*p, e),
                }
            }
            return Ok(());
        }
        match r {
            Ok(v) => self.call_value(&cap.resolve, &Value::Undefined, &[v])?,
            Err(e) => self.call_value(&cap.reject, &Value::Undefined, &[e])?,
        };
        Ok(())
    }

    /// PerformPromiseThen (§27.2.5.4.1).
    pub(crate) fn perform_then(&mut self, p: ObjId, on_fulfilled: Handler, on_rejected: Handler, cap: Option<Capability>) {
        let f = Reaction { handler: on_fulfilled, cap: cap.clone(), is_reject: false };
        let r = Reaction { handler: on_rejected, cap, is_reject: true };
        let (state, value, was_handled) = match &mut self.heap.get_mut(p).kind {
            Kind::Promise(d) => {
                let wh = d.handled;
                d.handled = true;
                if d.state == PromiseState::Pending {
                    d.reactions.push(f);
                    d.reactions.push(r);
                    return;
                }
                (d.state, d.value.clone(), wh)
            }
            _ => return,
        };
        if state == PromiseState::Fulfilled {
            self.jobs.push_back(Job::Reaction { reaction: f, arg: value });
        } else {
            if !was_handled {
                self.unhandled.retain(|x| *x != p);
            }
            self.jobs.push_back(Job::Reaction { reaction: r, arg: value });
        }
    }

    pub(crate) fn is_promise(&self, v: &Value) -> Option<ObjId> {
        match v {
            Value::Object(o) if matches!(self.heap.get(*o).kind, Kind::Promise(_)) => Some(*o),
            _ => None,
        }
    }

    /// PromiseResolve(%Promise%, v) (§27.2.4.7.1).
    pub(crate) fn promise_resolve_intrinsic(&mut self, v: &Value) -> Result<ObjId, Value> {
        if let Some(p) = self.is_promise(v) {
            let c = self.get_o(p, PropKey::Atom(atoms::CONSTRUCTOR))?;
            if matches!(c, Value::Object(c) if c == self.intr.promise_ctor) {
                return Ok(p);
            }
        }
        let p = self.new_promise();
        self.resolve_promise(p, v.clone());
        Ok(p)
    }

    fn promise_resolve(&mut self, c: &Value, v: &Value) -> Result<Value, Value> {
        if let Some(p) = self.is_promise(v) {
            let pc = self.get_o(p, PropKey::Atom(atoms::CONSTRUCTOR))?;
            if Runtime::same_value(&pc, c) {
                return Ok(v.clone());
            }
        }
        let cap = self.new_promise_capability(c)?;
        self.call_value(&cap.resolve, &Value::Undefined, std::slice::from_ref(v))?;
        Ok(cap.promise)
    }

    /// Suspends async function / generator `g` on `v`.
    pub(crate) fn await_setup(&mut self, g: ObjId, v: &Value) -> Result<(), Value> {
        let p = self.promise_resolve_intrinsic(v)?;
        self.perform_then(p, Handler::Resume(g), Handler::Resume(g), None);
        Ok(())
    }

    /// Runs one job; false if the queue was empty.
    pub(crate) fn run_one_job(&mut self) -> bool {
        let job = match self.jobs.pop_front() {
            Some(j) => j,
            None => return false,
        };
        let tbase = self.temp_roots.len();
        match job {
            Job::Reaction { reaction, arg } => {
                self.keep(&arg);
                // The job is off the queue now: root everything it references.
                if let Some(cap) = &reaction.cap {
                    self.keep(&cap.promise);
                    self.keep(&cap.resolve);
                    self.keep(&cap.reject);
                }
                let r: Option<Result<Value, Value>> = match &reaction.handler {
                    Handler::Js(h) => {
                        self.keep(h);
                        if h.is_undefined() {
                            Some(if reaction.is_reject { Err(arg) } else { Ok(arg) })
                        } else {
                            Some(self.call_value(h, &Value::Undefined, &[arg]))
                        }
                    }
                    Handler::Resume(g) => {
                        let mode = if reaction.is_reject { ResumeMode::Throw } else { ResumeMode::Next };
                        self.temp_roots.push(*g);
                        self.async_resume(*g, mode, arg);
                        None
                    }
                    Handler::Native(f, captured) => {
                        self.keep(captured);
                        Some(f(self, captured, &[arg]))
                    }
                };
                if let (Some(r), Some(cap)) = (r, &reaction.cap) {
                    if !self.terminated {
                        let _ = self.cap_settle(cap, r);
                    }
                }
            }
            Job::Thenable { promise, thenable, then } => {
                self.temp_roots.push(promise);
                self.keep(&thenable);
                self.keep(&then);
                let (res, rej) = self.resolving_functions(promise);
                if let Err(e) = self.call_value(&then, &thenable, &[res, rej.clone()]) {
                    if !self.terminated {
                        let _ = self.call_value(&rej, &Value::Undefined, &[e]);
                    }
                }
            }
        }
        self.temp_roots.truncate(tbase);
        true
    }
}

fn already(rt: &mut Runtime) -> bool {
    if let Value::Object(flag) = rt.native_slot(1) {
        if let Kind::Boolean(b) = &mut rt.heap.get_mut(flag).kind {
            let was = *b;
            *b = true;
            return was;
        }
    }
    true
}

fn resolve_fn(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    if already(rt) {
        return Ok(Value::Undefined);
    }
    if let Value::Object(p) = rt.native_slot(0) {
        rt.resolve_promise(p, arg(args, 0));
    }
    Ok(Value::Undefined)
}

fn reject_fn(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    if already(rt) {
        return Ok(Value::Undefined);
    }
    if let Value::Object(p) = rt.native_slot(0) {
        rt.reject_promise(p, arg(args, 0));
    }
    Ok(Value::Undefined)
}

fn capability_executor(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    if let Value::Object(h) = rt.native_slot(0) {
        let r0 = rt.get_o(h, PropKey::Index(0))?;
        let r1 = rt.get_o(h, PropKey::Index(1))?;
        if !r0.is_undefined() || !r1.is_undefined() {
            return Err(rt.type_error("Promise executor has already been invoked with non-undefined arguments"));
        }
        rt.set_o(h, PropKey::Index(0), arg(args, 0))?;
        rt.set_o(h, PropKey::Index(1), arg(args, 1))?;
    }
    Ok(Value::Undefined)
}

fn promise_ctor(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    if rt.new_target.is_undefined() {
        return Err(rt.type_error("Promise constructor cannot be invoked without 'new'"));
    }
    let exec = arg(args, 0);
    if !rt.is_callable(&exec) {
        let d = rt.describe(&exec);
        return Err(rt.type_error(&format!("Promise resolver {} is not a function", d)));
    }
    let proto = rt.proto_for_new(rt.intr.promise_proto)?;
    let p = rt.new_promise();
    rt.heap.set_proto(p, Some(proto));
    let (res, rej) = rt.resolving_functions(p);
    if let Err(e) = rt.call_value(&exec, &Value::Undefined, &[res, rej.clone()]) {
        if rt.terminated {
            return Err(e);
        }
        rt.call_value(&rej, &Value::Undefined, &[e])?;
    }
    Ok(Value::Object(p))
}

fn then(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let p = match rt.is_promise(this) {
        Some(p) => p,
        None => return Err(rt.type_error("Promise.prototype.then called on incompatible receiver")),
    };
    let c = rt.species_constructor(p, rt.intr.promise_ctor)?;
    let cap = rt.new_promise_capability(&c)?;
    let f = arg(args, 0);
    let r = arg(args, 1);
    let f = if rt.is_callable(&f) { f } else { Value::Undefined };
    let r = if rt.is_callable(&r) { r } else { Value::Undefined };
    let out = cap.promise.clone();
    rt.perform_then(p, Handler::Js(f), Handler::Js(r), Some(cap));
    Ok(out)
}

fn invoke_then(rt: &mut Runtime, p: &Value, a: Value, b: Value) -> R {
    let t = rt.get_v(p, PropKey::Atom(atoms::THEN))?;
    rt.call_value(&t, p, &[a, b])
}

fn catch(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    invoke_then(rt, this, Value::Undefined, arg(args, 0))
}

fn value_thunk(rt: &mut Runtime, _this: &Value, _args: &[Value]) -> R {
    Ok(rt.native_slot(0))
}
fn thrower(rt: &mut Runtime, _this: &Value, _args: &[Value]) -> R {
    Err(rt.native_slot(0))
}

fn then_finally(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let c = rt.native_slot(0);
    let on_finally = rt.native_slot(1);
    let r = rt.call_value(&on_finally, &Value::Undefined, &[])?;
    let p = rt.promise_resolve(&c, &r)?;
    let thunk = rt.new_native_with("", 0, value_thunk, vec![arg(args, 0)]);
    let t = rt.get_v(&p, PropKey::Atom(atoms::THEN))?;
    rt.call_value(&t, &p, &[Value::Object(thunk)])
}

fn catch_finally(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let c = rt.native_slot(0);
    let on_finally = rt.native_slot(1);
    let r = rt.call_value(&on_finally, &Value::Undefined, &[])?;
    let p = rt.promise_resolve(&c, &r)?;
    let th = rt.new_native_with("", 0, thrower, vec![arg(args, 0)]);
    let t = rt.get_v(&p, PropKey::Atom(atoms::THEN))?;
    rt.call_value(&t, &p, &[Value::Object(th)])
}

fn finally(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let o = match this {
        Value::Object(o) => *o,
        _ => return Err(rt.type_error("Promise.prototype.finally called on a non-object")),
    };
    let c = rt.species_constructor(o, rt.intr.promise_ctor)?;
    let f = arg(args, 0);
    if !rt.is_callable(&f) {
        return invoke_then(rt, this, f.clone(), f);
    }
    let tf = rt.new_native_with("", 1, then_finally, vec![c.clone(), f.clone()]);
    let cf = rt.new_native_with("", 1, catch_finally, vec![c, f]);
    invoke_then(rt, this, Value::Object(tf), Value::Object(cf))
}

fn resolve(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    if !this.is_object() {
        return Err(rt.type_error("PromiseResolve called on non-object"));
    }
    rt.promise_resolve(this, &arg(args, 0))
}

fn reject(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let cap = rt.new_promise_capability(this)?;
    rt.call_value(&cap.reject, &Value::Undefined, &[arg(args, 0)])?;
    Ok(cap.promise)
}

/// Promise.try (ES2025/ES2026 §27.2.4.8).
fn promise_try(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    if !this.is_object() {
        return Err(rt.type_error("Promise.try called on a non-object"));
    }
    if !rt.is_constructor(this) {
        return Err(rt.type_error("Promise.try called on a non-constructor"));
    }
    let f = arg(args, 0);
    let rest = if args.len() > 1 { &args[1..] } else { &[] };
    match rt.call_value(&f, &Value::Undefined, rest) {
        Ok(v) => rt.promise_resolve(this, &v),
        Err(e) => {
            if rt.terminated {
                return Err(e);
            }
            let cap = rt.new_promise_capability(this)?;
            rt.call_value(&cap.reject, &Value::Undefined, &[e])?;
            Ok(cap.promise)
        }
    }
}

fn with_resolvers(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let cap = rt.new_promise_capability(this)?;
    let o = rt.new_plain_object();
    rt.def_val(o, "promise", cap.promise, WEC);
    rt.def_val(o, "resolve", cap.resolve, WEC);
    rt.def_val(o, "reject", cap.reject, WEC);
    Ok(Value::Object(o))
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum Comb {
    All,
    AllSettled,
    Race,
    Any,
}

// Element function slots: [called flag, index, values array, capability fn, remaining counter].
fn element_common(rt: &mut Runtime) -> Option<(u32, ObjId, Value, ObjId)> {
    if let Value::Object(flag) = rt.native_slot(0) {
        if let Kind::Boolean(b) = &mut rt.heap.get_mut(flag).kind {
            if *b {
                return None;
            }
            *b = true;
        }
    }
    let idx = rt.native_slot(1).as_number().unwrap_or(0.0) as u32;
    let values = rt.native_slot(2).as_object()?;
    let capf = rt.native_slot(3);
    let remaining = rt.native_slot(4).as_object()?;
    Some((idx, values, capf, remaining))
}

fn dec_remaining(rt: &mut Runtime, remaining: ObjId) -> bool {
    if let Kind::Number(n) = &mut rt.heap.get_mut(remaining).kind {
        *n -= 1.0;
        return *n == 0.0;
    }
    false
}

fn element_store(rt: &mut Runtime, v: Value, as_error_list: bool) -> R {
    if let Some((idx, values, capf, remaining)) = element_common(rt) {
        rt.create_data_property(values, PropKey::Index(idx), v)?;
        if dec_remaining(rt, remaining) {
            if as_error_list {
                let e = rt.make_error(ErrKind::Aggregate, "All promises were rejected");
                if let Value::Object(eo) = &e {
                    rt.raw_set(*eo, PropKey::Atom(atoms::ERRORS), Value::Object(values), WC);
                }
                rt.call_value(&capf, &Value::Undefined, &[e])?;
            } else {
                rt.call_value(&capf, &Value::Undefined, &[Value::Object(values)])?;
            }
        }
    }
    Ok(Value::Undefined)
}

fn all_resolve_element(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    element_store(rt, arg(args, 0), false)
}

fn settled_entry(rt: &mut Runtime, fulfilled: bool, v: Value) -> Value {
    let o = rt.new_plain_object();
    rt.raw_set(o, PropKey::Atom(atoms::STATUS), Value::str(if fulfilled { "fulfilled" } else { "rejected" }), WEC);
    rt.raw_set(o, PropKey::Atom(if fulfilled { atoms::VALUE } else { atoms::REASON }), v, WEC);
    Value::Object(o)
}

fn settled_fulfill_element(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let e = settled_entry(rt, true, arg(args, 0));
    element_store(rt, e, false)
}
fn settled_reject_element(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let e = settled_entry(rt, false, arg(args, 0));
    element_store(rt, e, false)
}
fn any_reject_element(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    element_store(rt, arg(args, 0), true)
}

fn combinator(rt: &mut Runtime, this: &Value, args: &[Value], kind: Comb) -> R {
    let cap = rt.new_promise_capability(this)?;
    let r = (|| -> Result<Value, Value> {
        let co = match this {
            Value::Object(o) => *o,
            _ => return Err(rt.type_error("Promise combinator called on non-object")),
        };
        let resolve_fn = rt.get_o(co, PropKey::Atom(atoms::RESOLVE))?;
        if !rt.is_callable(&resolve_fn) {
            return Err(rt.type_error("Promise resolve or reject function is not callable"));
        }
        let rec = rt.get_iterator(&arg(args, 0))?;
        let values = rt.new_array_from(Vec::new());
        let remaining = rt.alloc(Object::new(None, Kind::Number(1.0)));
        let mut index = 0u32;
        loop {
            let next = match rt.iter_step(rec)? {
                Some(v) => v,
                None => break,
            };
            let step = (|| -> Result<(), Value> {
                if kind != Comb::Race {
                    rt.create_data_property(values, PropKey::Index(index), Value::Undefined)?;
                }
                let next_promise = rt.call_value(&resolve_fn, this, &[next])?;
                let (on_f, on_r) = match kind {
                    Comb::Race => (cap.resolve.clone(), cap.reject.clone()),
                    _ => {
                        if let Kind::Number(n) = &mut rt.heap.get_mut(remaining).kind {
                            *n += 1.0;
                        }
                        let mk = |rt: &mut Runtime, f: NativeFnPtr, capf: &Value, shared_flag: Option<ObjId>| -> (Value, ObjId) {
                            let flag = match shared_flag {
                                Some(f) => f,
                                None => rt.alloc(Object::new(None, Kind::Boolean(false))),
                            };
                            let o = rt.new_native_with("", 1, f, vec![Value::Object(flag), Value::Number(index as f64), Value::Object(values), capf.clone(), Value::Object(remaining)]);
                            (Value::Object(o), flag)
                        };
                        match kind {
                            Comb::All => (mk(rt, all_resolve_element, &cap.resolve, None).0, cap.reject.clone()),
                            Comb::AllSettled => {
                                let (f, flag) = mk(rt, settled_fulfill_element, &cap.resolve, None);
                                let (r, _) = mk(rt, settled_reject_element, &cap.resolve, Some(flag));
                                (f, r)
                            }
                            _ => (cap.resolve.clone(), mk(rt, any_reject_element, &cap.reject, None).0),
                        }
                    }
                };
                invoke_then(rt, &next_promise, on_f, on_r)?;
                Ok(())
            })();
            if let Err(e) = step {
                let _ = rt.iter_close(rec);
                return Err(e);
            }
            index += 1;
        }
        if kind != Comb::Race && dec_remaining(rt, remaining) {
            if kind == Comb::Any {
                let e = rt.make_error(ErrKind::Aggregate, "All promises were rejected");
                if let Value::Object(eo) = &e {
                    rt.raw_set(*eo, PropKey::Atom(atoms::ERRORS), Value::Object(values), WC);
                }
                return Err(e);
            }
            rt.call_value(&cap.resolve, &Value::Undefined, &[Value::Object(values)])?;
        }
        Ok(cap.promise.clone())
    })();
    match r {
        Ok(v) => Ok(v),
        Err(e) => {
            if rt.terminated {
                return Err(e);
            }
            rt.call_value(&cap.reject, &Value::Undefined, &[e])?;
            Ok(cap.promise)
        }
    }
}

fn all(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    combinator(rt, this, args, Comb::All)
}
fn all_settled(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    combinator(rt, this, args, Comb::AllSettled)
}
fn race(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    combinator(rt, this, args, Comb::Race)
}
fn any(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    combinator(rt, this, args, Comb::Any)
}
