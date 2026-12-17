//! The Atomics object (ECMA-262 §25.4).
//!
//! On a SharedArrayBuffer the operations are the block's sequentially
//! consistent atomics (`slop_shmem`), so they hold against agents on other
//! threads; on an ArrayBuffer, which only this agent can see, they are
//! plain reads and writes. `wait` suspends the thread (only where the
//! agent's [[CanBlock]] is true: not a window's main thread), `waitAsync`
//! leaves a waiter whose promise [`Runtime::poll_async_waits`] settles,
//! and `notify` wakes waiters of every agent that shares the block.

use super::R;
use super::typed::{elem_size, is_big};
use crate::bigint::BigInt;
use crate::heap::*;
use crate::interp::Runtime;
use crate::ops::arg;
use crate::value::{ObjId, Value};
use slop_shmem::{AsyncWait, Rmw, SharedMemory, WaitResult, Waiter};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A pending `Atomics.waitAsync`: its promise, and the waiter on the block.
pub(crate) struct AsyncWaitEntry {
    pub promise: ObjId,
    mem: Arc<SharedMemory>,
    index: usize,
    waiter: Arc<Waiter>,
    deadline: Option<Instant>,
}

pub(crate) fn init(rt: &mut Runtime) {
    let op = rt.intr.object_proto;
    let a = rt.heap.alloc(Object::new(Some(op), Kind::Ordinary));
    rt.def_global("Atomics", Value::Object(a));
    rt.def_fn(a, "add", 3, add);
    rt.def_fn(a, "and", 3, and);
    rt.def_fn(a, "compareExchange", 4, compare_exchange);
    rt.def_fn(a, "exchange", 3, exchange);
    rt.def_fn(a, "isLockFree", 1, is_lock_free);
    rt.def_fn(a, "load", 2, load);
    rt.def_fn(a, "notify", 3, notify);
    rt.def_fn(a, "or", 3, or);
    rt.def_fn(a, "pause", 0, pause);
    rt.def_fn(a, "store", 3, store);
    rt.def_fn(a, "sub", 3, sub);
    rt.def_fn(a, "wait", 4, wait);
    rt.def_fn(a, "waitAsync", 4, wait_async);
    rt.def_fn(a, "xor", 3, xor);
    rt.def_tag(a, "Atomics");
}

/// A validated integer typed array: (view, kind, buffer, byte offset, length).
type Ta = (ObjId, TaKind, ObjId, usize, usize);

/// ValidateIntegerTypedArray (§25.4.3.1).
fn validate_integer_ta(rt: &mut Runtime, v: &Value, waitable: bool) -> Result<Ta, Value> {
    let o = match v {
        Value::Object(o) if matches!(rt.heap.get(*o).kind, Kind::TypedArray(_)) => *o,
        _ => return Err(rt.type_error("Atomics: the argument is not an integer typed array")),
    };
    let len = rt.typed_validate(o)?;
    let (kind, buf, off, _) = rt.typed_info(o).unwrap_or((TaKind::U8, o, 0, 0));
    let ok = if waitable {
        matches!(kind, TaKind::I32 | TaKind::I64)
    } else {
        !matches!(kind, TaKind::F16 | TaKind::F32 | TaKind::F64 | TaKind::U8C)
    };
    if !ok {
        let what = if waitable { "an Int32Array or a BigInt64Array" } else { "an integer typed array" };
        return Err(rt.type_error(&format!("Atomics: the typed array must be {what}")));
    }
    Ok((o, kind, buf, off, len))
}

/// ValidateAtomicAccess (§25.4.3.2): the byte index in the buffer.
fn validate_access(rt: &mut Runtime, ta: &Ta, index: &Value) -> Result<usize, Value> {
    let i = rt.to_index(index)?;
    if i >= ta.4 {
        return Err(rt.range_error("Atomics: the index is out of range"));
    }
    Ok(ta.3 + i * elem_size(ta.1))
}

