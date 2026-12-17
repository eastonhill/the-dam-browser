//! The host-facing API: native functions, host objects, hooks, rooting, jobs.

mod common;

use slop_js::{ConsoleLevel, HostHooks, PropertyKey, Runtime, Value};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

fn s(rt: &mut Runtime, src: &str) -> String {
    match rt.eval(src, "t.js") {
        Ok(v) => common::render(rt, &v),
        Err(e) => format!("{}: {}", e.name, e.message),
    }
}

#[test]
fn values_round_trip() {
    let mut rt = Runtime::new();
    let g = rt.global();
    let o = rt.new_object();
    rt.set(&o, "n", Value::Number(1.5)).unwrap();
    rt.set(&o, "s", rt_str("héllo")).unwrap();
    rt.set(&o, "b", Value::Bool(true)).unwrap();
    rt.set(&o, "nul", Value::Null).unwrap();
    let arr = rt.new_array(vec![Value::Number(1.0), Value::from("two"), Value::Undefined]);
    rt.set(&o, "arr", arr.clone()).unwrap();
    rt.set(&g, "host", o.clone()).unwrap();
    assert_eq!(s(&mut rt, "JSON.stringify(host)"), r#"{"n":1.5,"s":"héllo","b":true,"nul":null,"arr":[1,"two",null]}"#);
    assert_eq!(s(&mut rt, "host.arr.length + typeof host.arr[2] + Array.isArray(host.arr)"), "3undefinedtrue");

    rt.eval("host.fromJs = {x: [10, 20, 30], f(a, b) { return this.x[0] + a + b }}; host.arr.push('pushed')", "t.js").unwrap();
    let from_js = rt.get(&o, "fromJs").unwrap();
    let x = rt.get(&from_js, "x").unwrap();
    assert!(rt.is_array_value(&x));
    assert_eq!(rt.array_length(&x), 3);
    assert_eq!(rt.get_index(&x, 1).unwrap().as_number(), Some(20.0));
    let items = rt.array_to_vec(&x).unwrap();
    assert_eq!(items.iter().filter_map(|v| v.as_number()).sum::<f64>(), 60.0);
    rt.set_index(&x, 0, Value::Number(1.0)).unwrap();
    rt.array_push(&x, Value::Number(40.0)).unwrap();
    let f = rt.get(&from_js, "f").unwrap();
    assert!(rt.is_function(&f) && rt.type_of(&f) == "function");
    let r = rt.call(&f, &from_js, &[Value::Number(2.0), Value::Number(3.0)]).unwrap();
    assert_eq!(r.as_number(), Some(6.0));
    assert_eq!(rt.array_length(&arr), 4);
    assert_eq!(rt.keys(&from_js), vec!["x", "f"]);
    assert!(rt.has(&from_js, "x") && !rt.has(&from_js, "nope"));
    assert!(rt.delete_property(&from_js, "x") && !rt.has(&from_js, "x"));

    // Conversions.
    assert_eq!(rt.to_string(&Value::Number(0.1 + 0.2)), "0.30000000000000004");
    assert_eq!(rt.to_string(&Value::Undefined), "undefined");
    assert_eq!(rt.to_string(&arr), "1,two,,pushed");
    assert_eq!(rt.to_number(&Value::from(" 42 ")), 42.0);
    assert!(rt.to_number(&o).is_nan());
    assert!(rt.to_bool(&o) && !rt.to_bool(&Value::from("")) && rt.to_bool(&Value::from("0")));
    assert_eq!(rt.type_of(&Value::Null), "object");
    assert_eq!(rt.type_of(&Value::from("x")), "string");
    let sym = rt.new_symbol_value("desc");
    assert_eq!(rt.type_of(&sym), "symbol");
    assert_eq!(rt.to_string(&sym), "Symbol(desc)");
    assert_eq!(rt.get(&Value::from("abc"), "length").unwrap().as_number(), Some(3.0));
    assert!(rt.get(&Value::Null, "x").is_err());
    let parsed = rt.json_parse(r#"{"k": [1, {"deep": true}]}"#).unwrap();
    assert_eq!(rt.json_stringify(&parsed).unwrap().unwrap(), r#"{"k":[1,{"deep":true}]}"#);
    assert_eq!(rt.json_stringify(&Value::Undefined).unwrap(), None);
    assert!(rt.json_parse("{bad").is_err());
    let set = rt.eval("new Set(['a', 'b'])", "t.js").unwrap();
    let got: Vec<String> = rt.iterate(&set).unwrap().iter().map(|v| v.as_string().unwrap()).collect();
    assert_eq!(got, vec!["a", "b"]);
    let date_ctor = rt.get(&g, "Date").unwrap();
    let d = rt.construct(&date_ctor, &[Value::Number(0.0)]).unwrap();
    let iso = rt_call_method(&mut rt, &d, "toISOString");
    assert_eq!(rt.to_string(&iso), "1970-01-01T00:00:00.000Z");
    assert!(rt.is_instance_of(&d, &date_ctor));
}

fn rt_str(s: &str) -> Value {
    Value::from(s)
}

fn rt_call_method(rt: &mut Runtime, obj: &Value, name: &str) -> Value {
    let f = rt.get(obj, name).unwrap();
    rt.call(&f, obj, &[]).unwrap()
}

#[test]
fn native_functions() {
    let mut rt = Runtime::new();
    let g = rt.global();
    let calls = Rc::new(Cell::new(0));
    let c2 = calls.clone();
    let add = rt.new_function("add", 2, move |rt, _this, args| {
        c2.set(c2.get() + 1);
        let mut sum = 0.0;
        for a in args {
            sum += rt.to_num(a)?;
        }
        Ok(Value::Number(sum))
    });
    rt.set(&g, "add", add).unwrap();
    assert_eq!(s(&mut rt, "add(1, 2, '3') + ':' + add.name + ':' + add.length + ':' + typeof add + ':' + add()"), "6:add:2:function:0");
    assert_eq!(calls.get(), 2);
    assert_eq!(s(&mut rt, "String(add).includes('[native code]') && add.call(null, 1) === 1 && [1, 2].map(add).length === 2 && add.bind(null, 5)(5)"), "10");
    // Conversion errors inside a native propagate as JS exceptions.
    assert_eq!(s(&mut rt, "try { add(Symbol()) } catch (e) { e.name }"), "TypeError");
    assert_eq!(s(&mut rt, "new add()"), "TypeError: add is not a constructor");

    // `this`, throwing, and calling back into script.
    let method = rt.new_function("m", 0, |rt, this, args| {
        if args.is_empty() {
            return Err(rt.throw_type_error("need a callback"));
        }
        let v = rt.get(&this, "v")?;
        // `?` works on host-level results too (JsError converts to the thrown value).
        let r = rt.call(&args[0], &this, &[v])?;
        Ok(r)
    });
    rt.set(&g, "m", method).unwrap();
    assert_eq!(s(&mut rt, "var o = {v: 20, m}; o.m(function(x) { return x + this.v + 2 })"), "42");
    assert_eq!(s(&mut rt, "try { m() } catch (e) { e instanceof TypeError && e.message }"), "need a callback");
    assert_eq!(s(&mut rt, "try { ({m, v: 1}).m(() => { throw new RangeError('from js') }) } catch (e) { e.name + ':' + e.message }"), "RangeError:from js");
    assert_eq!(s(&mut rt, "m.call(undefined, x => x)"), "TypeError: Cannot read properties of undefined (reading 'v')");
    let thrower = rt.new_function("thrower", 0, |_rt, _this, _args| Err(Value::from("plain string")));
    rt.set(&g, "thrower", thrower).unwrap();
    assert_eq!(s(&mut rt, "try { thrower() } catch (e) { typeof e + e }"), "stringplain string");
    let err = rt.eval("thrower()", "x.js").unwrap_err();
    assert_eq!((err.name.as_str(), err.message.as_str()), ("Error", "plain string"));
    assert_eq!(err.value.as_string().unwrap(), "plain string");
    let named = rt.new_function("named", 0, |rt, _this, _args| Err(rt.throw_named_error("RangeError", "custom range")));
    rt.set(&g, "named", named).unwrap();
    assert_eq!(s(&mut rt, "try { named() } catch (e) { (e instanceof RangeError) + e.message }"), "truecustom range");

    // define_method: non-enumerable like built-ins.
    let obj = rt.new_object();
    rt.define_method(&obj, "hidden", 1, |_, _, args| Ok(args.first().cloned().unwrap_or(Value::Undefined)));
    rt.define_property(&obj, "konst", Value::Number(7.0), false, true, false);
    rt.set(&g, "obj", obj).unwrap();
    assert_eq!(s(&mut rt, "obj.konst = 8; delete obj.konst; Object.keys(obj).join() + obj.hidden('x') + obj.konst"), "konstx7");
}

#[test]
fn native_constructors_and_subclassing() {
    let mut rt = Runtime::new();
    let g = rt.global();
    let made = Rc::new(Cell::new(0));
    let m2 = made.clone();
    let point = rt.new_constructor("Point", 2, move |rt, this, args| {
        if !rt.is_constructing() {
            return Err(rt.throw_type_error("Point requires new"));
        }
        m2.set(m2.get() + 1);
        rt.set(&this, "x", args.first().cloned().unwrap_or(Value::Number(0.0)))?;
        rt.set(&this, "y", args.get(1).cloned().unwrap_or(Value::Number(0.0)))?;
        Ok(Value::Undefined)
    });
    let proto = rt.get(&point, "prototype").unwrap();
    rt.define_method(&proto, "norm", 0, |rt, this, _| {
        let x = rt.get(&this, "x")?;
        let y = rt.get(&this, "y")?;
        let (x, y) = (rt.to_number(&x), rt.to_number(&y));
        Ok(Value::Number((x * x + y * y).sqrt()))
    });
    rt.set(&g, "Point", point.clone()).unwrap();
    assert_eq!(s(&mut rt, "var p = new Point(3, 4); [p.norm(), p instanceof Point, p.constructor === Point, Object.keys(p).join('')].join()"), "5,true,true,xy");
    assert_eq!(s(&mut rt, "Point(1, 2)"), "TypeError: Point requires new");
    assert_eq!(s(&mut rt, "class P3 extends Point { constructor(x, y, z) { super(x, y); this.z = z } norm() { return super.norm() + this.z } } var q = new P3(3, 4, 1); [q.norm(), q instanceof Point, q instanceof P3, q.x].join()"), "6,true,true,3");
    assert_eq!(made.get(), 2);
    let inst = rt.construct(&point, &[Value::Number(6.0), Value::Number(8.0)]).unwrap();
    let norm = rt.get(&inst, "norm").unwrap();
    assert_eq!(rt.call(&norm, &inst, &[]).unwrap().as_number(), Some(10.0));
    // A constructor may return a different object.
    let singleton = rt.new_object();
    let root = rt.root(singleton.clone());
    let single = rt.new_constructor("Single", 0, move |rt, _this, _| Ok(rt.rooted(root)));
    rt.set(&g, "Single", single).unwrap();
    assert_eq!(s(&mut rt, "new Single() === new Single()"), "true");
}

struct Node {
    tag: String,
    attrs: RefCell<BTreeMap<String, String>>,
}

#[test]
fn host_objects_and_accessors() {
    let mut rt = Runtime::new();
    let g = rt.global();
    // A prototype with accessors backed by the Rust payload, shared by all wrappers.
    let proto = rt.new_object();
    let tag_get = rt.new_function("tagName", 0, |rt, this, _| match rt.host_data::<Node>(&this) {
        Some(n) => Ok(Value::from(n.tag.to_uppercase())),
        None => Err(rt.throw_type_error("Illegal invocation")),
    });
    rt.define_accessor(&proto, "tagName", tag_get, None);
    let id_get = rt.new_function("id", 0, |rt, this, _| {
        let n = rt.host_data::<Node>(&this).ok_or_else(|| rt.throw_type_error("Illegal invocation"))?;
        let v = n.attrs.borrow().get("id").cloned().unwrap_or_default();
        Ok(Value::from(v))
    });
    let id_set = rt.new_function("id", 1, |rt, this, args| {
        let n = rt.host_data::<Node>(&this).ok_or_else(|| rt.throw_type_error("Illegal invocation"))?;
        let v = rt.to_string(&args.first().cloned().unwrap_or(Value::Undefined));
        n.attrs.borrow_mut().insert("id".into(), v);
        Ok(Value::Undefined)
    });
    rt.define_accessor(&proto, "id", id_get, Some(id_set));
    rt.define_method(&proto, "getAttribute", 1, |rt, this, args| {
        let n = rt.host_data::<Node>(&this).ok_or_else(|| rt.throw_type_error("Illegal invocation"))?;
        let k = rt.to_string(&args.first().cloned().unwrap_or(Value::Undefined));
        let v = n.attrs.borrow().get(&k).cloned();
        Ok(v.map(Value::from).unwrap_or(Value::Null))
    });

    let node = Rc::new(Node { tag: "div".into(), attrs: RefCell::new(BTreeMap::new()) });
    let wrapper = rt.new_host_object(&proto, node.clone());
    rt.set(&g, "el", wrapper.clone()).unwrap();
    assert_eq!(s(&mut rt, "el.id = 'main'; el.expando = 1; [el.tagName, el.id, el.getAttribute('id'), el.getAttribute('x'), el.expando, Object.keys(el).join()].join()"), "DIV,main,main,,1,expando");
    assert_eq!(node.attrs.borrow().get("id").map(String::as_str), Some("main"));
    assert_eq!(s(&mut rt, "'use strict'; try { el.tagName = 'x' } catch (e) { e.name }"), "TypeError");
    assert_eq!(s(&mut rt, "var d = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(el), 'id'); typeof d.get + typeof d.set + d.enumerable"), "functionfunctiontrue");
    assert_eq!(s(&mut rt, "try { Object.getPrototypeOf(el).tagName } catch (e) { e.message }"), "Illegal invocation");
    assert_eq!(s(&mut rt, "var fake = Object.create(Object.getPrototypeOf(el)); try { fake.id } catch (e) { e.message }"), "Illegal invocation");
    // Payload access from Rust, with type checking.
    assert!(rt.host_data::<Node>(&wrapper).is_some());
    assert!(rt.host_data::<String>(&wrapper).is_none());
    assert!(rt.host_data::<Node>(&proto).is_none());
    assert!(rt.host_data::<Node>(&Value::Number(1.0)).is_none());
    assert!(Rc::ptr_eq(&rt.host_data::<Node>(&wrapper).unwrap(), &node));
    // Payloads can be attached to any object, functions included.
    let f = rt.new_function("tagged", 0, |_, _, _| Ok(Value::Undefined));
    rt.set_host_data(&f, Rc::new(41u32));
    assert_eq!(*rt.host_data::<u32>(&f).unwrap(), 41);
    // The payload is dropped when the wrapper is collected.
    let weak = Rc::downgrade(&node);
    drop(node);
    rt.eval("el = null", "t.js").unwrap();
    rt.run_jobs();
    rt.gc();
    assert!(weak.upgrade().is_none(), "host payload leaked");
}

/// `dataset`/`localStorage`-like object: every string key lives in a Rust map.
struct Store {
    map: RefCell<BTreeMap<String, String>>,
    log: RefCell<Vec<String>>,
}

impl HostHooks for Store {
    fn get(&self, _rt: &mut Runtime, _this: &Value, key: &PropertyKey) -> Result<Option<Value>, Value> {
        let k = key.as_string().unwrap_or_default();
        if k == "length" {
            return Ok(Some(Value::Number(self.map.borrow().len() as f64)));
        }
        Ok(self.map.borrow().get(&k).map(|v| Value::from(v.as_str())))
    }
    fn set(&self, rt: &mut Runtime, _this: &Value, key: &PropertyKey, value: &Value) -> Result<bool, Value> {
        let k = key.as_string().unwrap_or_default();
        if k == "forbidden" {
            return Err(rt.throw_type_error("forbidden key"));
        }
        if k.starts_with('_') {
            return Ok(false); // falls through to an ordinary property
        }
        let v = rt.to_string(value);
        self.log.borrow_mut().push(format!("set {k}={v}"));
        self.map.borrow_mut().insert(k, v);
        Ok(true)
    }
    fn has(&self, _rt: &mut Runtime, _this: &Value, key: &PropertyKey) -> bool {
        self.map.borrow().contains_key(&key.as_string().unwrap_or_default())
    }
    fn delete(&self, _rt: &mut Runtime, _this: &Value, key: &PropertyKey) -> Option<bool> {
        self.map.borrow_mut().remove(&key.as_string().unwrap_or_default()).map(|_| true)
    }
    fn own_keys(&self, _rt: &mut Runtime, _this: &Value) -> Vec<PropertyKey> {
        self.map.borrow().keys().map(|k| PropertyKey::String(k.as_str().into())).collect()
    }
}

/// NodeList-like indexed collection.
struct List(Vec<&'static str>);

impl HostHooks for List {
    fn get(&self, _rt: &mut Runtime, _this: &Value, key: &PropertyKey) -> Result<Option<Value>, Value> {
        Ok(match key {
            PropertyKey::Index(i) => self.0.get(*i as usize).map(|s| Value::from(*s)),
            PropertyKey::String(s) if s.eq_str("length") => Some(Value::Number(self.0.len() as f64)),
            _ => None,
        })
    }
    fn has(&self, _rt: &mut Runtime, _this: &Value, key: &PropertyKey) -> bool {
        matches!(key, PropertyKey::Index(i) if (*i as usize) < self.0.len())
    }
    fn own_keys(&self, _rt: &mut Runtime, _this: &Value) -> Vec<PropertyKey> {
        (0..self.0.len() as u32).map(PropertyKey::Index).collect()
    }
}

#[test]
fn host_hooks() {
    let mut rt = Runtime::new();
    let g = rt.global();
    let store = Rc::new(Store { map: RefCell::default(), log: RefCell::default() });
    let proto = rt.new_object();
    rt.define_method(&proto, "describe", 0, |rt, this, _| {
        let n = rt.get(&this, "length")?;
        Ok(Value::from(format!("store of {}", rt.to_string(&n))))
    });
    let obj = rt.new_object_with_prototype(&proto);
    rt.set_host_hooks(&obj, store.clone());
    rt.set(&g, "store", obj.clone()).unwrap();
    assert_eq!(s(&mut rt, "store.b = 2; store['a'] = 'one'; store._private = 'ordinary'; [store.a, store.b, typeof store.b, store.missing, store._private, store.length, store.describe()].join()"), "one,2,string,,ordinary,2,store of 2");
    assert_eq!(*store.log.borrow(), vec!["set b=2", "set a=one"]);
    assert_eq!(s(&mut rt, "['a' in store, 'zz' in store, 'describe' in store, store.hasOwnProperty('a'), store.hasOwnProperty('describe'), Object.keys(store).join(), JSON.stringify(store)].join('|')"), "true|false|true|true|false|a,b,_private|{\"a\":\"one\",\"b\":\"2\",\"_private\":\"ordinary\"}");
    assert_eq!(s(&mut rt, "var ks = []; for (var k in store) ks.push(k); ks.join()"), "a,b,_private");
    assert_eq!(s(&mut rt, "[delete store.a, 'a' in store, store.a, delete store.nope, Object.keys(store).length].join()"), "true,false,,true,2");
    assert_eq!(s(&mut rt, "try { store.forbidden = 1 } catch (e) { e.message }"), "forbidden key");
    assert_eq!(s(&mut rt, "Object.assign(store, {c: 3}); var {b, c} = store; b + c + Object.entries(store).length"), "233");
    assert_eq!(s(&mut rt, "store[Symbol.iterator] === undefined && String(store) === '[object Object]'"), "true");
    assert_eq!(rt.get(&obj, "c").unwrap().as_string().unwrap(), "3");
    assert_eq!(rt.keys(&obj), vec!["b", "c", "_private"]);

    let list = rt.new_object();
    rt.set_host_hooks(&list, Rc::new(List(vec!["x", "y", "z"])));
    rt.set(&g, "list", list.clone()).unwrap();
    assert_eq!(s(&mut rt, "[list.length, list[0], list[2], list[3], 1 in list, 3 in list, Array.from(list).join(''), Array.prototype.map.call(list, v => v.toUpperCase()).join(''), Object.keys(list).join()].join('|')"), "3|x|z||true|false|xyz|XYZ|0,1,2");
    assert_eq!(s(&mut rt, "var out = ''; for (var i = 0; i < list.length; i++) out += list[i]; out"), "xyz");
    assert_eq!(rt.array_length(&list), 3);
    assert_eq!(rt.get_index(&list, 1).unwrap().as_string().unwrap(), "y");
}

#[test]
fn rooting_and_gc() {
    let mut rt = Runtime::new();
    let g = rt.global();
    // A listener registry held on the Rust side: callbacks must be rooted.
    let listeners: Rc<RefCell<Vec<slop_js::RootId>>> = Rc::default();
    let l2 = listeners.clone();
    let add = rt.new_function("addListener", 1, move |rt, _this, args| {
        let id = rt.root(args.first().cloned().unwrap_or(Value::Undefined));
        l2.borrow_mut().push(id);
        Ok(Value::Undefined)
    });
    rt.set(&g, "addListener", add).unwrap();
    rt.eval("var hits = []; (function() { var captured = {n: 0}; addListener(function(ev) { captured.n += ev.detail; hits.push(captured.n) }) })()", "t.js").unwrap();
    rt.run_jobs();
    // Churn the heap so that anything unrooted is certainly collected and its slot reused.
    rt.eval("for (var i = 0; i < 200000; i++) { var junk = {a: [i], f: function() {}} }", "t.js").unwrap();
    rt.run_jobs();
    rt.gc();
    for round in 1..=3 {
        let ids: Vec<_> = listeners.borrow().clone();
        for id in ids {
            let f = rt.rooted(id);
            let ev = rt.new_object();
            rt.set(&ev, "detail", Value::Number(round as f64)).unwrap();
            rt.call(&f, &Value::Undefined, &[ev]).unwrap();
        }
        rt.run_jobs();
        rt.gc();
    }
    assert_eq!(s(&mut rt, "hits.join()"), "1,3,6");
    // Unrooting releases the closure and everything only it kept alive.
    let before = rt.heap_size();
    let id = listeners.borrow_mut().pop().unwrap();
    let f = rt.unroot(id);
    assert!(rt.is_function(&f));
    assert!(rt.rooted(id).is_undefined());
    rt.run_jobs();
    rt.gc();
    assert!(rt.heap_size() < before);

    // Host-level temporaries survive until run_jobs, even across evals that allocate a lot.
    let temp = rt.new_object();
    rt.set(&temp, "mark", Value::from("still here")).unwrap();
    rt.eval("for (var i = 0; i < 100000; i++) { var junk = [i, {}] }", "t.js").unwrap();
    rt.eval("for (var i = 0; i < 100000; i++) { var junk = [i, {}] }", "t.js").unwrap();
    assert_eq!(rt.get(&temp, "mark").unwrap().as_string().unwrap(), "still here");
    // Values returned to a native function stay alive until it returns, under GC stress.
    rt.set_gc_stress(true);
    let build = rt.new_function("build", 1, |rt, _this, args| {
        let out = rt.new_array(Vec::new());
        for i in 0..50 {
            let item = rt.new_object();
            rt.set(&item, "i", Value::Number(i as f64))?;
            let mapped = rt.call(&args[0], &Value::Undefined, &[item])?;
            rt.array_push(&out, mapped)?;
        }
        Ok(out)
    });
    rt.set(&g, "build", build).unwrap();
    assert_eq!(s(&mut rt, "build(function(o) { var garbage = []; for (var k = 0; k < 20; k++) garbage.push({k}); return {v: o.i * 2} }).map(o => o.v).reduce((a, b) => a + b)"), "2450");
    rt.set_gc_stress(false);
    // with_scope releases what was obtained inside it.
    rt.run_jobs();
    rt.gc();
    let base = rt.heap_size();
    rt.with_scope(|rt| {
        for _ in 0..1000 {
            let _ = rt.new_object();
        }
    });
    rt.gc();
    assert!(rt.heap_size() <= base + 10, "{} vs {}", rt.heap_size(), base);
}

#[test]
fn jobs_console_and_errors() {
    let mut rt = Runtime::new();
    let out: Rc<RefCell<Vec<(ConsoleLevel, String)>>> = Rc::default();
    let o2 = out.clone();
    rt.set_console_sink(move |level, line| o2.borrow_mut().push((level, line.to_string())));
    rt.eval("console.log('a', 1, [1, 'x', {k: null}], undefined); console.warn('w'); console.error(new TypeError('bad')); console.info(-0, 1.5, true); console.debug({f() {}, s: Symbol('q')})", "c.js").unwrap();
    let lines = out.borrow().clone();
    assert_eq!(lines[0], (ConsoleLevel::Log, "a 1 [ 1, 'x', { k: null } ] undefined".to_string()));
    assert_eq!(lines[1], (ConsoleLevel::Warn, "w".to_string()));
    assert_eq!(lines[2].0, ConsoleLevel::Error);
    assert!(lines[2].1.starts_with("TypeError: bad"), "{}", lines[2].1);
    assert_eq!(lines[3], (ConsoleLevel::Info, "0 1.5 true".to_string()));
    assert_eq!(lines[4], (ConsoleLevel::Debug, "{ f: [Function: f], s: Symbol(q) }".to_string()));
    out.borrow_mut().clear();

    // Microtasks wait for the host.
    rt.eval("Promise.resolve('tick').then(v => { console.log(v); return Promise.resolve().then(() => console.log('nested')) }); console.log('sync')", "j.js").unwrap();
    assert_eq!(out.borrow().len(), 1);
    assert!(rt.has_pending_jobs());
    rt.run_jobs();
    assert!(!rt.has_pending_jobs());
    assert_eq!(out.borrow().iter().map(|l| l.1.as_str()).collect::<Vec<_>>(), vec!["sync", "tick", "nested"]);
    // A throwing job does not stop the queue; unhandled rejections are reported.
    out.borrow_mut().clear();
    rt.eval("Promise.resolve().then(() => { throw new Error('in job') }); Promise.resolve().then(() => console.log('second job')); Promise.reject(new RangeError('nobody listens')); var late = Promise.reject('handled later');", "j.js").unwrap();
    rt.run_jobs();
    assert_eq!(out.borrow()[0].1, "second job");
    let unhandled = rt.take_unhandled_rejections();
    let reasons: Vec<String> = unhandled.iter().map(|(_, r)| rt.to_string(r)).collect();
    assert_eq!(reasons, vec!["RangeError: nobody listens", "handled later", "Error: in job"]);
    assert!(rt.take_unhandled_rejections().is_empty());
    rt.eval("var p2 = Promise.reject('x'); p2.catch(() => {})", "j.js").unwrap();
    rt.run_jobs();
    assert!(rt.take_unhandled_rejections().is_empty());

    // Host-created promises, settled from Rust later (fetch/timers style).
    let (promise, resolve, _reject) = rt.new_promise_pair();
    let g = rt.global();
    rt.set(&g, "pending", promise).unwrap();
    let resolve_root = rt.root(resolve);
    rt.eval("pending.then(v => console.log('resolved with', v))", "j.js").unwrap();
    rt.run_jobs();
    out.borrow_mut().clear();
    let resolve = rt.unroot(resolve_root);
    rt.call(&resolve, &Value::Undefined, &[Value::from("data")]).unwrap();
    rt.run_jobs();
    assert_eq!(out.borrow()[0].1, "resolved with data");
    let ready = rt.resolved_promise(Value::Number(5.0));
    assert!(rt.is_promise_value(&ready));

    // JsError details.
    let e = rt.eval("function inner() { null.boom } function outer() { inner() }\nouter()", "err.js").unwrap_err();
    assert_eq!(e.name, "TypeError");
    assert!(e.message.contains("boom"));
    assert_eq!((e.file.as_str(), e.line), ("err.js", 1));
    assert!(e.stack.contains("at inner (err.js:1") && e.stack.contains("at outer (err.js:1") && e.stack.contains("err.js:2"), "{}", e.stack);
    assert!(!e.terminated);
    assert!(format!("{e}").starts_with("TypeError: "));
    assert!(rt.is_error(&e.value));
    let e = rt.eval("throw {code: 7}", "obj.js").unwrap_err();
    assert_eq!(rt.get(&e.value, "code").unwrap().as_number(), Some(7.0));
    assert_eq!(e.line, 1);
    let e = rt.eval("let x = 1;\nlet y = ;", "syn.js").unwrap_err();
    assert_eq!((e.name.as_str(), e.line, e.column), ("SyntaxError", 2, 9));
    let not_fn = rt.call(&Value::Number(1.0), &Value::Undefined, &[]).unwrap_err();
    assert_eq!(not_fn.name, "TypeError");
    // Interrupt flag.
    let flag = rt.interrupt_handle();
    flag.store(true, std::sync::atomic::Ordering::Relaxed);
    let e = rt.eval("for (;;) {}", "spin.js").unwrap_err();
    assert!(e.terminated);
    rt.clear_interrupt();
    assert_eq!(rt.eval("2 + 2", "ok.js").unwrap().as_number(), Some(4.0));
}

#[test]
fn separate_runtimes_are_isolated() {
    let mut a = Runtime::new();
    let mut b = Runtime::new();
    a.eval("var shared = 'a'; Array.prototype.extra = 1", "a.js").unwrap();
    assert_eq!(s(&mut b, "typeof shared + [].extra"), "undefinedundefined");
    assert_eq!(s(&mut a, "shared + [].extra"), "a1");
    // Scripts in one runtime share globals, including lexical ones.
    a.eval("let lexical = 1; const K = 2; class Cls {}", "one.js").unwrap();
    assert_eq!(s(&mut a, "lexical + K + typeof Cls"), "3function");
    assert_eq!(s(&mut a, "let lexical = 5"), "SyntaxError: Identifier 'lexical' has already been declared");
    assert_eq!(s(&mut a, "K = 3"), "TypeError: Assignment to constant variable.");
    // A failed script leaves the runtime usable.
    assert_eq!(s(&mut a, "var partial = 1; null.x; var never = 2"), "TypeError: Cannot read properties of null (reading 'x')");
    assert_eq!(s(&mut a, "partial + typeof never"), "1undefined");
}

#[test]
fn memory_limit() {
    let cases = [
        "var a = []; for (;;) a.push({x: a.length, s: 'item' + a.length})",
        "var a = []; for (;;) a.push(a.length)",
        "var s = 'x'; for (;;) s += s",
        "var s = ''; var keep = []; for (;;) { s += 'abcdefghij'; if (s.length % 1000 == 0) keep.push(s + '!') }",
        "var o = {}; for (var i = 0;; i++) o['key' + i] = i",
        "var m = new Map(); for (var i = 0;; i++) m.set(i, i)",
        "var a = new Array(1e9).fill(0)",
        "var a = Array.from({length: 1e9})",
        "var keep = []; for (;;) keep.push(new Uint8Array(1 << 20))",
        "var keep = []; for (;;) keep.push('y'.repeat(100000) + keep.length)",
        "function f(n) { var big = new Array(1000).fill(n); return f(n + 1) + big[0] } try { f(0) } catch (e) {} var keep = []; for (;;) keep.push([1, 2, 3])",
        "var keep = []; try { for (;;) keep.push({}) } catch (e) { for (;;) keep.push({}) } finally { for (;;) keep.push({}) }",
    ];
    for src in cases {
        let mut rt = Runtime::new();
        rt.set_memory_limit(Some(32 << 20));
        rt.set_time_limit(Some(std::time::Duration::from_secs(60)));
        let t0 = std::time::Instant::now();
        match rt.eval(src, "mem.js") {
            Err(e) => assert!(e.terminated || e.name == "RangeError", "{src}: {e}"),
            Ok(_) => panic!("{src}: finished"),
        }
        assert!(t0.elapsed().as_secs() < 30, "{src}: took {:?}", t0.elapsed());
        assert!(rt.memory_usage() < (96 << 20), "{src}: {} bytes live", rt.memory_usage());
        // Still usable once the garbage is dropped.
        rt.set_time_limit(None);
        rt.eval("a = keep = s = o = m = undefined", "reset.js").unwrap();
        assert_eq!(rt.eval("[1, 2, 3].map(x => x * 2).join()", "ok.js").unwrap().as_string().unwrap(), "2,4,6");
    }
    // Oversized single allocations are RangeErrors (catchable).
    let mut rt = Runtime::new();
    rt.set_memory_limit(Some(16 << 20));
    for src in ["'x'.repeat(1e9)", "new ArrayBuffer(1e9)", "new Uint32Array(1e8)", "'x'.padEnd(1e9)", "var s = 'x'.repeat(1 << 20); for (var i = 0; i < 20; i++) s += s", "new Array(1e8).join('ab')"] {
        let e = rt.eval(src, "big.js").unwrap_err();
        assert_eq!(e.name, "RangeError", "{src}: {e}");
    }
    assert_eq!(rt.eval("new Array(1e9).length", "len.js").unwrap().as_number(), Some(1e9));
    // Garbage does not count: a long-running, low-footprint script is fine.
    let mut rt = Runtime::new();
    rt.set_memory_limit(Some(16 << 20));
    let v = rt.eval("var n = 0; for (var i = 0; i < 300000; i++) { var t = {a: [i, i + 1], s: 'str' + i}; n += t.a.length + t.s.length } var s = ''; for (var i = 0; i < 200000; i++) s += 'ab'; n + s.length", "ok.js").unwrap();
    assert_eq!(v.as_number(), Some(3_588_890.0));
    assert!(rt.memory_usage() < (16 << 20));
}

#[test]
fn weak_collections_forget_dead_keys() {
    let mut rt = Runtime::new();
    // Job 1: the targets are only reachable weakly once it ends.
    let setup = "
        globalThis.wm = new WeakMap(); globalThis.ws = new WeakSet();
        globalThis.keep = {};
        (function () {
            const dead = {}, chain = {};
            wm.set(dead, 'gone'); ws.add(dead);
            wm.set(keep, chain); wm.set(chain, 'via chain');
            globalThis.ref = new WeakRef(dead);
            globalThis.liveRef = new WeakRef(keep);
        })();
        typeof ref.deref()";
    assert_eq!(s(&mut rt, setup), "object", "a WeakRef target lives during the job that made it");
    rt.run_jobs();
    rt.gc();
    // The dead key's entries and the WeakRef target are gone; an ephemeron
    // chain hanging off a live key stays.
    assert_eq!(s(&mut rt, "[ref.deref() === undefined, liveRef.deref() === keep, wm.get(wm.get(keep))].join()"), "true,true,via chain");
}

/// A WeakMap reachable only as another WeakMap's value (a cache of caches,
/// as klarna.com builds) keeps its own entries: its values were swept and
/// their slots reused, so the inner `Map` became some other object.
#[test]
fn weak_map_inside_weak_map_keeps_its_values() {
    let mut rt = Runtime::new();
    s(&mut rt, "globalThis.outer = new WeakMap(); globalThis.key = {};
        (function () { const inner = new WeakMap(); outer.set(key, inner); const m = new Map([['x', 1]]); inner.set(key, m); })();
        'ok'");
    rt.run_jobs();
    rt.gc();
    s(&mut rt, "for (var i = 0; i < 1000; i++) globalThis['junk' + (i % 10)] = { i }; 'ok'");
    rt.gc();
    assert_eq!(s(&mut rt, "const m = outer.get(key).get(key); [m instanceof Map, m.get('x')].join()"), "true,1");
}

/// An object the embedder gives the [[IsHTMLDDA]] slot passes for nothing.
#[test]
fn html_dda_object() {
    let mut rt = Runtime::new();
    let all = rt.eval("var all = { length: 3 }; all", "t.js").unwrap();
    rt.set_html_dda(&all);
    let v = rt.eval("[!!all, typeof all, all == null, all == undefined, all === null, all ? 1 : 2, all || 'or', all.length, typeof all === 'undefined', !!{}, typeof {}, ({}) == null, [all].filter(Boolean).length].join()", "t.js").unwrap();
    assert_eq!(rt.to_string(&v), "false,undefined,true,true,false,2,or,3,true,true,object,false,0");
}

/// The [[IsHTMLDDA]] object is false in compiled code too.
#[test]
fn html_dda_object_in_hot_code() {
    let mut rt = Runtime::new();
    let all = rt.eval("var all = { length: 3 }; all", "t.js").unwrap();
    rt.set_html_dda(&all);
    let v = rt.eval("function f(a) { return [a || 'or', a && 'and', !a, a ? 1 : 2].join(); } var r; for (var i = 0; i < 3000; i++) r = f(all) + '/' + f({}); r", "t.js").unwrap();
    assert_eq!(rt.to_string(&v), "or,[object Object],true,2/[object Object],and,false,1");
}

/// Verifies `Runtime::new()` post-prelude snapshot cloning preserves 100% isolation
/// across prototypes, globals, built-in function properties, Symbol.for, RegExp.$1,
/// and GC slab reclamation.
#[test]
fn runtime_snapshot_isolation() {
    let mut rt1 = Runtime::new();
    rt1.eval(
        r#"
        Object.prototype.pollutedObj = 'bad';
        Array.prototype.pollutedArr = 42;
        delete Map.prototype.get;
        Object.assign.customTag = 'rt1';
        globalThis.gVar = 99;
        let gLex = 'rt1_lex';
        Symbol.for('snapshot_sym');
        /(hello)/.test('hello');
        "#,
        "rt1.js",
    )
    .unwrap();
    rt1.gc();

    let mut rt2 = Runtime::new();
    let check = r#"
        [
            typeof ({}).pollutedObj,
            typeof [].pollutedArr,
            typeof Map.prototype.get,
            typeof Object.assign.customTag,
            typeof globalThis.gVar,
            typeof gLex,
            Symbol.keyFor(Symbol.for('snapshot_sym')) === 'snapshot_sym',
            RegExp.$1 === '',
            new Map([['k', 7]]).get('k'),
        ].join('|')
    "#;
    assert_eq!(
        s(&mut rt2, check),
        "undefined|undefined|function|undefined|undefined|undefined|true|true|7"
    );
    // Mutate rt2 differently and force GC in both runtimes to verify slab/heap independence.
    rt2.eval("Array.prototype.push = function() { return -1; }; Object.prototype.rt2Only = 1;", "rt2.js").unwrap();
    rt2.gc();
    rt1.gc();

    let mut rt3 = Runtime::new();
    assert_eq!(
        s(&mut rt3, "var a = [1, 2]; a.push(3); [a.length, typeof ({}).rt2Only, typeof ({}).pollutedObj, RegExp.$1 === ''].join('|')"),
        "3|undefined|undefined|true"
    );
    assert_eq!(s(&mut rt1, "[({}).pollutedObj, Object.assign.customTag, RegExp.$1].join('|')"), "bad|rt1|hello");
}