/// RevalidateAtomicAccess (§25.4.3.5): the conversions may have detached or
/// shrunk the buffer.
fn revalidate(rt: &mut Runtime, ta: &Ta, byte_index: usize) -> Result<(), Value> {
    if !matches!(rt.typed_bounds(ta.0), Some(Some(_))) {
        return Err(rt.type_error("Atomics: the typed array is detached or out of bounds"));
    }
    let buf_len = match &rt.heap.get(ta.2).kind {
        Kind::ArrayBuffer(b) => b.len(),
        _ => 0,
    };
    if byte_index >= buf_len {
        return Err(rt.range_error("Atomics: the index is out of range"));
    }
    Ok(())
}

/// The block of a shared buffer.
fn shared_block(rt: &Runtime, buf: ObjId) -> Option<Arc<SharedMemory>> {
    match &rt.heap.get(buf).kind {
        Kind::ArrayBuffer(b) => b.shared.clone(),
        _ => None,
    }
}

/// A value to store, converted for the element type: the raw bits (low
/// `size` bytes matter) and the value the operation reports (`store`).
fn convert(rt: &mut Runtime, kind: TaKind, v: &Value) -> Result<(u64, Value), Value> {
    if is_big(kind) {
        let b = rt.to_bigint(v)?;
        Ok((b.to_u64_wrapping(), Value::BigInt(b)))
    } else {
        let n = rt.to_integer_or_inf(v)?;
        Ok((crate::numconv::to_int32(n) as u32 as u64, Value::Number(n)))
    }
}

fn mask(kind: TaKind) -> u64 {
    match elem_size(kind) {
        1 => 0xff,
        2 => 0xffff,
        4 => 0xffff_ffff,
        _ => u64::MAX,
    }
}

/// The element value of raw bits.
fn to_value(kind: TaKind, raw: u64) -> Value {
    match kind {
        TaKind::I8 => Value::Number(raw as u8 as i8 as f64),
        TaKind::U8 | TaKind::U8C => Value::Number(raw as u8 as f64),
        TaKind::I16 => Value::Number(raw as u16 as i16 as f64),
        TaKind::U16 => Value::Number(raw as u16 as f64),
        TaKind::I32 => Value::Number(raw as u32 as i32 as f64),
        TaKind::U32 => Value::Number(raw as u32 as f64),
        TaKind::I64 => super::bigint::big(BigInt::from_i64(raw as i64)),
        TaKind::U64 => super::bigint::big(BigInt::from_u64(raw)),
        _ => Value::Undefined,
    }
}

/// Reads the element at `at` of an unshared buffer.
fn plain_load(rt: &Runtime, buf: ObjId, at: usize, size: usize) -> u64 {
    let mut b = [0u8; 8];
    if let Kind::ArrayBuffer(d) = &rt.heap.get(buf).kind {
        d.read(at, &mut b[..size]);
    }
    u64::from_le_bytes(b)
}

fn plain_store(rt: &mut Runtime, buf: ObjId, at: usize, size: usize, v: u64) {
    if let Kind::ArrayBuffer(d) = &mut rt.heap.get_mut(buf).kind {
        d.write(at, &v.to_le_bytes()[..size]);
    }
}

/// AtomicReadModifyWrite (§25.4.3.17).
fn read_modify_write(rt: &mut Runtime, args: &[Value], op: Rmw) -> R {
    let ta = validate_integer_ta(rt, &arg(args, 0), false)?;
    let at = validate_access(rt, &ta, &arg(args, 1))?;
    let (v, _) = convert(rt, ta.1, &arg(args, 2))?;
    revalidate(rt, &ta, at)?;
    let size = elem_size(ta.1);
    let m = mask(ta.1);
    let old = match shared_block(rt, ta.2) {
        Some(mem) => mem.rmw(at, size, op, v & m).unwrap_or(0),
        None => {
            let old = plain_load(rt, ta.2, at, size);
            let new = match op {
                Rmw::Add => old.wrapping_add(v),
                Rmw::Sub => old.wrapping_sub(v),
                Rmw::And => old & v,
                Rmw::Or => old | v,
                Rmw::Xor => old ^ v,
                Rmw::Exchange => v,
            };
            plain_store(rt, ta.2, at, size, new & m);
            old
        }
    };
    Ok(to_value(ta.1, old & m))
}

fn add(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    read_modify_write(rt, args, Rmw::Add)
}
fn and(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    read_modify_write(rt, args, Rmw::And)
}
fn exchange(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    read_modify_write(rt, args, Rmw::Exchange)
}
fn or(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    read_modify_write(rt, args, Rmw::Or)
}
fn sub(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    read_modify_write(rt, args, Rmw::Sub)
}
fn xor(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    read_modify_write(rt, args, Rmw::Xor)
}

fn compare_exchange(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let ta = validate_integer_ta(rt, &arg(args, 0), false)?;
    let at = validate_access(rt, &ta, &arg(args, 1))?;
    let (expected, _) = convert(rt, ta.1, &arg(args, 2))?;
    let (replacement, _) = convert(rt, ta.1, &arg(args, 3))?;
    revalidate(rt, &ta, at)?;
    let size = elem_size(ta.1);
    let m = mask(ta.1);
    let old = match shared_block(rt, ta.2) {
        Some(mem) => mem.compare_exchange(at, size, expected & m, replacement & m).unwrap_or(0),
        None => {
            let old = plain_load(rt, ta.2, at, size);
            if old & m == expected & m {
                plain_store(rt, ta.2, at, size, replacement & m);
            }
            old
        }
    };
    Ok(to_value(ta.1, old & m))
}

fn is_lock_free(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let n = rt.to_integer_or_inf(&arg(args, 0))?;
    Ok(Value::Bool(n == 1.0 || n == 2.0 || n == 4.0 || n == 8.0))
}

fn load(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let ta = validate_integer_ta(rt, &arg(args, 0), false)?;
    let at = validate_access(rt, &ta, &arg(args, 1))?;
    revalidate(rt, &ta, at)?;
    let size = elem_size(ta.1);
    let raw = match shared_block(rt, ta.2) {
        Some(mem) => mem.load(at, size).unwrap_or(0),
        None => plain_load(rt, ta.2, at, size),
    };
    Ok(to_value(ta.1, raw & mask(ta.1)))
}

fn store(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let ta = validate_integer_ta(rt, &arg(args, 0), false)?;
    let at = validate_access(rt, &ta, &arg(args, 1))?;
    let (v, shown) = convert(rt, ta.1, &arg(args, 2))?;
    revalidate(rt, &ta, at)?;
    let size = elem_size(ta.1);
    match shared_block(rt, ta.2) {
        Some(mem) => {
            mem.store(at, size, v & mask(ta.1));
        }
        None => plain_store(rt, ta.2, at, size, v & mask(ta.1)),
    }
    Ok(shown)
}

fn pause(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    match arg(args, 0) {
        Value::Undefined => {}
        Value::Number(n) if n.is_finite() && n.fract() == 0.0 => {}
        _ => return Err(rt.type_error("Atomics.pause: the argument must be an integral Number")),
    }
    std::hint::spin_loop();
    Ok(Value::Undefined)
}

fn notify(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let ta = validate_integer_ta(rt, &arg(args, 0), true)?;
    let at = validate_access(rt, &ta, &arg(args, 1))?;
    let count = match arg(args, 2) {
        Value::Undefined => usize::MAX,
        c => {
            let n = rt.to_integer_or_inf(&c)?.max(0.0);
            if n >= usize::MAX as f64 { usize::MAX } else { n as usize }
        }
    };
    let Some(mem) = shared_block(rt, ta.2) else { return Ok(Value::Number(0.0)) };
    Ok(Value::Number(mem.notify(at, count) as f64))
}

fn wait(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    do_wait(rt, args, false)
}

fn wait_async(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    do_wait(rt, args, true)
}

/// DoWait (§25.4.3.14).
fn do_wait(rt: &mut Runtime, args: &[Value], is_async: bool) -> R {
    let ta = validate_integer_ta(rt, &arg(args, 0), true)?;
    let Some(mem) = shared_block(rt, ta.2) else {
        return Err(rt.type_error("Atomics.wait: the typed array's buffer is not a SharedArrayBuffer"));
    };
    let at = validate_access(rt, &ta, &arg(args, 1))?;
    let size = elem_size(ta.1);
    let v = if ta.1 == TaKind::I64 { rt.to_bigint(&arg(args, 2))?.to_u64_wrapping() } else { rt.to_int32(&arg(args, 2))? as u32 as u64 };
    let q = rt.to_num(&arg(args, 3))?;
    // Milliseconds; `None` waits for ever.
    let t = if q.is_nan() || q == f64::INFINITY {
        None
    } else if q == f64::NEG_INFINITY {
        Some(0.0)
    } else {
        Some(q.max(0.0))
    };
    let timeout = t.and_then(|ms| Duration::try_from_secs_f64(ms / 1000.0).ok());
    if !is_async && !rt.can_block {
        return Err(rt.type_error("Atomics.wait cannot be called in this context"));
    }
    let still = move |m: &SharedMemory| m.load(at, size) == Some(v);
    if !is_async {
        let interrupt = rt.interrupt.clone();
        let r = mem.wait(at, still, timeout, Some(&interrupt));
        return Ok(Value::str(match r {
            WaitResult::NotEqual => "not-equal",
            WaitResult::Ok => "ok",
            WaitResult::TimedOut | WaitResult::Interrupted => "timed-out",
        }));
    }
    let result = rt.new_object_with_proto(Some(rt.intr.object_proto));
    let wake: Arc<dyn Fn() + Send + Sync> = rt.async_wait_waker.clone().unwrap_or_else(|| Arc::new(|| {}));
    let zero = t == Some(0.0);
    let (is_async_result, value) = match mem.wait_async(at, still, zero, wake) {
        AsyncWait::NotEqual => (false, Value::str("not-equal")),
        AsyncWait::TimedOut => (false, Value::str("timed-out")),
        AsyncWait::Pending(waiter) => {
            let promise = rt.new_promise();
            let deadline = timeout.and_then(|d| Instant::now().checked_add(d));
            rt.async_waits.push(AsyncWaitEntry { promise, mem: mem.clone(), index: at, waiter, deadline });
            (true, Value::Object(promise))
        }
    };
    let k = rt.key("async");
    rt.create_data_property_or_throw(result, k, Value::Bool(is_async_result))?;
    let k = rt.key("value");
    rt.create_data_property_or_throw(result, k, value)?;
    Ok(Value::Object(result))
}

impl Runtime {
    /// Settles the promises of `Atomics.waitAsync` waiters that were
    /// notified ("ok") or whose time is up ("timed-out"). Their reactions
    /// are queued as jobs. Returns whether any settled.
    pub fn poll_async_waits(&mut self) -> bool {
        if self.async_waits.is_empty() {
            return false;
        }
        let now = Instant::now();
        let mut settled = Vec::new();
        self.async_waits.retain(|w| {
            if w.waiter.is_notified() {
                settled.push((w.promise, "ok"));
                false
            } else if w.deadline.is_some_and(|d| now >= d) {
                let timed_out = w.mem.cancel_wait(w.index, &w.waiter);
                settled.push((w.promise, if timed_out { "timed-out" } else { "ok" }));
                false
            } else {
                true
            }
        });
        let any = !settled.is_empty();
        for (p, what) in settled {
            self.fulfill_promise(p, Value::str(what));
        }
        any
    }
    /// How many `Atomics.waitAsync` waiters of this agent are pending.
    pub fn pending_async_waits(&self) -> usize {
        self.async_waits.len()
    }
    /// When the first pending `Atomics.waitAsync` with a timeout times out.
    pub fn next_async_wait_deadline(&self) -> Option<Instant> {
        self.async_waits.iter().filter_map(|w| w.deadline).min()
    }
    /// Sets the agent's [[CanBlock]]: whether `Atomics.wait` may suspend
    /// this thread. True by default; a window's main thread is false.
    pub fn set_can_block(&mut self, can_block: bool) {
        self.can_block = can_block;
    }
    pub fn can_block(&self) -> bool {
        self.can_block
    }
    /// A function the engine calls, from whichever thread notifies, when
    /// an `Atomics.waitAsync` waiter of this agent wakes: the host's event
    /// loop should then call [`poll_async_waits`](Self::poll_async_waits).
    pub fn set_async_wait_waker(&mut self, wake: Arc<dyn Fn() + Send + Sync>) {
        self.async_wait_waker = Some(wake);
    }
}
